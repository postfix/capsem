//! Host-based file monitor for VirtioFS overlay directories.
//!
//! Apple VZ VirtioFS writes bypass FSEvents, so the workspace has to be
//! polled. The monitor owns that poll loop rather than delegating it: it walks
//! the tree descriptor-relative, following nothing, diffs the walk against the
//! previous one, and emits the difference.
//!
//! Owning the loop is a security property, not a preference. The `notify`
//! crate's polling watcher walks with link-following hardcoded on and ignores
//! the configuration that claims to turn it off, so one guest `ln -s /
//! workspace/evil` turned every scan into a walk of the host's entire
//! filesystem. The monitor records symlinks as metadata and never follows
//! them. The descriptor-relative walk starts from the workspace opened in
//! the host-owned session directory. It records file metadata without
//! opening file contents. A part of the tree it cannot read keeps its last
//! recorded state and is named in an `overflow` row.
//! `tests/citadel/test_fs_monitor_has_no_exclusions.py` refuses
//! that watcher and that setting by name, which is why this paragraph spells
//! neither.
//!
//! Owning the loop also means the cadence tracks the real cost: each scan
//! times itself and sets the next sleep, so a workspace that starts empty and
//! ephemeral and later grows to a 100k-file install re-adapts on the next
//! cycle instead of keeping the interval it was born with.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use capsem_foundation::unix::contained::{
    is_not_directory, is_symlink_refusal, ContainedDir, ContainedEntry, EntryKind,
};
use capsem_logger::{DbWriter, FileAction, FileEvent, FileKind};

use crate::net::ai_traffic::TraceState;
use crate::net::policy_config::SecurityRuleSet;

mod mounts;

pub use mounts::{MountedFolder, Mounts};

/// Floor and ceiling for the rescan cadence (ms).
const POLL_INTERVAL_MIN_MS: u64 = 500;
const POLL_INTERVAL_MAX_MS: u64 = 10_000;

/// Scans per interval. One scan stats every entry of the workspace, and the
/// monitor watches every path -- including `node_modules` and the build output
/// directory, which is the whole point -- so the cost is real and proportional
/// to the tree. Spending at most a tenth of the wall clock on it keeps the
/// monitor from competing with the workload it is watching, at any tree size.
const POLL_SCAN_DUTY_CYCLE: u32 = 10;

/// Poll cadence for a tree whose full stat walk took `scan`.
///
/// Ten scans per interval, floored at 500ms so a small workspace still reacts
/// promptly, capped at 10s so a very large one is still watched. Cost is
/// answered here, never by deciding in advance which paths are not worth
/// recording: `.git/hooks`, `node_modules` and the build output directory are
/// precisely where a compromise persists.
fn poll_interval_for_scan(scan: Duration) -> Duration {
    (scan * POLL_SCAN_DUTY_CYCLE).clamp(
        Duration::from_millis(POLL_INTERVAL_MIN_MS),
        Duration::from_millis(POLL_INTERVAL_MAX_MS),
    )
}

/// The wait before the next scan. With a mount that answers, no upper limit
/// applies: scanning stays within a tenth of the time, however large the tree.
fn next_wait(scan: Duration, capped: bool) -> Duration {
    if capped {
        poll_interval_for_scan(scan)
    } else {
        (scan * POLL_SCAN_DUTY_CYCLE).max(Duration::from_millis(POLL_INTERVAL_MIN_MS))
    }
}

/// The call that named a changed file. `workdir` is the workload's start
/// directory as a ledger path, from which an agent may have named the file.
///
/// A path below `/root/` is a hidden workspace file, which the workload cannot
/// name, and the lookup would read it as the mounted file that hides it.
fn file_trace(state: &TraceState, path: &str, workdir: &str) -> Option<String> {
    if path.starts_with("/root/") {
        return None;
    }
    state.lookup_file_path(path).or_else(|| {
        if workdir.is_empty() {
            return None;
        }
        state.lookup_file_path(path.strip_prefix(workdir)?.strip_prefix('/')?)
    })
}

