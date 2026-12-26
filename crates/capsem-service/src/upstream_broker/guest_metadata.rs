//! Mode and timestamp changes the VM owner asks of the coordinator.
//!
//! A request names a share by number and a path below it, never a host path.
//! Share 0 is the session's own guest folder. A mounted host folder is its
//! index plus one, and is changed only through the descriptor that was opened
//! and checked at the start of the VM.

use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use capsem_core::net::upstream_grant::mount_mode_mask;
use capsem_foundation::unix::contained::{ContainedDir, FileTimeSpec};
use capsem_proto::upstream_grant::{GuestFileTime, UpstreamGrantDenial, UpstreamGrantRequest, UpstreamGrantResponse};
use tokio::sync::oneshot;
use tracing::warn;

use super::PendingBroker;
use crate::instance::WorkerGrant;

/// How long the broker waits for a change in a mounted folder. The VM owner
/// gives up on the whole channel later than this.
const CHANGE_LIMIT: Duration = Duration::from_secs(5);

/// One mounted folder the guest may ask changes in, in mount index order.
pub(crate) struct MetadataShare {
    pub(crate) root: ContainedDir,
    pub(crate) read_only: bool,
    /// A test holds this to make the folder stop answering.
    #[cfg(test)]
    pub(super) stall: Option<std::sync::Arc<tokio::sync::Mutex<()>>>,
}

impl MetadataShare {
    pub(crate) fn new(root: ContainedDir, read_only: bool) -> Self {
        Self {
            root,
            read_only,
            #[cfg(test)]
            stall: None,
        }
    }
}

impl PendingBroker {
    pub(crate) fn with_metadata_shares(mut self, shares: Vec<MetadataShare>) -> Self {
        self.mounts = shares;
        self
    }
}

enum Change {
    Mode(u16),
    Times(FileTimeSpec, FileTimeSpec),
}

impl Change {
    /// `mounted` clears the bits a guest may not leave on the host.
    fn apply(&self, root: &ContainedDir, path: &Path, mounted: bool) -> io::Result<()> {
        match *self {
            Self::Mode(mode) if mounted => {
                root.set_relative_mode_masked(path, u32::from(mode), mount_mode_mask(true), mount_mode_mask(false))
            }
            Self::Mode(mode) => root.set_relative_mode(path, u32::from(mode)),
            Self::Times(atime, mtime) => root.set_relative_times(path, atime, mtime),
        }
    }
}

type Task = (Change, PathBuf, oneshot::Sender<io::Result<()>>);

/// A mounted folder and the one thread that changes it. A folder that stops
/// answering keeps only that thread, which owns its own copy of the folder's
/// descriptor; nothing waits for it.
struct Mount {
    share: MetadataShare,
    tasks: Option<mpsc::Sender<Task>>,
    /// The answer of a task that outlived its limit.
    running: Option<oneshot::Receiver<io::Result<()>>>,
}

impl Mount {
    async fn change(&mut self, change: Change, path: PathBuf, revoked: &WorkerGrant) -> io::Result<()> {
        if let Some(running) = self.running.as_mut() {
            if matches!(running.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "an earlier change in this mounted folder has not finished",
                ));
            }
            self.running = None;
        }
        let tasks = match &self.tasks {
            Some(tasks) => tasks,
            None => self.tasks.insert(worker(&self.share)?),
        };
        let (reply, mut result) = oneshot::channel();
        tasks
            .send((change, path, reply))
            .map_err(|_| io::Error::other("mounted folder worker stopped"))?;
        tokio::select! {
            answer = &mut result => answer.unwrap_or_else(|_| Err(io::Error::other("mounted folder worker stopped"))),
            () = tokio::time::sleep(CHANGE_LIMIT) => {
                self.running = Some(result);
                Err(io::Error::new(io::ErrorKind::TimedOut, "the mounted folder did not answer in time"))
            }
            () = revoked.revoked() => Err(io::Error::other("worker authority revoked")),
        }
    }
}

/// A thread of its own, outside Tokio's pool: a hung file system must not take
/// a worker of the service. It ends once its sender is dropped.
fn worker(share: &MetadataShare) -> io::Result<mpsc::Sender<Task>> {
    let root = share.root.try_clone()?;
    #[cfg(test)]
    let stall = share.stall.clone();
    let (tasks, received) = mpsc::channel::<Task>();
    std::thread::Builder::new()
        .name("capsem-mount-metadata".into())
        .spawn(move || {
            for (change, path, reply) in received {
                #[cfg(test)]
                let _held = stall.as_ref().map(|gate| gate.blocking_lock());
                let _ = reply.send(change.apply(&root, &path, true));
            }
        })?;
    Ok(tasks)
}

/// Every folder one broker may change.
pub(super) struct GuestShares {
    session_dir: Option<PathBuf>,
    mounts: Vec<Mount>,
}

impl GuestShares {
    pub(super) fn new(session_dir: Option<PathBuf>, mounts: Vec<MetadataShare>) -> Self {
        let mounts = mounts
            .into_iter()
            .map(|share| Mount {
                share,
                tasks: None,
                running: None,
            })
            .collect();
        Self { session_dir, mounts }
    }

    /// Carry out one metadata request and say how it ended.
    pub(super) async fn answer(
        &mut self,
        request: UpstreamGrantRequest,
        revoked: &WorkerGrant,
    ) -> UpstreamGrantResponse {
        let (request_id, share, path, change, done) = match request {
            UpstreamGrantRequest::SetGuestMode {
                request_id,
                relative_path,
                mode,
                share,
            } => (
                request_id,
                share,
                relative_path,
                Change::Mode(mode),
                UpstreamGrantResponse::GuestModeSet { request_id },
            ),
            UpstreamGrantRequest::SetGuestTimes {
                request_id,
                relative_path,
                atime,
                mtime,
                share,
            } => (
                request_id,
                share,
                relative_path,
                Change::Times(file_time_spec(atime), file_time_spec(mtime)),
                UpstreamGrantResponse::GuestTimesSet { request_id },
            ),
            _ => unreachable!("only metadata requests reach the guest shares"),
        };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&path));
        let refused = |reason| UpstreamGrantResponse::Denied { request_id, reason };
        let result = match share.checked_sub(1) {
            None => match &self.session_dir {
                Some(session_dir) => session_share(session_dir).and_then(|root| change.apply(&root, &path, false)),
                None => return refused(UpstreamGrantDenial::NotConfigured),
            },
            Some(index) => match self.mounts.get_mut(usize::from(index)) {
                Some(mount) if !mount.share.read_only => mount.change(change, path, revoked).await,
                _ => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "no writable mounted folder has this share number",
                )),
            },
        };
        match result {
            Ok(()) => done,
            Err(error) => {
                warn!(%error, share, "guest metadata change refused");
                refused(UpstreamGrantDenial::NotAllowed)
            }
        }
    }
}

fn session_share(session_dir: &Path) -> io::Result<ContainedDir> {
    ContainedDir::open_root(session_dir)?.descend(std::ffi::OsStr::new(capsem_core::GUEST_SHARE_DIR))
}

const fn file_time_spec(time: GuestFileTime) -> FileTimeSpec {
    match time {
        GuestFileTime::Omit => FileTimeSpec::Omit,
        GuestFileTime::Now => FileTimeSpec::Now,
        GuestFileTime::Exact { seconds, nanoseconds } => FileTimeSpec::Exact { seconds, nanoseconds },
    }
}
