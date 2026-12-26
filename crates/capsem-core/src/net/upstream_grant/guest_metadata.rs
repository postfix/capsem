//! Mode and timestamp changes a guest asks of the coordinator, for one share.

use std::io;

use capsem_proto::upstream_grant::{GuestFileTime, UpstreamGrantRequest, UpstreamGrantResponse};
use tokio::sync::{mpsc, oneshot};

use super::{receive_response, send_request, Command, UpstreamGrantClient, WireReceiver, WireSender};

/// The share number of the session's own guest folder. A mounted host folder
/// has its index plus one.
const SESSION_SHARE: u8 = 0;

/// The metadata authority of one mounted host folder.
pub struct MountMetadataAuthority {
    commands: mpsc::Sender<Command>,
    share: u8,
}

impl UpstreamGrantClient {
    /// The authority for the changes in mount `index`. The coordinator looks
    /// the share number up in its own record; no host path is ever sent.
    pub fn mount_authority(&self, index: u8) -> MountMetadataAuthority {
        MountMetadataAuthority {
            commands: self.commands.clone(),
            share: index.saturating_add(1),
        }
    }
}

impl crate::GuestMetadataAuthority for UpstreamGrantClient {
    fn set_mode(&self, relative_path: &[u8], mode: u16) -> io::Result<()> {
        request_mode(&self.commands, SESSION_SHARE, relative_path, mode)
    }

    fn set_times(&self, relative_path: &[u8], atime: GuestFileTime, mtime: GuestFileTime) -> io::Result<()> {
        request_times(&self.commands, SESSION_SHARE, relative_path, atime, mtime)
    }
}

impl crate::GuestMetadataAuthority for MountMetadataAuthority {
    fn set_mode(&self, relative_path: &[u8], mode: u16) -> io::Result<()> {
        request_mode(&self.commands, self.share, relative_path, mode)
    }

    fn set_times(&self, relative_path: &[u8], atime: GuestFileTime, mtime: GuestFileTime) -> io::Result<()> {
        request_times(&self.commands, self.share, relative_path, atime, mtime)
    }

    fn mode_mask(&self, is_folder: bool) -> u32 {
        mount_mode_mask(is_folder)
    }
}

/// The mode bits a guest may give an entry of a mounted host folder: never
/// set-user-ID, and set-group-ID on a folder only, where it passes the group on.
pub const fn mount_mode_mask(is_folder: bool) -> u32 {
    if is_folder {
        0o3777
    } else {
        0o1777
    }
}

fn request_mode(commands: &mpsc::Sender<Command>, share: u8, relative_path: &[u8], mode: u16) -> io::Result<()> {
    let (reply, result) = oneshot::channel();
    let command = Command::SetGuestMode {
        relative_path: relative_path.to_vec(),
        mode,
        share,
        reply,
    };
    answer(commands, command, result)
}

fn request_times(
    commands: &mpsc::Sender<Command>,
    share: u8,
    relative_path: &[u8],
    atime: GuestFileTime,
    mtime: GuestFileTime,
) -> io::Result<()> {
    let (reply, result) = oneshot::channel();
    let command = Command::SetGuestTimes {
        relative_path: relative_path.to_vec(),
        atime,
        mtime,
        share,
        reply,
    };
    answer(commands, command, result)
}

/// Queue one command and wait for the coordinator's answer to it.
fn answer(
    commands: &mpsc::Sender<Command>,
    command: Command,
    result: oneshot::Receiver<Result<(), String>>,
) -> io::Result<()> {
    commands
        .blocking_send(command)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "upstream grant channel is closed"))?;
    result
        .blocking_recv()
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "upstream grant channel stopped"))?
        .map_err(io::Error::other)
}

pub(super) async fn set_guest_mode(
    sender: &WireSender,
    receiver: &WireReceiver,
    request_id: u64,
    relative_path: Vec<u8>,
    mode: u16,
    share: u8,
) -> Result<Result<(), String>, String> {
    send_request(
        sender,
        &UpstreamGrantRequest::SetGuestMode {
            request_id,
            relative_path,
            mode,
            share,
        },
    )
    .await?;
    let (response, fds) = receive_response(receiver).await?;
    if !fds.is_empty() {
        return Err("guest mode response carried a descriptor".into());
    }
    match response {
        UpstreamGrantResponse::GuestModeSet {
            request_id: response_id,
        } if response_id == request_id => Ok(Ok(())),
        UpstreamGrantResponse::Denied {
            request_id: response_id,
            reason,
        } if response_id == request_id => Ok(Err(format!("guest mode change denied: {reason:?}"))),
        response => Err(format!(
            "unexpected guest mode response for request {request_id}: {response:?}"
        )),
    }
}

pub(super) async fn set_guest_times(
    sender: &WireSender,
    receiver: &WireReceiver,
    request_id: u64,
    relative_path: Vec<u8>,
    atime: GuestFileTime,
    mtime: GuestFileTime,
    share: u8,
) -> Result<Result<(), String>, String> {
    send_request(
        sender,
        &UpstreamGrantRequest::SetGuestTimes {
            request_id,
            relative_path,
            atime,
            mtime,
            share,
        },
    )
    .await?;
    let (response, fds) = receive_response(receiver).await?;
    if !fds.is_empty() {
        return Err("guest timestamp response carried a descriptor".into());
    }
    match response {
        UpstreamGrantResponse::GuestTimesSet {
            request_id: response_id,
        } if response_id == request_id => Ok(Ok(())),
        UpstreamGrantResponse::Denied {
            request_id: response_id,
            reason,
        } if response_id == request_id => Ok(Err(format!("guest timestamp change denied: {reason:?}"))),
        response => Err(format!(
            "unexpected guest timestamp response for request {request_id}: {response:?}"
        )),
    }
}
