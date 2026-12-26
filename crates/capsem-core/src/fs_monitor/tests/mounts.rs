//! Mounted host folders: their ledger paths, and what the last scan does.

use super::*;
use std::sync::OnceLock;
use std::time::SystemTime;

/// A workspace and one host folder for each target.
struct Vm {
    dir: tempfile::TempDir,
    targets: &'static [&'static str],
}

impl Vm {
    fn new(targets: &'static [&'static str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("workspace")).unwrap();
        for index in 0..targets.len() {
            std::fs::create_dir(dir.path().join(format!("m{index}"))).unwrap();
        }
        Self { dir, targets }
    }

    fn workspace(&self) -> PathBuf {
        self.dir.path().join("workspace")
    }

    fn mount(&self, index: usize) -> PathBuf {
        self.dir.path().join(format!("m{index}"))
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("session.db")
    }

    fn start(&self) -> (Arc<DbWriter>, FsMonitor) {
        let db = Arc::new(DbWriter::open(&self.db_path(), 64).unwrap());
        let folders = self
            .targets
            .iter()
            .enumerate()
            .map(|(index, target)| MountedFolder {
                folder: ContainedDir::open_root(&self.mount(index)).unwrap(),
                target: (*target).to_string(),
            })
            .collect();
        let monitor = FsMonitor::start(
            ContainedDir::open_root(&self.workspace()).unwrap(),
            Mounts {
                folders,
                workdir: None,
                started: SystemTime::now(),
            },
            Arc::clone(&db),
            empty_security_rules(),
            empty_trace_state(),
        )
        .unwrap();
        // File times come from the kernel's coarse clock, which lags the start
        // time by up to a tick. A guest cannot write that soon after it.
        std::thread::sleep(Duration::from_millis(20));
        (db, monitor)
    }

    /// Every row as `(path, action, kind)`, ordered by path.
    fn rows(&self) -> Vec<(String, String, String)> {
        let conn = rusqlite::Connection::open(self.db_path()).unwrap();
        let mut stmt = conn
            .prepare("SELECT path, action, kind FROM fs_events ORDER BY path, action")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn paths(&self) -> Vec<String> {
        self.rows().into_iter().map(|row| row.0).collect()
    }
}

/// Below `/workspace` and `/home` a mount is part of the workspace view. A
/// workspace file under a mount point is not what the workload sees there, so
/// it is named by its path in the VM.
#[test]
fn a_change_is_recorded_once_with_the_path_the_target_gives_it() {
    let vm = Vm::new(&["/workspace/my-app", "/home/notes", "/srv/data"]);
    std::fs::create_dir(vm.workspace().join("my-app")).unwrap();
    let (db, monitor) = vm.start();

    for index in 0..3 {
        std::fs::write(vm.mount(index).join("made.txt"), "x").unwrap();
    }
    std::fs::write(vm.workspace().join("my-app/hidden.txt"), "x").unwrap();
    std::fs::write(vm.workspace().join("beside.txt"), "x").unwrap();
    monitor.shutdown_and_join(LAST_SCAN);
    db.shutdown_blocking();

    let files: Vec<String> = vm
        .rows()
        .into_iter()
        .filter(|row| row.2 == "file")
        .map(|row| row.0)
        .collect();
    assert_eq!(
        files,
        [
            "/root/my-app/hidden.txt",
            "/srv/data/made.txt",
            "beside.txt",
            "my-app/made.txt",
            "notes/made.txt",
        ]
    );
}

/// A stop that leaves no time for the mounts still records the workspace, and
/// marks the gap instead of reading an unfinished walk as deletions.
#[test]
fn a_last_scan_without_time_marks_each_mount_and_keeps_the_workspace() {
    let vm = Vm::new(&["/workspace/my-app", "/srv/data"]);
    std::fs::write(vm.mount(0).join("kept.txt"), "x").unwrap();
    std::fs::write(vm.mount(1).join("kept.txt"), "x").unwrap();
    let (db, monitor) = vm.start();

    std::fs::write(vm.workspace().join("last.txt"), "x").unwrap();
    monitor.shutdown_and_join(Duration::ZERO);
    db.shutdown_blocking();

    let rows = vm.rows();
    let paths = vm.paths();
    assert!(paths.contains(&"last.txt".to_string()), "{rows:?}");
    assert!(!rows.iter().any(|row| row.1 == "deleted"), "{rows:?}");
    let gaps: Vec<&str> = rows
        .iter()
        .filter(|row| row.1 == "overflow")
        .map(|row| row.0.as_str())
        .collect();
    assert_eq!(gaps, ["/srv/data", "my-app"]);
}

/// A watch over the mounts of `vm` that walks only when a test answers it.
struct Watched {
    watch: super::super::mounts::MountWatch,
    walker: super::super::mounts::Walker,
    folders: Vec<ContainedDir>,
    deadline: Arc<OnceLock<std::time::Instant>>,
    shutdown: mpsc::Receiver<()>,
    _sender: mpsc::Sender<()>,
}

