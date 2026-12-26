//! The terminal bridge: master PTY <-> vsock terminal port, one host
//! connection at a time.

use std::os::unix::io::RawFd;

use nix::libc;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

use crate::shutdown::{HostShutdown, HOLD_FOR_REPORT};
use crate::vsock_io::write_all_fd;

/// The shell's exit ends the bridge only during a host shutdown: hold the
/// connection until the writer has put `ShutdownComplete` on the wire (or
/// `HOLD_FOR_REPORT` passes), so the report is not torn down with it.
///
/// A shell that ends on its own does not end the connection. It carries the
/// control channel too, and there is no second shell to reconnect for: the
/// next bridge would see the same hangup, and a host `Shutdown` sent into
/// that churn is lost.
fn shell_end_ends_bridge(shutdown: &HostShutdown) -> bool {
    if !shutdown.is_requested() {
        return false;
    }
    if !shutdown.wait_reported(HOLD_FOR_REPORT) {
        eprintln!("[capsem-agent] shutdown report was not written before the bridge closed");
    }
    true
}

pub(crate) fn bridge_loop(master_fd: RawFd, vsock_fd: RawFd, shutdown: &HostShutdown) {
    let mut buf = [0u8; 8192];

    // Spawn a dedicated thread for vsock -> Master PTY (stdin direction)
    // This prevents deadlocks when both master_fd and vsock_fd buffers are full.
    let master_fd_clone = master_fd;
    let vsock_fd_clone = vsock_fd;
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut local_buf = [0u8; 8192];
            loop {
                let mut poll_fds = [PollFd::new(
                    unsafe { std::os::unix::io::BorrowedFd::borrow_raw(vsock_fd_clone) },
                    PollFlags::POLLIN,
                )];

                match poll(&mut poll_fds, PollTimeout::from(1000u16)) {
                    Ok(0) => continue,
                    Ok(_) => {}
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break,
                }

                if let Some(revents) = poll_fds[0].revents() {
                    if revents.contains(PollFlags::POLLIN) {
                        match nix::unistd::read(vsock_fd_clone, &mut local_buf) {
                            Ok(0) => {
                                eprintln!("[capsem-agent] terminal bridge: vsock read ended (host closed)");
                                break;
                            }
                            Ok(n) => {
                                if let Err(error) = write_all_fd(master_fd_clone, &local_buf[..n]) {
                                    eprintln!("[capsem-agent] terminal bridge: pty write failed: {error}");
                                    break;
                                }
                            }
                            Err(nix::errno::Errno::EAGAIN) => {}
                            Err(error) => {
                                eprintln!("[capsem-agent] terminal bridge: vsock read failed: {error}");
                                break;
                            }
                        }
                    }
                    if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
                        eprintln!("[capsem-agent] terminal bridge: vsock reader saw {revents:?}");
                        break;
                    }
                }
            }
        });

        // Set for one poll period after the PTY hangs up: a hung-up master is
        // always ready, so polling it again at once would spin.
        let mut shell_gone = false;
        loop {
            // Poll vsock_fd too so a local shutdown (triggered by the heartbeat
            // detecting host death) wakes us up via POLLHUP. Otherwise we'd sit
            // in poll forever waiting for PTY activity that never comes.
            let mut poll_fds = [
                PollFd::new(
                    unsafe { std::os::unix::io::BorrowedFd::borrow_raw(master_fd) },
                    PollFlags::POLLIN,
                ),
                PollFd::new(
                    unsafe { std::os::unix::io::BorrowedFd::borrow_raw(vsock_fd) },
                    PollFlags::empty(),
                ),
            ];

            let watched = if std::mem::take(&mut shell_gone) {
                if shutdown.is_requested() && shell_end_ends_bridge(shutdown) {
                    break;
                }
                &mut poll_fds[1..]
            } else {
                &mut poll_fds[..]
            };
            let skipped_master = watched.len() == 1;

            match poll(watched, PollTimeout::from(1000u16)) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    eprintln!("[capsem-agent] poll error: {e}");
                    break;
                }
            }

            if let Some(revents) = poll_fds[1].revents() {
                if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
                    eprintln!("[capsem-agent] terminal bridge: vsock saw {revents:?}");
                    break;
                }
            }

            if skipped_master {
                continue;
            }

            // Master PTY -> vsock (stdout direction)
            if let Some(revents) = poll_fds[0].revents() {
                if revents.contains(PollFlags::POLLIN) {
                    match nix::unistd::read(master_fd, &mut buf) {
                        Ok(0) => {
                            eprintln!("[capsem-agent] terminal bridge: pty closed");
                            if shell_end_ends_bridge(shutdown) {
                                break;
                            }
                            shell_gone = true;
                        }
                        Ok(n) => {
                            if let Err(error) = write_all_fd(vsock_fd, &buf[..n]) {
                                eprintln!("[capsem-agent] terminal bridge: vsock write failed: {error}");
                                break;
                            }
                        }
                        Err(nix::errno::Errno::EAGAIN) => {}
                        Err(error) => {
                            if shell_end_ends_bridge(shutdown) {
                                eprintln!("[capsem-agent] terminal bridge: pty read failed: {error}");
                                break;
                            }
                            shell_gone = true;
                        }
                    }
                }
                // The usual way a shell's exit shows up: a hangup on the
                // master before any read returns zero. Output still buffered
                // (POLLIN) is drained first.
                if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR) && !revents.contains(PollFlags::POLLIN) {
                    if shell_end_ends_bridge(shutdown) {
                        break;
                    }
                    shell_gone = true;
                }
            }
        }

        unsafe {
            libc::shutdown(vsock_fd, libc::SHUT_RDWR);
        }
        if reader.join().is_err() {
            eprintln!("[capsem-agent] terminal reader thread panicked");
        }
    });
}