/// Maximum number of events emitted from a single scan.
///
/// A 100k-file install between two scans must not lose events. An event is a
/// path string plus two small enums and an `Option<u64>`, so a full queue is
/// tens of megabytes transient, and only for as long as it takes to write.
const MAX_QUEUE_SIZE: usize = 100_000;

/// Events written between two checks of the shutdown signal.
const EMIT_CHUNK: usize = 1_000;

/// The one place a listed entry becomes a ledger `kind`. A symlink is a
/// symlink, never the thing it points at.
fn kind_of(entry: &ContainedEntry) -> FileKind {
    match entry.kind {
        EntryKind::Directory => FileKind::Dir,
        EntryKind::File => FileKind::File,
        EntryKind::Other if entry.is_symlink => FileKind::Symlink,
        EntryKind::Other => FileKind::Other,
    }
}

/// One emitted change. Only the workspace-relative path is kept: at 100k queued events the `PathBuf` was half the memory and
/// every byte of it was already in `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedEvent {
    path: String,
    action: FileAction,
    kind: FileKind,
    size: Option<u64>,
}

/// What one scan saw of one path, and the whole of what "unchanged" means.
///
/// `mtime` alone is guest-controlled and cheap to forge: rewrite a file in
/// place to the same length, then `touch -r` it back, and a monitor comparing
/// (kind, len, mtime) sees nothing. `ctime` moves on any inode update and
/// cannot be set by `utimes`, and `ino` catches a replacement that reuses the
/// path. Both come out of the stat the walk already did.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotEntry {
    kind: FileKind,
    len: u64,
    modified: Option<(u64, u32)>,
    changed: (i64, i64),
    ino: u64,
}

impl SnapshotEntry {
    /// A directory's inode size says nothing about what changed inside it, and
    /// a symlink's is the length of its target string; reporting either as the
    /// event's size is what made `mkdir` read like a small file write.
    fn size(&self) -> Option<u64> {
        matches!(self.kind, FileKind::File | FileKind::Other).then_some(self.len)
    }
}

/// A folder that could not be read, and why.
type UnreadFolder = (String, Arc<io::Error>);

/// The parts of the tree one walk could not look at.
#[derive(Default)]
struct Unread {
    /// Folders that could not be opened, or listed to the end, and why.
    folders: HashMap<String, Arc<io::Error>>,
    /// Entries that were listed and could not be examined, and why.
    entries: HashMap<String, Arc<io::Error>>,
}

impl Unread {
    /// Whether the walk may have missed `path`, rather than found it gone.
    fn hides(&self, path: &str) -> bool {
        let mut above = std::iter::successors(Some(path), |path| (!path.is_empty()).then(|| parent_of(path))).skip(1);
        self.entries.contains_key(path)
            || above.any(|up| self.folders.contains_key(up) || self.entries.contains_key(up))
    }

    /// Carry over what `previous` held wherever this walk could not look: a
    /// walk that did not see an entry has not seen it deleted.
    fn keep(&self, previous: &HashMap<String, SnapshotEntry>, current: &mut HashMap<String, SnapshotEntry>) {
        if self.folders.is_empty() && self.entries.is_empty() {
            return;
        }
        for (path, entry) in previous {
            if self.hides(path) {
                current.entry(path.clone()).or_insert_with(|| entry.clone());
            }
        }
    }

    /// The folders that could not be read in full, in path order, each with
    /// one of its failures.
    fn failing_folders(&self) -> BTreeMap<&str, &Arc<io::Error>> {
        let unexamined = self.entries.iter().map(|(path, error)| (parent_of(path), error));
        let unlisted = self.folders.iter().map(|(path, error)| (path.as_str(), error));
        unlisted.chain(unexamined).collect()
    }
}

