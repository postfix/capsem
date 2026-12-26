//! Parts of the tree a walk cannot read: they are not deletions, and each is
//! named in the ledger.

use super::*;

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A guest hides a subtree from the walk with one `chmod`. Reading that as
/// "everything in it is gone" puts deletions in the ledger that never happened.
#[test]
fn an_unreadable_folder_keeps_its_entries_and_is_named_by_one_overflow_row() {
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("workspace/locked");
    std::fs::create_dir_all(locked.join("sub")).unwrap();
    std::fs::write(locked.join("sub/kept.txt"), "kept").unwrap();
    std::fs::write(dir.path().join("workspace/gone.txt"), "gone").unwrap();
    let (workspace, db_path, db, monitor) = monitor_over_new_workspace(dir.path());

    set_mode(&locked, 0o000);
    std::fs::remove_file(workspace.join("gone.txt")).unwrap();
    monitor.shutdown_and_join(LAST_SCAN);
    set_mode(&locked, 0o755);
    db.shutdown_blocking();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT action, path, size FROM fs_events WHERE action != 'modified' ORDER BY path")
        .unwrap();
    let rows: Vec<(String, String, Option<i64>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        vec![
            ("deleted".to_string(), "gone.txt".to_string(), None),
            ("overflow".to_string(), "locked".to_string(), None),
        ]
    );
}

/// A walk that holds a descriptor for every folder it has yet to visit runs
/// out of them in a wide tree. The limit is per process, so the walk runs in a
/// child that lowers its own.
#[test]
fn a_walk_holds_no_descriptor_per_waiting_folder() {
    const CHILD: &str = "CAPSEM_FS_MONITOR_NOFILE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fs_monitor::tests::unread::a_walk_holds_no_descriptor_per_waiting_folder",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(child.status.success() && stdout.contains("1 passed"), "{stdout}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for i in 0..200 {
        let folder = root.path().join(format!("d{i}"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("f"), "x").unwrap();
    }
    let workspace = ContainedDir::open_root(root.path()).unwrap();
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    limit.rlim_cur = 64;
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

    assert_eq!(workspace_snapshot(&workspace).0.len(), 400);
}

#[test]
fn a_folder_is_named_once_until_it_could_be_read_again() {
    let root = tempfile::tempdir().unwrap();
    let outer = root.path().join("outer");
    let inner = outer.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("f"), "x").unwrap();
    let workspace = ContainedDir::open_root(root.path()).unwrap();
    let mut named = HashSet::new();
    let mut snapshot = HashMap::new();
    let first = one_scan(&workspace, &mut snapshot, &mut named, MAX_QUEUE_SIZE);
    assert!(folders_named(&first).is_empty());

    // Each step changes one folder's mode, then scans.
    let steps: [(&Path, u32, &[&str]); 8] = [
        // Listable and not searchable, then not even listable.
        (&inner, 0o444, &["outer/inner"]),
        (&inner, 0o000, &[]),
        // Hidden below `outer`, `inner` has still not been read.
        (&outer, 0o000, &["outer"]),
        (&outer, 0o755, &[]),
        (&inner, 0o755, &[]),
        (&inner, 0o000, &["outer/inner"]),
        // The workspace itself, which has the empty path.
        (root.path(), 0o000, &[""]),
        (root.path(), 0o755, &[]),
    ];
    for (step, (folder, mode, expected)) in steps.into_iter().enumerate() {
        set_mode(folder, mode);
        let rows = one_scan(&workspace, &mut snapshot, &mut named, MAX_QUEUE_SIZE);
        assert_eq!(folders_named(&rows), expected, "step {step}");
        assert!(snapshot.contains_key("outer/inner/f"), "step {step} lost a kept entry");
    }
    set_mode(&inner, 0o755);
}

#[test]
fn an_entry_that_cannot_be_examined_is_kept_with_everything_below_it() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("d/x")).unwrap();
    std::fs::write(root.path().join("d/x/y"), "y").unwrap();
    std::fs::write(root.path().join("d/z"), "z").unwrap();
    let (previous, _) = workspace_snapshot(&ContainedDir::open_root(root.path()).unwrap());
    // `d/x` was listed and not examined; `d/z` was not listed at all.
    let unread = Unread {
        folders: HashMap::new(),
        entries: HashMap::from([("d/x".to_string(), Arc::new(std::io::ErrorKind::PermissionDenied.into()))]),
    };
    let mut current = HashMap::from([("d".to_string(), previous["d"].clone())]);

    unread.keep(&previous, &mut current);

    let mut kept: Vec<_> = current.keys().map(String::as_str).collect();
    kept.sort_unstable();
    assert_eq!(kept, ["d", "d/x", "d/x/y"]);
    assert_eq!(unread.failing_folders().into_keys().collect::<Vec<_>>(), ["d"]);
}