impl Watched {
    fn new(vm: &Vm) -> Self {
        let targets: Vec<String> = vm.targets.iter().map(|target| (*target).to_string()).collect();
        let deadline = Arc::new(OnceLock::new());
        let (mut watch, walker) =
            super::super::mounts::MountWatch::new(&targets, SystemTime::now(), Arc::clone(&deadline));
        watch.limit = Duration::from_millis(50);
        let (sender, shutdown) = mpsc::channel(1);
        // Past the coarse clock's tick, so a later write is not older.
        std::thread::sleep(Duration::from_millis(20));
        Self {
            watch,
            walker,
            folders: (0..targets.len())
                .map(|index| ContainedDir::open_root(&vm.mount(index)).unwrap())
                .collect(),
            deadline,
            shutdown,
            _sender: sender,
        }
    }

    /// Run the walk that was asked for, if one was.
    fn answer(&self) -> bool {
        let asked = self.walker.requests.try_recv().is_ok();
        if asked {
            self.walker.answer(&self.folders, &self.deadline);
        }
        asked
    }

    async fn pass(&mut self, stopping: bool, max_rows: usize) -> super::super::mounts::MountPass {
        self.watch.pass(&mut self.shutdown, stopping, max_rows).await
    }
}

fn brief(rows: &[QueuedEvent]) -> Vec<(&str, FileAction, Option<u64>)> {
    rows.iter()
        .map(|row| {
            (
                row.path.as_str(),
                row.action,
                (row.action == FileAction::Overflow).then_some(row.size).flatten(),
            )
        })
        .collect()
}

/// The first scan runs while the workload already writes, so a file that was
/// touched after the VM process started is a change, not part of the start.
/// What is left over keeps that action.
#[tokio::test]
async fn the_first_scan_records_what_changed_since_the_start_as_modified() {
    let vm = Vm::new(&["/srv/data"]);
    std::fs::write(vm.mount(0).join("old.txt"), "x").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut watched = Watched::new(&vm);
    for i in 0..3 {
        std::fs::write(vm.mount(0).join(format!("new{i}")), "x").unwrap();
    }

    assert!(watched.answer(), "the first scan is asked for at the start");
    let first = watched.pass(false, 2).await;
    assert_eq!(
        brief(&first.rows),
        [
            ("/srv/data/new0", FileAction::Modified, None),
            ("/srv/data/new1", FileAction::Modified, None),
            ("", FileAction::Overflow, Some(1)),
        ]
    );
    assert!(first.took.is_some());

    std::fs::write(vm.mount(0).join("later"), "x").unwrap();
    let second = tokio::join!(watched.watch.pass(&mut watched.shutdown, false, 10), async {
        while watched.walker.requests.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
        watched.walker.answer(&watched.folders, &watched.deadline);
    })
    .0;
    assert_eq!(
        brief(&second.rows),
        [
            ("/srv/data/later", FileAction::Created, None),
            ("/srv/data/new2", FileAction::Modified, None),
        ]
    );
}

/// A mount that does not answer is named once, counts as absent, and is
/// compared when its answer arrives.
#[tokio::test]
async fn a_mount_walk_without_an_answer_is_marked_once_and_compared_later() {
    let vm = Vm::new(&["/workspace/my-app", "/srv/data"]);
    let mut watched = Watched::new(&vm);
    std::fs::write(vm.mount(1).join("new"), "x").unwrap();

    let gave_up = watched.pass(false, 10).await;
    assert_eq!(
        brief(&gave_up.rows),
        [
            ("my-app", FileAction::Overflow, None),
            ("/srv/data", FileAction::Overflow, None),
        ]
    );
    assert!(gave_up.took.is_none());

    watched.watch.limit = Duration::from_secs(60);
    let absent = tokio::time::timeout(Duration::from_secs(1), watched.pass(false, 10))
        .await
        .expect("the following passes do not wait");
    assert!(absent.rows.is_empty() && absent.took.is_none());

    assert!(watched.answer());
    assert!(!watched.answer(), "only one walk is asked for while one is under way");
    let late = watched.pass(false, 10).await;
    assert_eq!(brief(&late.rows), [("/srv/data/new", FileAction::Modified, None)]);
    assert!(late.took.is_some());
}