/// The folder holding `path`; the workspace itself is the empty path.
fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// A non-UTF8 filename is recorded lossily rather than skipped: a name the
/// ledger cannot spell exactly is still a change that happened, and dropping it
/// would be one more way to write a file the record does not mention.
fn join_name(folder: &str, name: &OsStr) -> String {
    let name = name.to_string_lossy();
    if folder.is_empty() {
        name.into_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// Whether a folder that could not be opened or listed is no longer there as a
/// folder, so that what it held is gone.
fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || is_not_directory(error) || is_symlink_refusal(error)
}

/// Entries examined between two questions whether the walk should stop.
const STOP_CHECK: usize = 256;

/// Walk the workspace, stat-ing each entry exactly once and following nothing.
fn workspace_snapshot(workspace: &ContainedDir) -> (HashMap<String, SnapshotEntry>, Unread) {
    let (entries, unread, _) = snapshot(workspace, || false);
    (entries, unread)
}

/// The entries of one folder tree, what could not be read in it, and whether
/// the walk reached its end. `stop` is asked after every 256 entries.
fn snapshot(root: &ContainedDir, mut stop: impl FnMut() -> bool) -> (HashMap<String, SnapshotEntry>, Unread, bool) {
    // Every entry, with nothing pruned: a walk that skips a directory is a
    // ledger that lies about it.
    let mut snapshot = HashMap::new();
    let mut unread = Unread::default();
    // Folders still to be listed, by raw relative path. Only the one being
    // listed is held open: a descriptor per waiting folder would run a wide
    // tree into the process limit.
    let mut pending = vec![PathBuf::new()];
    let mut examined = 0_usize;
    let mut stopped = stop();
    while !stopped {
        let Some(folder) = pending.pop() else {
            break;
        };
        let prefix = folder.to_string_lossy();
        // `walk` refuses a link swapped in since the parent's listing.
        let listed = root.walk(&folder).and_then(|dir| {
            dir.visit_entries_reporting(
                |entry| {
                    if entry.kind == EntryKind::Directory {
                        pending.push(folder.join(&entry.name));
                    }
                    let (seconds, nanos) = entry.identity.mtime;
                    snapshot.insert(
                        join_name(&prefix, &entry.name),
                        SnapshotEntry {
                            kind: kind_of(&entry),
                            len: entry.identity.size,
                            modified: u64::try_from(seconds).ok().zip(u32::try_from(nanos).ok()),
                            changed: entry.identity.ctime,
                            ino: entry.identity.ino,
                        },
                    );
                    examined += 1;
                    stopped = examined.is_multiple_of(STOP_CHECK) && stop();
                    Ok(!stopped)
                },
                |name, error| {
                    unread.entries.insert(join_name(&prefix, name), Arc::new(error));
                },
            )
        });
        if let Err(error) = listed {
            if !is_gone(&error) {
                unread.folders.insert(prefix.into_owned(), Arc::new(error));
            }
        }
    }
    (snapshot, unread, !stopped)
}

/// One scan: the walk, completed from `previous` where it could not look.
///
/// Also returns the folders that need an `overflow` row: those that could not
/// be read and have none yet, in path order. `named` holds the ones that have
/// one. A folder leaves it once it could be read again, and being hidden below
/// another unread folder does not count as that.
fn scan_workspace(
    workspace: &ContainedDir,
    previous: &HashMap<String, SnapshotEntry>,
    named: &mut HashSet<String>,
) -> (HashMap<String, SnapshotEntry>, Vec<UnreadFolder>) {
    let (mut current, unread) = workspace_snapshot(workspace);
    let unnamed = unnamed_folders(previous, &mut current, unread, named);
    (current, unnamed)
}

/// Complete `current` from `previous` where the walk could not look, and
/// return the folders that need an `overflow` row.
fn unnamed_folders(
    previous: &HashMap<String, SnapshotEntry>,
    current: &mut HashMap<String, SnapshotEntry>,
    unread: Unread,
    named: &mut HashSet<String>,
) -> Vec<UnreadFolder> {
    unread.keep(previous, current);
    let failing = unread.failing_folders();
    named.retain(|folder| failing.contains_key(folder.as_str()) || unread.hides(folder));
    failing
        .into_iter()
        .filter(|(folder, _)| !named.contains(*folder))
        .map(|(folder, error)| (folder.to_string(), Arc::clone(error)))
        .collect()
}

/// The difference between two scans, as events.
///
/// A path created and deleted entirely between two scans leaves no trace in
/// either snapshot and so produces nothing at all -- it is not recorded with a
/// guessed kind, because the monitor never saw it and inventing `file` for it
/// would be a claim it cannot support.
fn reconciliation_events(
    previous: &HashMap<String, SnapshotEntry>,
    current: &HashMap<String, SnapshotEntry>,
) -> Vec<QueuedEvent> {
    let mut paths = previous.keys().chain(current.keys()).cloned().collect::<Vec<_>>();
    paths.sort();
    paths.dedup();

    paths
        .into_iter()
        .filter_map(|path| match (previous.get(&path), current.get(&path)) {
            (None, Some(entry)) => Some(QueuedEvent {
                path,
                action: FileAction::Created,
                kind: entry.kind,
                size: entry.size(),
            }),
            (Some(entry), None) => Some(QueuedEvent {
                path,
                action: FileAction::Deleted,
                // The last snapshot is the only remaining witness to what
                // disappeared; there is nothing left to stat.
                kind: entry.kind,
                size: None,
            }),
            (Some(before), Some(after)) if before != after => Some(QueuedEvent {
                path,
                action: FileAction::Modified,
                kind: after.kind,
                size: after.size(),
            }),
            _ => None,
        })
        .collect()
}

/// Bound one scan's emission and rewind the baseline for what it defers.
///
/// Truncating used to be permanent: the overflow was logged, `current` became
/// the baseline, and the difference was never derived again. That is a hole an
/// attacker can steer, because events come out ordered by path -- 100k files
/// named `!...` push `.git/hooks/pre-commit` out of the window, and nothing in
/// the ledger says so.
///
/// Rewinding each deferred path to what `previous` held (or removing it, if
/// `previous` had never seen it) makes the loss temporary: the next scan
/// computes the same difference for that path and emits it. The order is a
/// delay, not a filter.
///
/// What a delay does cost is resolution, and only in one direction: a deferred
/// deletion whose path is re-created before the next scan surfaces as a
/// `Modified`, because that is what the two snapshots then differ by. Snapshot
/// polling has that blind spot at any interval -- a delete-and-recreate inside
/// one window reads the same way -- and deferral widens the window by one
/// scan for the paths it holds back. The `overflow` row says which windows
/// those were.
fn defer_overflow(
    batch: &mut Vec<QueuedEvent>,
    previous: &HashMap<String, SnapshotEntry>,
    current: &mut HashMap<String, SnapshotEntry>,
    max_batch: usize,
) -> usize {
    if batch.len() <= max_batch {
        return 0;
    }
    let deferred = batch.split_off(max_batch);
    for event in &deferred {
        match previous.get(&event.path) {
            Some(entry) => current.insert(event.path.clone(), entry.clone()),
            None => current.remove(&event.path),
        };
    }
    deferred.len()
}

/// The marker row for a window the monitor could not record in full.
fn overflow_event(deferred: usize) -> QueuedEvent {
    QueuedEvent {
        path: String::new(),
        action: FileAction::Overflow,
        kind: FileKind::Other,
        size: Some(deferred as u64),
    }
}

/// Whether a row is the marker of a full window, which names no path.
fn is_count_marker(event: &QueuedEvent) -> bool {
    event.action == FileAction::Overflow && event.size.is_some()
}

/// The marker row for a folder the walk could not read. Unlike the one for a
/// full window, it names the folder and has no count.
fn unread_event(folder: String) -> QueuedEvent {
    QueuedEvent {
        path: folder,
        action: FileAction::Overflow,
        kind: FileKind::Dir,
        size: None,
    }
}

/// The rows of one scan, and how many changes it saw. Rewinds in `current`
/// whatever is held back for the next scan.
///
/// Changes and unread folders together fill at most `max_batch` rows. Unread
/// folders may take half of it and changes the rest, and each may use what the
/// other leaves free, so neither a flood of locked folders nor a flood of
/// writes keeps the other out. A folder without room is not added to `named`,
/// so a later scan names it if it still cannot be read.
fn scan_rows(
    previous: &HashMap<String, SnapshotEntry>,
    current: &mut HashMap<String, SnapshotEntry>,
    unnamed: Vec<UnreadFolder>,
    named: &mut HashSet<String>,
    max_batch: usize,
) -> (Vec<QueuedEvent>, usize) {
    let mut batch = reconciliation_events(previous, current);
    let raw = batch.len();
    let half = max_batch / 2;
    let folders = unnamed.len().min(half.max(max_batch.saturating_sub(raw)));
    let deferred = defer_overflow(&mut batch, previous, current, max_batch - folders);
    if deferred > 0 {
        warn!(
            count = deferred,
            "fs-monitor scan overflow, events deferred to next scan"
        );
        // The marker goes in the same batch as the window it describes,
        // so the gap is read in place rather than inferred from a log.
        batch.push(overflow_event(deferred));
    }
    for (folder, error) in unnamed.into_iter().take(folders) {
        debug!(%folder, %error, "fs-monitor could not read a folder");
        named.insert(folder.clone());
        batch.push(unread_event(folder));
    }
    (batch, raw)
}

/// Everything the scan loop needs about the tree it watches.
struct ScanConfig {
    /// The mounted folders, walked by their own thread.
    mounts: Option<mounts::MountWatch>,
    /// The workload's start directory as a ledger path, or empty.
    workdir: String,
    workspace: ContainedDir,
    /// Cadence for the next scan; re-derived from each scan's own cost.
    interval: Duration,
    /// Rows of one scan, the count marker aside, before the rest is deferred
    /// to the next.
    /// Only the tests lower it; production is `MAX_QUEUE_SIZE`.
    max_batch: usize,
}

/// What every emission needs, bundled so the signature stays readable.
struct EmitContext<'a> {
    /// The workload's start directory as a ledger path, or empty.
    workdir: &'a str,
    db: &'a DbWriter,
    security_rules: &'a Arc<std::sync::RwLock<Arc<SecurityRuleSet>>>,
    trace_state: &'a Arc<std::sync::Mutex<TraceState>>,
}

