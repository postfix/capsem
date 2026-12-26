//! The mounted host folders the monitor watches besides the workspace.
//!
//! A call on a dead network folder cannot be interrupted, so the mounts are
//! walked by their own thread, through the descriptors the VM process opened.
//! The monitor asks that thread for a walk and waits a bounded time; a mount
//! that does not answer is named in an `overflow` row and counts as absent.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use capsem_foundation::unix::contained::ContainedDir;
use tokio::sync::mpsc;
use tracing::warn;

use super::{is_count_marker, overflow_event, scan_rows, snapshot, unread_event, QueuedEvent, SnapshotEntry, Unread};

/// How long a pass waits for the walk of the mounts.
const ANSWER_LIMIT: Duration = Duration::from_secs(60);

/// One mounted host folder.
pub struct MountedFolder {
    /// Held by the VM process since before it was confined.
    pub folder: ContainedDir,
    /// The absolute path at which the workload sees it.
    pub target: String,
}

/// What the monitor needs to know about a VM's mounts.
pub struct Mounts {
    /// In INDEX order.
    pub folders: Vec<MountedFolder>,
    /// The workload's start directory.
    pub workdir: Option<String>,
    /// When the VM process started.
    pub started: SystemTime,
}

impl Default for Mounts {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            workdir: None,
            started: UNIX_EPOCH,
        }
    }
}

/// Start the walking thread for `mounts`, if there are any.
pub(super) fn watch(mounts: Mounts, deadline: &Arc<OnceLock<Instant>>) -> std::io::Result<Option<MountWatch>> {
    if mounts.folders.is_empty() {
        return Ok(None);
    }
    let (targets, folders): (Vec<_>, Vec<_>) = mounts
        .folders
        .into_iter()
        .map(|mount| (mount.target, mount.folder))
        .unzip();
    let (watch, walker) = MountWatch::new(&targets, mounts.started, Arc::clone(deadline));
    let deadline = Arc::clone(deadline);
    // Never joined: a walk of a dead folder cannot be interrupted.
    std::thread::Builder::new()
        .name("capsem-fs-mounts".into())
        .spawn(move || walker.serve(folders, deadline))?;
    Ok(Some(watch))
}

/// The ledger form of a guest path: `/workspace` and `/home` both show the
/// workspace, so a path below either is relative to it.
pub(super) fn ledger_path(guest: &str) -> String {
    for view in ["/workspace", "/home"] {
        match guest.strip_prefix(view) {
            Some("") => return String::new(),
            Some(rest) if rest.starts_with('/') => return rest[1..].to_string(),
            _ => {}
        }
    }
    guest.to_string()
}

fn below(folder: &str, path: &str) -> String {
    if path.is_empty() {
        folder.to_string()
    } else {
        format!("{folder}/{path}")
    }
}

/// The walk of one mount; `tree` is `None` when the deadline cut it short.
struct Walked {
    index: usize,
    tree: Option<(HashMap<String, SnapshotEntry>, Unread)>,
    took: Duration,
}

/// The walking thread's side of a [`MountWatch`].
pub(super) struct Walker {
    pub(super) requests: std::sync::mpsc::Receiver<()>,
    results: mpsc::UnboundedSender<Walked>,
}

impl Walker {
    /// Walk each mount once, in INDEX order, and send each result as it is
    /// ready, so a mount that hangs does not withhold the ones before it.
    pub(super) fn answer(&self, folders: &[ContainedDir], deadline: &OnceLock<Instant>) {
        for (index, folder) in folders.iter().enumerate() {
            let started = Instant::now();
            let (entries, unread, finished) =
                snapshot(folder, || deadline.get().is_some_and(|at| Instant::now() >= *at));
            let walked = Walked {
                index,
                tree: finished.then_some((entries, unread)),
                took: started.elapsed(),
            };
            // channel-closed-ok: a monitor that stopped waiting has left.
            let _ = self.results.send(walked);
        }
    }

    /// The thread's body. It ends when the monitor drops its side.
    pub(super) fn serve(self, folders: Vec<ContainedDir>, deadline: Arc<OnceLock<Instant>>) {
        while self.requests.recv().is_ok() {
            self.answer(&folders, &deadline);
        }
    }
}