/// The last scan waits no longer than its deadline, and the workspace rows are
/// written although a mount never answers.
#[tokio::test]
async fn a_stop_with_a_hung_mount_writes_the_workspace_rows_and_marks_the_mount() {
    let vm = Vm::new(&["/srv/data"]);
    let watched = Watched::new(&vm);
    let db = Arc::new(DbWriter::open(&vm.db_path(), 64).unwrap());
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let workspace = ContainedDir::open_root(&vm.workspace()).unwrap();
    let mut watch = watched.watch;
    watch.limit = Duration::from_secs(60);
    let scan = tokio::spawn(FsMonitor::scan_loop(
        shutdown_rx,
        ScanConfig {
            workspace,
            interval: Duration::from_millis(10),
            max_batch: MAX_QUEUE_SIZE,
            mounts: Some(watch),
            workdir: String::new(),
        },
        HashMap::new(),
        Arc::clone(&db),
        empty_security_rules(),
        empty_trace_state(),
    ));
    std::fs::write(vm.workspace().join("during"), "x").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while {
        db.flush().await;
        vm.paths().is_empty()
    } {
        assert!(
            std::time::Instant::now() < deadline,
            "the workspace row waits for the mount"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    watched
        .deadline
        .set(std::time::Instant::now() + Duration::from_millis(100))
        .unwrap();
    shutdown_tx.send(()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), scan)
        .await
        .expect("the deadline ends the wait")
        .unwrap();
    let teardown = Arc::clone(&db);
    tokio::task::spawn_blocking(move || teardown.shutdown_blocking())
        .await
        .unwrap();
    assert_eq!(
        vm.rows(),
        [
            ("/srv/data".into(), "overflow".into(), "dir".into()),
            ("during".into(), "created".into(), "file".into()),
        ]
    );
}

#[test]
fn only_a_vm_without_an_answering_mount_has_its_wait_capped() {
    let slow = Duration::from_secs(30);
    assert_eq!(next_wait(slow, true), Duration::from_secs(10));
    assert_eq!(next_wait(slow, false), Duration::from_secs(300));
    assert_eq!(next_wait(Duration::from_millis(1), false), Duration::from_millis(500));
}

#[test]
fn a_walk_past_its_deadline_stops_within_256_entries_and_is_unfinished() {
    let root = tempfile::tempdir().unwrap();
    for i in 0..600 {
        std::fs::write(root.path().join(format!("f{i}")), "").unwrap();
    }
    let folder = ContainedDir::open_root(root.path()).unwrap();
    let mut asked = 0;
    let (entries, _, finished) = snapshot(&folder, || {
        asked += 1;
        asked > 1
    });
    assert!(!finished);
    assert!(entries.len() <= 256, "{}", entries.len());
}

/// An agent that starts in the project names a file from there, and the ledger
/// names it from the workspace.
#[test]
fn a_file_named_relative_to_the_start_directory_keeps_its_call() {
    let mut state = TraceState::new();
    state.register_tool_file_hints("call", [r#"{"path":"src/main.rs"}"#]);
    assert_eq!(
        file_trace(&state, "my-app/src/main.rs", "my-app").as_deref(),
        Some("call")
    );
    assert_eq!(file_trace(&state, "src/main.rs", "my-app").as_deref(), Some("call"));
    assert_eq!(
        file_trace(&state, "/srv/app/src/main.rs", "/srv/app").as_deref(),
        Some("call")
    );
    assert_eq!(file_trace(&state, "other/src/main.rs", "my-app"), None);
    assert_eq!(file_trace(&state, "my-app/src/main.rs", ""), None);
    assert_eq!(file_trace(&state, "/root/src/main.rs", "my-app"), None, "a hidden file");
    assert_eq!(super::super::mounts::ledger_path("/home/my-app"), "my-app");
    assert_eq!(super::super::mounts::ledger_path("/workspace"), "");
    assert_eq!(super::super::mounts::ledger_path("/srv/app"), "/srv/app");
}

/// The monitor never opens a file, so a `.env` in a mounted project gives the
/// credential broker nothing to take.
#[test]
fn a_dot_env_in_a_mount_creates_no_credential() {
    let vm = Vm::new(&["/workspace/my-app"]);
    let (db, monitor) = vm.start();
    std::fs::write(vm.mount(0).join(".env"), "OPENAI_API_KEY=sk-mounted\n").unwrap();
    monitor.shutdown_and_join(LAST_SCAN);
    db.shutdown_blocking();

    let conn = rusqlite::Connection::open(vm.db_path()).unwrap();
    let (path, credential): (String, Option<String>) = conn
        .query_row(
            "SELECT path, credential_ref FROM fs_events WHERE kind = 'file'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((path.as_str(), credential), ("my-app/.env", None));
}

/// Until a walk has listed a mount, nothing is known of what it held.
#[tokio::test]
async fn a_mount_that_could_not_be_listed_stays_in_its_first_scan() {
    use std::os::unix::fs::PermissionsExt;
    let vm = Vm::new(&["/srv/data"]);
    std::fs::write(vm.mount(0).join("old.txt"), "x").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut watched = Watched::new(&vm);
    std::fs::set_permissions(vm.mount(0), std::fs::Permissions::from_mode(0o000)).unwrap();

    assert!(watched.answer());
    let locked = watched.pass(false, 10).await;
    std::fs::set_permissions(vm.mount(0), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(brief(&locked.rows), [("/srv/data", FileAction::Overflow, None)]);

    watched.watch.limit = Duration::from_secs(60);
    let readable = tokio::join!(watched.watch.pass(&mut watched.shutdown, false, 10), async {
        while watched.walker.requests.try_recv().is_err() {
            tokio::task::yield_now().await;
        }
        watched.walker.answer(&watched.folders, &watched.deadline);
    })
    .0;
    assert!(readable.rows.is_empty(), "{:?}", readable.rows);
}