/// Host-side file system monitor.
///
/// Watches the VirtioFS workspace directory by stat-based polling, on a
/// cadence it derives from its own scan cost. See the module doc for why the
/// loop is owned here rather than taken from `notify`.
pub struct FsMonitor {
    shutdown_tx: mpsc::Sender<()>,
    /// When the last scan of the mounts has to be over.
    deadline: Arc<OnceLock<Instant>>,
    /// JoinHandle stored so `shutdown_and_join` can sequence "fs_monitor
    /// fully flushed" before the caller tears down the DbWriter. Without
    /// this, the pending-event flush at shutdown raced with the WAL
    /// checkpoint -- the signal-driven explicit-cleanup pattern in
    /// capsem-process relies on fs events landing before the checkpoint.
    ///
    /// The wait it imposes is bounded: at most two scans and two emissions of
    /// the workspace, and the deadline for the mounts.
    /// A shutdown noticed mid-emission costs one extra cycle, to reconcile
    /// what was written while that batch was persisting, and never more.
    join_handle: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl FsMonitor {
    /// Start monitoring `workspace` and `mounts` and writing events to `db`,
    /// with paths relative to the workspace, or absolute guest paths for a
    /// mount outside its views. Open it with `crate::session::open_workspace`.
    pub fn start(
        workspace: ContainedDir,
        mounts: Mounts,
        db: Arc<DbWriter>,
        security_rules: Arc<std::sync::RwLock<Arc<SecurityRuleSet>>>,
        trace_state: Arc<std::sync::Mutex<TraceState>>,
    ) -> anyhow::Result<Self> {
        // The baseline walk is the same walk each scan performs, so it is also
        // the first measurement of what a scan costs.
        let scan_started = Instant::now();
        // Whatever this walk cannot read, the first scan names if it still cannot.
        let (snapshot, _) = workspace_snapshot(&workspace);
        let scan_duration = scan_started.elapsed();
        let poll_interval = poll_interval_for_scan(scan_duration);
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>(1);
        let deadline = Arc::new(OnceLock::new());
        let workdir = mounts.workdir.as_deref().map(mounts::ledger_path).unwrap_or_default();
        let watch = mounts::watch(mounts, &deadline)?;

        info!(dir = %workspace.path().display(), entries = snapshot.len(), scan_ms = scan_duration.as_millis(),
              poll_ms = poll_interval.as_millis(),
              "host fs-monitor started (poll mode, FSEvents unreliable for VirtioFS)");

        let join_handle = std::thread::Builder::new()
            .name("capsem-fs-monitor".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .expect("fs_monitor runtime");
                rt.block_on(Self::scan_loop(
                    shutdown_rx,
                    ScanConfig {
                        workspace,
                        mounts: watch,
                        workdir,
                        interval: poll_interval,
                        max_batch: MAX_QUEUE_SIZE,
                    },
                    snapshot,
                    db,
                    security_rules,
                    trace_state,
                ));
            })
            .expect("failed to spawn fs_monitor thread");

        Ok(Self {
            shutdown_tx,
            deadline,
            join_handle: std::sync::Mutex::new(Some(join_handle)),
        })
    }