/// What the monitor remembers of one mount.
struct Tree {
    /// The ledger path of the target.
    prefix: String,
    snapshot: HashMap<String, SnapshotEntry>,
    named: HashSet<String>,
    /// Whether a walk has listed the folder, so `snapshot` is a baseline.
    seen: bool,
}

/// The walk that was asked for and has not been compared yet.
struct Outstanding {
    since: Instant,
    /// It did not answer in time; no later pass waits for it.
    given_up: bool,
}

enum Collected {
    Complete,
    /// The time for it ran out now.
    TimedOut,
    /// Given up earlier, and still not answered.
    Absent,
}

/// What one pass learnt about the mounts.
#[derive(Default)]
pub(super) struct MountPass {
    pub(super) rows: Vec<QueuedEvent>,
    /// How long the walk whose result was compared took.
    pub(super) took: Option<Duration>,
    pub(super) saw_shutdown: bool,
}

pub(super) struct MountWatch {
    pub(super) limit: Duration,
    trees: Vec<Tree>,
    requests: std::sync::mpsc::Sender<()>,
    results: mpsc::UnboundedReceiver<Walked>,
    outstanding: Option<Outstanding>,
    arrived: Vec<Walked>,
    /// `ctime` of the start of the VM process.
    started: (i64, i64),
    /// When the last scan has to be over, once the monitor was asked to stop.
    deadline: Arc<OnceLock<Instant>>,
}

impl MountWatch {
    /// Watch the mounts at `targets`, and ask for their first walk.
    pub(super) fn new(targets: &[String], started: SystemTime, deadline: Arc<OnceLock<Instant>>) -> (Self, Walker) {
        let (requests, received) = std::sync::mpsc::channel();
        let (sent, results) = mpsc::unbounded_channel();
        let since_epoch = started.duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut watch = Self {
            limit: ANSWER_LIMIT,
            trees: targets
                .iter()
                .map(|target| Tree {
                    prefix: ledger_path(target),
                    snapshot: HashMap::new(),
                    named: HashSet::new(),
                    seen: false,
                })
                .collect(),
            requests,
            results,
            outstanding: None,
            arrived: Vec::new(),
            started: (
                i64::try_from(since_epoch.as_secs()).unwrap_or(i64::MAX),
                i64::from(since_epoch.subsec_nanos()),
            ),
            deadline,
        };
        watch.request();
        let walker = Walker {
            requests: received,
            results: sent,
        };
        (watch, walker)
    }

