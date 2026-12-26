//! What the terminal bridge does once the session shell has ended.

use super::*;

#[test]
fn bridge_loop_shuts_down_vsock_before_returning() {
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixStream;

    let (master_host, master_guest) = UnixStream::pair().unwrap();
    let (mut vsock_host, vsock_guest) = UnixStream::pair().unwrap();
    vsock_host
        .set_read_timeout(Some(std::time::Duration::from_millis(250)))
        .unwrap();

    let master_fd = master_guest.into_raw_fd();
    let vsock_fd = vsock_guest.into_raw_fd();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let bridge = std::thread::spawn(move || {
        // A reported shutdown is what ends a bridge while the host is still
        // connected; the shell's exit alone no longer does.
        let shutdown = HostShutdown::default();
        shutdown.request();
        shutdown.mark_reported();
        bridge_loop(master_fd, vsock_fd, &shutdown);
        done_tx.send(()).unwrap();
    });

    drop(master_host);
    done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("bridge loop did not return after the PTY disconnected");

    let mut byte = [0u8; 1];
    let peer_read = std::io::Read::read(&mut vsock_host, &mut byte);

    unsafe {
        libc::shutdown(vsock_fd, libc::SHUT_RDWR);
        libc::close(master_fd);
        libc::close(vsock_fd);
    }
    bridge.join().unwrap();

    assert_eq!(
        peer_read.unwrap(),
        0,
        "bridge_loop returned while its vsock reader was still alive"
    );
}

/// A bridge over a PTY whose shell is gone, with the host end of its vsock.
fn bridge_without_a_shell(
    shutdown: std::sync::Arc<HostShutdown>,
) -> (std::os::unix::net::UnixStream, std::sync::mpsc::Receiver<()>) {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;

    let pty = nix::pty::openpty(None, None).unwrap();
    drop(pty.slave);
    let (vsock_host, vsock_guest) = UnixStream::pair().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let master = pty.master;
    std::thread::spawn(move || {
        bridge_loop(master.as_raw_fd(), vsock_guest.as_raw_fd(), &shutdown);
        done_tx.send(()).unwrap();
    });
    (vsock_host, done_rx)
}

/// The shell can end while the VM keeps running (`exit` in the session
/// terminal). Ending the bridge then made the agent reconnect for ever, and a
/// `Shutdown` sent into that churn was lost with the guest's unsynced files.
#[test]
fn bridge_loop_keeps_the_host_connection_after_the_shell_has_gone() {
    let (vsock_host, done) = bridge_without_a_shell(Default::default());
    assert!(
        done.recv_timeout(std::time::Duration::from_millis(2500)).is_err(),
        "bridge_loop dropped a live host connection because the shell had exited"
    );
    drop(vsock_host);
    done.recv_timeout(std::time::Duration::from_secs(3))
        .expect("bridge_loop did not return after the host closed the connection");
}

#[test]
fn a_shutdown_ends_the_bridge_of_a_shell_that_had_already_gone() {
    let shutdown = std::sync::Arc::new(HostShutdown::default());
    let (_vsock_host, done) = bridge_without_a_shell(shutdown.clone());
    std::thread::sleep(std::time::Duration::from_millis(200));
    shutdown.request();
    shutdown.mark_reported();
    done.recv_timeout(std::time::Duration::from_secs(3))
        .expect("bridge_loop did not return after the shutdown was reported");
}