/// Only a folder that is no longer there takes its contents with it. A link or
/// a file at its name means the folder is gone; a refusal does not.
#[test]
fn a_folder_counts_as_gone_only_when_it_is_no_longer_a_folder() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("locked/child")).unwrap();
    std::fs::write(root.path().join("file"), "x").unwrap();
    std::os::unix::fs::symlink("locked", root.path().join("link")).unwrap();
    let workspace = ContainedDir::open_root(root.path()).unwrap();
    set_mode(&root.path().join("locked"), 0o000);

    let gone = |path: &str| is_gone(&workspace.walk(Path::new(path)).unwrap_err());
    let seen = ["absent", "file", "link", "locked/child"].map(gone);
    set_mode(&root.path().join("locked"), 0o755);

    assert_eq!(seen, [true, true, true, false]);
}

/// One scan of `workspace` as the loop runs it: the rows it writes, with
/// `snapshot` and `named` moved on to the next scan.
fn one_scan(
    workspace: &ContainedDir,
    snapshot: &mut HashMap<String, SnapshotEntry>,
    named: &mut HashSet<String>,
    max_batch: usize,
) -> Vec<QueuedEvent> {
    let (mut current, unread) = scan_workspace(workspace, snapshot, named);
    let (rows, _) = scan_rows(snapshot, &mut current, unread, named, max_batch);
    *snapshot = current;
    rows
}

/// The paths of the unread-folder rows: overflow rows without a count.
fn folders_named(rows: &[QueuedEvent]) -> Vec<&str> {
    rows.iter()
        .filter(|row| row.action == FileAction::Overflow && row.size.is_none())
        .map(|row| row.path.as_str())
        .collect()
}

/// A guest can lock any number of folders, so their rows count against the
/// same limit as changes. Neither kind may crowd the other out.
#[test]
fn unread_folder_rows_share_the_scan_limit_with_changes() {
    let root = tempfile::tempdir().unwrap();
    let folders: Vec<String> = (0..7).map(|i| format!("l{i}")).collect();
    for folder in &folders {
        std::fs::create_dir(root.path().join(folder)).unwrap();
        std::fs::write(root.path().join(folder).join("f"), "x").unwrap();
    }
    let workspace = ContainedDir::open_root(root.path()).unwrap();
    let (mut snapshot, _) = workspace_snapshot(&workspace);
    for folder in &folders {
        set_mode(&root.path().join(folder), 0o000);
    }
    for i in 0..5 {
        std::fs::write(root.path().join(format!("n{i}")), "x").unwrap();
    }

    // 7 unread folders and 12 changes: the locked folders and the new files.
    let mut named = HashSet::new();
    let mut scans = Vec::new();
    loop {
        let rows = one_scan(&workspace, &mut snapshot, &mut named, 4);
        if rows.is_empty() {
            break;
        }
        scans.push(rows);
        assert!(scans.len() <= 12, "the scans never went quiet");
    }

    for (scan, rows) in scans.iter().enumerate() {
        let markers = rows
            .iter()
            .filter(|row| row.size.is_some() && row.action == FileAction::Overflow);
        assert!(rows.len() - markers.count() <= 4, "scan {scan} wrote {rows:?}");
    }
    assert_eq!(folders_named(&scans[0]), ["l0", "l1"], "half the limit is theirs");
    let marker = scans[0]
        .iter()
        .find(|row| row.path.is_empty())
        .expect("changes were held back");
    assert_eq!(marker.size, Some(10), "the marker counts changes only");

    let mut all_named: Vec<_> = scans.iter().flat_map(|rows| folders_named(rows)).collect();
    all_named.sort_unstable();
    assert_eq!(all_named, folders, "each folder is named once");
    let changes = scans.iter().flatten().filter(|row| row.action != FileAction::Overflow);
    assert_eq!(changes.count(), 12, "every change is recorded once");

    // With no changes waiting, unread folders take the whole limit.
    named.clear();
    let rows = one_scan(&workspace, &mut snapshot, &mut named, 4);
    assert_eq!(folders_named(&rows), ["l0", "l1", "l2", "l3"]);
    assert_eq!(rows.len(), 4);

    for folder in &folders {
        set_mode(&root.path().join(folder), 0o755);
    }
}
