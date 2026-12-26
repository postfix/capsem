use super::*;
use std::path::Path;

const GENERATION: &str = "fc120782-2272-4b3d-a2e6-a26ee2f8ab61";

fn value(index: u8, mode: &str, folder: &Path) -> String {
    let metadata = std::fs::metadata(folder).unwrap();
    format!(
        "{index}:{mode}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        folder.display()
    )
}

fn spec(value: &str) -> MountSpec {
    value.parse().unwrap()
}

fn folder(root: &Path, name: &str) -> PathBuf {
    let path = root.canonicalize().unwrap().join(name);
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn a_value_keeps_every_character_of_its_path() {
    for path in ["/srv/a:b:c", "/srv/pro ject", "/srv/\u{fc}n\u{ef}c\u{f8}de/:", "/"] {
        let parsed = spec(&format!("3:ro:18446744073709551615:2:{path}"));
        assert_eq!(
            (
                parsed.index,
                parsed.read_only,
                parsed.dev,
                parsed.ino,
                parsed.path.as_path()
            ),
            (3, true, u64::MAX, 2, Path::new(path))
        );
    }
    assert!(!spec("0:rw:1:2:/srv/data").read_only);
}

#[test]
fn a_malformed_value_is_refused() {
    for value in [
        "",
        "0",
        "0:rw:1:2",
        "0:rw:1:2:",
        "0:rw:1:2:relative/path",
        "4:rw:1:2:/srv",
        "-1:rw:1:2:/srv",
        "x:rw:1:2:/srv",
        "0:RW:1:2:/srv",
        "0:w:1:2:/srv",
        "0:rw:x:2:/srv",
        "0:rw:1:0x2:/srv",
        "0:rw::2:/srv",
        "0:rw:18446744073709551616:2:/srv",
    ] {
        assert!(value.parse::<MountSpec>().is_err(), "accepted {value:?}");
    }
}

/// The top-level error of a mount that is not the checked folder.
fn refusal(result: Result<()>, index: u8) {
    let error = result.expect_err("the start must be refused");
    assert_eq!(
        error.to_string(),
        capsem_proto::host_mounts::identity_error(GENERATION, index),
        "{error:#}"
    );
    assert!(error.chain().count() > 1, "the cause follows: {error:#}");
}

fn start(values: &[String]) -> Result<()> {
    let specs: Vec<_> = values.iter().map(|value| spec(value)).collect();
    open(&specs, Some(GENERATION))?.verify()
}

#[test]
fn only_the_checked_folder_passes_and_every_other_case_gives_the_same_error() {
    let root = tempfile::tempdir().unwrap();
    let first = folder(root.path(), "first");
    let second = folder(root.path(), "second:two words \u{fc}");
    let good = [value(0, "rw", &first), value(1, "ro", &second)];
    start(&good).unwrap();

    // Another folder than the checked one, by inode and by device.
    let other = value(1, "ro", &first).replace(first.to_str().unwrap(), second.to_str().unwrap());
    refusal(start(&[good[0].clone(), other]), 1);
    let mut fields: Vec<&str> = good[0].splitn(5, ':').collect();
    fields[2] = "1";
    refusal(start(&[fields.join(":")]), 0);

    // Missing, and a link or a file in its place.
    std::fs::rename(&second, root.path().join("moved")).unwrap();
    refusal(start(&good), 1);
    std::os::unix::fs::symlink(root.path().join("moved"), &second).unwrap();
    refusal(start(&good), 1);
    std::fs::remove_file(&second).unwrap();
    std::fs::write(&second, b"not a folder").unwrap();
    refusal(start(&good), 1);
}

/// The service learns of a change made after its check at once: the process
/// ends before it prepares a VM.
#[test]
fn another_folder_is_refused_at_the_opening_already() {
    let root = tempfile::tempdir().unwrap();
    let project = folder(root.path(), "project");
    let checked = [spec(&value(0, "rw", &project))];
    std::fs::rename(&project, root.path().join("moved")).unwrap();
    std::fs::create_dir(&project).unwrap();
    refusal(open(&checked, Some(GENERATION)).map(drop), 0);
}

#[test]
fn a_folder_swapped_after_the_opening_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let project = folder(root.path(), "project");
    let elsewhere = folder(root.path(), "elsewhere");
    let checked = [spec(&value(0, "rw", &project))];

    let opened = open(&checked, Some(GENERATION)).unwrap();
    std::fs::rename(&project, root.path().join("moved")).unwrap();
    std::fs::create_dir(&project).unwrap();
    refusal(opened.verify(), 0);

    std::fs::remove_dir(&project).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &project).unwrap();
    refusal(opened.verify(), 0);
    refusal(opened.explain::<()>(Err(anyhow::anyhow!("a later step failed"))), 0);

    // Back in place: the step's own error stays.
    std::fs::remove_file(&project).unwrap();
    std::fs::rename(root.path().join("moved"), &project).unwrap();
    let error = opened.explain::<()>(Err(anyhow::anyhow!("a later step failed")));
    assert_eq!(error.unwrap_err().to_string(), "a later step failed");
    opened.verify().unwrap();
}