    /// The workspace entries under a mount point are not what the workload sees
    /// there; name them by their path in the VM.
    pub(super) fn name_hidden(&self, rows: &mut [QueuedEvent]) {
        for row in rows.iter_mut().filter(|row| !is_count_marker(row)) {
            let hidden = self.trees.iter().any(|tree| {
                !tree.prefix.starts_with('/')
                    && row
                        .path
                        .strip_prefix(&tree.prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            if hidden {
                row.path = format!("/root/{}", row.path);
            }
        }
    }

    fn request(&mut self) {
        if self.outstanding.is_none() {
            // channel-closed-ok: without a walker every mount stays unanswered,
            // which the pass reports.
            let _ = self.requests.send(());
            self.outstanding = Some(Outstanding {
                since: Instant::now(),
                given_up: false,
            });
        }
    }

    /// Wait for the walk that is under way: for [`Self::limit`] from when it
    /// was asked for, or until the deadline once the monitor is stopping.
    async fn collect(&mut self, shutdown: &mut mpsc::Receiver<()>, stopping: &mut bool) -> Collected {
        loop {
            while let Ok(walked) = self.results.try_recv() {
                self.arrived.push(walked);
            }
            if self.arrived.len() >= self.trees.len() {
                return Collected::Complete;
            }
            let Some(outstanding) = &mut self.outstanding else {
                return Collected::Absent;
            };
            if outstanding.given_up && !*stopping {
                return Collected::Absent;
            }
            let until = match self.deadline.get() {
                Some(deadline) if *stopping => *deadline,
                _ => outstanding.since + self.limit,
            };
            tokio::select! {
                biased;
                Some(walked) = self.results.recv() => self.arrived.push(walked),
                _ = shutdown.recv(), if !*stopping => *stopping = true,
                _ = tokio::time::sleep_until(until.into()) => {
                    outstanding.given_up = true;
                    return Collected::TimedOut;
                }
            }
        }
    }

    /// Ask for a walk, unless one is under way, and compare what comes back.
    /// The changes and unread folders fill at most `max_rows` rows.
    ///
    /// The pass that ends the monitor finishes a walk under way, then walks
    /// once more, and names every mount it could not compare.
    pub(super) async fn pass(
        &mut self,
        shutdown: &mut mpsc::Receiver<()>,
        stopping: bool,
        max_rows: usize,
    ) -> MountPass {
        let mut pass = MountPass::default();
        let mut stop_seen = stopping;
        let mut room = max_rows;
        let mut deferred = 0;
        let walks = if stopping && self.outstanding.is_some() { 2 } else { 1 };
        for walk in 1..=walks {
            self.request();
            let collected = self.collect(shutdown, &mut stop_seen).await;
            let complete = matches!(collected, Collected::Complete);
            let unanswered = matches!(collected, Collected::TimedOut);
            // A stop that ran out this pass's time is served by the last
            // pass, which names what is missing.
            if matches!(collected, Collected::Absent) || (unanswered && stop_seen && !stopping) {
                break;
            }
            let mut compared = vec![false; self.trees.len()];
            // At the last scan's deadline the mounts that did finish are still
            // compared; before it, they wait for the others.
            if complete || stopping {
                let mut took = Duration::ZERO;
                for walked in std::mem::take(&mut self.arrived) {
                    took += walked.took;
                    compared[walked.index] = walked.tree.is_some();
                    self.compare(walked, &mut room, &mut deferred, &mut pass.rows);
                }
                if complete {
                    self.outstanding = None;
                    pass.took = Some(pass.took.unwrap_or_default() + took);
                }
            }
            let last = walk == walks || unanswered;
            if unanswered || (stopping && last) {
                for (tree, compared) in self.trees.iter().zip(&compared) {
                    if !compared {
                        warn!(target_folder = %tree.prefix, "fs-monitor got no scan of a mount");
                        pass.rows.push(unread_event(tree.prefix.clone()));
                    }
                }
            }
            if last {
                break;
            }
        }
        if deferred > 0 {
            warn!(
                count = deferred,
                "fs-monitor mount scan overflow, events deferred to next scan"
            );
            pass.rows.push(overflow_event(deferred));
        }
        pass.saw_shutdown = stop_seen && !stopping;
        pass
    }

    /// Add the rows of one finished walk.
    fn compare(&mut self, walked: Walked, room: &mut usize, deferred: &mut usize, rows: &mut Vec<QueuedEvent>) {
        let Some((mut current, unread)) = walked.tree else {
            return;
        };
        let started = self.started;
        let tree = &mut self.trees[walked.index];
        if !tree.seen {
            // Nothing is known from before the VM started except what was not
            // touched since. An entry that was is held as older than it is, so
            // it comes out as `modified`, also when a later scan has to say it.
            tree.snapshot = current
                .iter()
                .map(|(path, entry)| {
                    let mut entry = entry.clone();
                    if entry.changed >= started {
                        entry.changed = (i64::MIN, 0);
                    }
                    (path.clone(), entry)
                })
                .collect();
            tree.seen = !unread.folders.contains_key("");
        }
        let unnamed = super::unnamed_folders(&tree.snapshot, &mut current, unread, &mut tree.named);
        let (found, _) = scan_rows(&tree.snapshot, &mut current, unnamed, &mut tree.named, *room);
        tree.snapshot = current;
        for mut row in found {
            if is_count_marker(&row) {
                *deferred += row.size.and_then(|size| usize::try_from(size).ok()).unwrap_or(0);
                continue;
            }
            *room = room.saturating_sub(1);
            row.path = below(&tree.prefix, &row.path);
            rows.push(row);
        }
    }
}