    /// Signal the scan loop to reconcile and exit, then block until the
    /// worker thread has run its final flush into `DbWriter`. Idempotent.
    /// Call from a blocking context (e.g. `tokio::task::spawn_blocking`).
    /// `final_scan` bounds what is left to do on the mounts, a walk already
    /// under way included; the workspace is always scanned completely.
    pub fn shutdown_and_join(&self, final_scan: Duration) {
        // Set once: a second call does not extend the first one's time.
        let _ = self.deadline.set(Instant::now() + final_scan);
        let _ = self.shutdown_tx.blocking_send(());
        let handle = self.join_handle.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Scan, emit the difference, sleep for as long as the scan earned.
    ///
    /// Shutdown is one more scan and emission -- the same code path as any
    /// other cycle -- so the last writes before teardown land in the ledger
    /// without a second reconciliation mechanism to keep in step.
    async fn scan_loop(
        mut shutdown_rx: mpsc::Receiver<()>,
        config: ScanConfig,
        mut snapshot: HashMap<String, SnapshotEntry>,
        db: Arc<DbWriter>,
        security_rules: Arc<std::sync::RwLock<Arc<SecurityRuleSet>>>,
        trace_state: Arc<std::sync::Mutex<TraceState>>,
    ) {
        let mut mounts = config.mounts;
        let ctx = EmitContext {
            workdir: &config.workdir,
            db: &db,
            security_rules: &security_rules,
            trace_state: &trace_state,
        };
        let mut interval = config.interval;
        let mut stopping = false;
        let mut named = HashSet::new();

        loop {
            if !stopping {
                stopping = tokio::select! {
                    _ = shutdown_rx.recv() => true,
                    _ = tokio::time::sleep(interval) => false,
                };
            }

            let scan_started = Instant::now();
            let (mut current, unread) = scan_workspace(&config.workspace, &snapshot, &mut named);
            let mut scan_duration = scan_started.elapsed();
            let (mut batch, raw) = scan_rows(&snapshot, &mut current, unread, &mut named, config.max_batch);
            snapshot = current;
            // The limit covers the workspace and the mounts, workspace first.
            let room = config.max_batch - batch.iter().filter(|row| !is_count_marker(row)).count();
            if let Some(mounts) = &mounts {
                mounts.name_hidden(&mut batch);
            }
            let mut saw_shutdown = Self::emit_batch(&ctx, &batch, &mut shutdown_rx).await;
            if raw > 0 {
                debug!(raw, emitted = batch.len(), "fs-monitor scan");
            }
            let mut capped = true;
            // A stop noticed just now is served by the pass that ends the
            // monitor, which walks the mounts once more.
            if let Some(mounts) = mounts.as_mut().filter(|_| stopping || !saw_shutdown) {
                let pass = mounts.pass(&mut shutdown_rx, stopping, room).await;
                saw_shutdown |= Self::emit_batch(&ctx, &pass.rows, &mut shutdown_rx).await;
                saw_shutdown |= pass.saw_shutdown;
                if let Some(took) = pass.took {
                    scan_duration += took;
                    capped = false;
                }
            }

            if stopping {
                debug!("host fs-monitor stopped");
                break;
            }
            if saw_shutdown {
                // Go round once more so anything written while that batch was
                // being persisted is reconciled before the thread exits.
                stopping = true;
                continue;
            }

            let next = next_wait(scan_duration, capped);
            // Only a real change is worth a line: a workspace that grows into
            // a large install should say so, a scan that wobbles should not.
            // With mounts the wait has no upper limit, so a long one is said
            // each time.
            let long = mounts.is_some() && next > Duration::from_millis(POLL_INTERVAL_MAX_MS);
            if long || next > interval * 2 || next * 2 < interval {
                info!(
                    entries = snapshot.len(),
                    scan_ms = scan_duration.as_millis(),
                    poll_ms = next.as_millis(),
                    "host fs-monitor poll interval adapted to scan cost"
                );
            }
            interval = next;
        }
    }

    /// Write a scan's events, checking for shutdown between chunks.
    ///
    /// The check is a poll rather than a wait: a shutdown arriving mid-batch
    /// must be noticed promptly, but the batch is still finished, because the
    /// rows are the whole point of shutting down in order.
    async fn emit_batch(ctx: &EmitContext<'_>, batch: &[QueuedEvent], shutdown_rx: &mut mpsc::Receiver<()>) -> bool {
        let mut saw_shutdown = false;
        for chunk in batch.chunks(EMIT_CHUNK) {
            for event in chunk {
                Self::emit(ctx, event).await;
            }
            saw_shutdown |= shutdown_rx.try_recv().is_ok();
        }
        saw_shutdown
    }

    async fn emit(ctx: &EmitContext<'_>, event: &QueuedEvent) {
        // Recover a poisoned rules lock rather than panic: an unwrap here kills
        // the monitor thread, silently ending all fs-event recording. Matches
        // the trace_state recovery just below.
        let rules = ctx.security_rules.read().unwrap_or_else(|e| e.into_inner()).clone();
        let trace_id = {
            let state = ctx.trace_state.lock().unwrap_or_else(|e| e.into_inner());
            file_trace(&state, &event.path, ctx.workdir).or_else(capsem_foundation::telemetry::ambient_capsem_trace_id)
        };
        crate::security_engine::emit_file_security_write_and_rules(
            ctx.db,
            &rules,
            FileEvent {
                event_id: None,
                timestamp: SystemTime::now(),
                action: event.action,
                path: event.path.clone(),
                size: event.size,
                kind: event.kind,
                trace_id,
                credential_ref: None,
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests;