#[test]
fn mounts_must_be_numbered_in_order_and_belong_to_a_start() {
    let root = tempfile::tempdir().unwrap();
    let project = folder(root.path(), "project");
    for indexes in [vec![1], vec![0, 0], vec![0, 2]] {
        let specs: Vec<_> = indexes
            .iter()
            .map(|&index| spec(&value(index, "rw", &project)))
            .collect();
        assert!(open(&specs, Some(GENERATION)).is_err(), "{indexes:?}");
    }
    assert!(open(&[spec(&value(0, "rw", &project))], None).is_err());
    open(&[], None).unwrap().verify().unwrap();
}

#[tokio::test]
async fn each_mount_is_a_share_of_its_own_folder() {
    let root = tempfile::tempdir().unwrap();
    let first = folder(root.path(), "first");
    let second = folder(root.path(), "second");
    let specs = [spec(&value(0, "rw", &first)), spec(&value(1, "ro", &second))];
    let (worker, _broker) = std::os::unix::net::UnixStream::pair().unwrap();
    let grants = UpstreamGrantClient::start(worker).unwrap();
    let reserve = DiskReserve::from_settings(&Default::default());

    let shares = open(&specs, Some(GENERATION)).unwrap().shares(reserve, &grants);

    let seen: Vec<_> = shares
        .iter()
        .map(|share| {
            let authority = share.metadata_authority.as_ref().expect("a mount has an authority");
            let masks = (authority.mode_mask(true), authority.mode_mask(false));
            assert_eq!(share.disk_reserve, Some(reserve));
            assert!(share.host_edits);
            assert_eq!(masks, (0o3777, 0o1777));
            (share.tag.as_str(), share.host_path.clone(), share.read_only)
        })
        .collect();
    assert_eq!(
        seen,
        [("capsem-mount-0", first, false), ("capsem-mount-1", second, true)]
    );
}

#[test]
fn a_target_is_parsed_with_every_character_of_its_path() {
    let parsed: MountTarget = "3:/workspace/a:b c".parse().unwrap();
    assert_eq!((parsed.index, parsed.target.as_str()), (3, "/workspace/a:b c"));
    for value in ["", "0", "0:", "0:relative", "4:/srv", "x:/srv"] {
        assert!(value.parse::<MountTarget>().is_err(), "accepted {value:?}");
    }
}

#[test]
fn the_monitor_gets_each_folder_with_its_target() {
    let root = tempfile::tempdir().unwrap();
    let first = folder(root.path(), "first");
    let second = folder(root.path(), "second");
    let specs = [spec(&value(0, "rw", &first)), spec(&value(1, "ro", &second))];
    let opened = open(&specs, Some(GENERATION)).unwrap();
    let targets: Vec<MountTarget> = ["0:/workspace/first", "1:/srv/second"]
        .iter()
        .map(|value| value.parse().unwrap())
        .collect();
    let started = std::time::SystemTime::now();

    let mounts = opened
        .monitored(&targets, Some("/workspace/first".into()), started)
        .unwrap();

    let seen: Vec<_> = mounts
        .folders
        .iter()
        .map(|mount| (mount.target.as_str(), mount.folder.metadata().unwrap().ino()))
        .collect();
    let ino = |path: &Path| std::fs::metadata(path).unwrap().ino();
    assert_eq!(seen, [("/workspace/first", ino(&first)), ("/srv/second", ino(&second))]);
    assert_eq!(mounts.workdir.as_deref(), Some("/workspace/first"));
    assert_eq!(mounts.started, started);
    assert!(
        opened.monitored(&targets[..1], None, started).is_err(),
        "a mount without a target"
    );
    let swapped = [targets[1].clone(), targets[0].clone()];
    assert!(
        opened.monitored(&swapped, None, started).is_err(),
        "targets out of order"
    );
}
