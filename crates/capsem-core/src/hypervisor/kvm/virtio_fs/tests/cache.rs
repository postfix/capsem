//! A share the host edits while the guest uses it (`host_edits`): the guest
//! drops cached contents on a change, and a file the host renamed over or
//! deleted is never mixed up with the file now at its name.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;

use super::metadata_tests::mount_processor as mount;
use super::tests::{build_request, lookup, make_header, open_file, response_error, temp_share, test_processor};
use super::*;

/// The flags the server accepts when the guest offers `flags`.
fn negotiate(proc: &mut FuseProcessor, flags: u32) -> u32 {
    let init = FuseInitIn {
        major: 7,
        minor: 38,
        max_readahead: 131_072,
        flags,
    };
    let response = proc.handle_request(&build_request(&make_header(FUSE_INIT, 0, 1), fuse::as_bytes(&init)));
    assert_eq!(response_error(&response), 0);
    fuse::read_struct::<FuseInitOut>(&response[std::mem::size_of::<FuseOutHeader>()..])
        .unwrap()
        .flags
}

#[test]
fn only_a_share_the_host_edits_accepts_automatic_invalidation() {
    let dir = temp_share("cache-negotiate");
    let offered = FUSE_AUTO_INVAL_DATA | FUSE_ASYNC_READ;

    assert_eq!(negotiate(&mut mount_processor(&dir), offered), offered);
    assert_eq!(negotiate(&mut mount_processor(&dir), FUSE_ASYNC_READ), FUSE_ASYNC_READ);
    assert_eq!(negotiate(&mut test_processor(&dir), offered), FUSE_ASYNC_READ);
}

// ---------------------------------------------------------------------------
// Files replaced on the host. Every row of the design's table is tried on a
// file the host replaced and on one it deleted.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum HostChange {
    Replaced,
    Deleted,
}

const CHANGES: [HostChange; 2] = [HostChange::Replaced, HostChange::Deleted];
const OLD: &[u8] = b"old contents";
const NEW: &[u8] = b"new";

fn mount_processor(dir: &Path) -> FuseProcessor {
    mount(dir, false)
}

/// What the host does to `name`: an editor or Git writes a new file and
/// renames it over the old one, or the file is deleted.
fn host_change(dir: &Path, name: &str, change: HostChange) {
    match change {
        HostChange::Replaced => {
            let new = dir.join(format!("{name}.new"));
            std::fs::write(&new, NEW).unwrap();
            std::fs::rename(new, dir.join(name)).unwrap();
        }
        HostChange::Deleted => std::fs::remove_file(dir.join(name)).unwrap(),
    }
}

/// A mount holding the file `f`, which the guest has looked up.
struct Looked {
    dir: std::path::PathBuf,
    proc: FuseProcessor,
    node: u64,
}

fn looked_up(test: &str, change: HostChange) -> Looked {
    let dir = temp_share(&format!("{test}-{change:?}"));
    std::fs::write(dir.join("f"), OLD).unwrap();
    let mut proc = mount_processor(&dir);
    let node = lookup(&mut proc, 1, "f").unwrap();
    Looked { dir, proc, node }
}

/// What the host left at `f`: the new file unchanged, or still nothing.
fn assert_host_file_untouched(dir: &Path, change: HostChange) {
    match change {
        HostChange::Replaced => assert_eq!(std::fs::read(dir.join("f")).unwrap(), NEW),
        HostChange::Deleted => assert!(!dir.join("f").exists()),
    }
}

fn reply_body<T: Copy>(response: &[u8]) -> Result<T, i32> {
    match response_error(response) {
        0 => Ok(fuse::read_struct(&response[std::mem::size_of::<FuseOutHeader>()..]).unwrap()),
        error => Err(error),
    }
}

fn request(proc: &mut FuseProcessor, opcode: u32, node: u64, body: &[u8]) -> Vec<u8> {
    proc.handle_request(&build_request(&make_header(opcode, node, 7), body))
}

fn getattr(proc: &mut FuseProcessor, node: u64, fh: Option<u64>) -> Result<FuseAttr, i32> {
    let input = FuseGetattrIn {
        getattr_flags: if fh.is_some() { FUSE_GETATTR_FH } else { 0 },
        dummy: 0,
        fh: fh.unwrap_or(0),
    };
    let response = request(proc, FUSE_GETATTR, node, fuse::as_bytes(&input));
    reply_body::<FuseAttrOut>(&response).map(|out| out.attr)
}

#[test]
fn getattr_with_a_handle_answers_from_the_open_file() {
    for change in CHANGES {
        let mut t = looked_up("getattr-handle", change);
        let fh = open_file(&mut t.proc, t.node, libc::O_RDONLY as u32).unwrap();
        host_change(&t.dir, "f", change);

        let attr = getattr(&mut t.proc, t.node, Some(fh)).unwrap();
        assert_eq!(attr.size, OLD.len() as u64, "{change:?}");
        assert_eq!(attr.ino, t.node);
    }
}

#[test]
fn getattr_refuses_a_handle_that_is_not_a_file_of_the_node() {
    let mut t = looked_up("getattr-foreign-handle", HostChange::Replaced);
    std::fs::write(t.dir.join("g"), b"g").unwrap();
    let other = lookup(&mut t.proc, 1, "g").unwrap();
    let other_fh = open_file(&mut t.proc, other, libc::O_RDONLY as u32).unwrap();

    for fh in [other_fh, 9999] {
        assert_eq!(getattr(&mut t.proc, t.node, Some(fh)).unwrap_err(), -libc::EBADF);
    }
}

#[test]
fn getattr_without_a_handle_answers_from_an_open_file_of_the_node() {
    for change in CHANGES {
        let mut t = looked_up("getattr-open", change);
        open_file(&mut t.proc, t.node, libc::O_RDONLY as u32).unwrap();
        host_change(&t.dir, "f", change);

        let attr = getattr(&mut t.proc, t.node, None).unwrap();
        assert_eq!(attr.size, OLD.len() as u64, "{change:?}");
        // A body too short to hold a handle names none.
        let response = request(&mut t.proc, FUSE_GETATTR, t.node, &[]);
        assert_eq!(
            reply_body::<FuseAttrOut>(&response).unwrap().attr.size,
            OLD.len() as u64
        );
    }
}

#[test]
fn getattr_without_a_handle_or_open_file_is_stale() {
    for change in CHANGES {
        let mut t = looked_up("getattr-stale", change);
        host_change(&t.dir, "f", change);

        assert_eq!(
            getattr(&mut t.proc, t.node, None).unwrap_err(),
            -libc::ESTALE,
            "{change:?}"
        );
        // Still stale once the node has lost its path.
        assert_eq!(getattr(&mut t.proc, t.node, None).unwrap_err(), -libc::ESTALE);
    }
}

#[test]
fn lookup_and_create_name_the_file_now_at_the_path() {
    let create = |proc: &mut FuseProcessor| {
        let input = FuseCreateIn {
            flags: libc::O_RDWR as u32,
            mode: 0o644,
            umask: 0,
            open_flags: 0,
        };
        let mut body = fuse::as_bytes(&input).to_vec();
        body.extend_from_slice(b"f\0");
        reply_body::<FuseEntryOut>(&request(proc, FUSE_CREATE, 1, &body))
    };
    for change in CHANGES {
        let mut t = looked_up("lookup-new-node", change);
        host_change(&t.dir, "f", change);
        match change {
            HostChange::Replaced => assert_ne!(lookup(&mut t.proc, 1, "f").unwrap(), t.node),
            HostChange::Deleted => assert_eq!(lookup(&mut t.proc, 1, "f").unwrap_err(), -libc::ENOENT),
        }

        let mut t = looked_up("create-new-node", change);
        host_change(&t.dir, "f", change);
        let entry = create(&mut t.proc).unwrap();
        assert_ne!(entry.nodeid, t.node, "{change:?}");
        let left: &[u8] = if change == HostChange::Replaced { NEW } else { b"" };
        assert_eq!(entry.attr.size, left.len() as u64);
        assert_eq!(std::fs::read(t.dir.join("f")).unwrap(), left);
    }
}

/// The guest keeps a name for a second without asking again, so these opens
/// come without a LOOKUP after the change.
#[test]
fn open_of_a_replaced_or_deleted_node_is_stale_and_truncates_nothing() {
    for change in CHANGES {
        for flags in [libc::O_RDONLY, libc::O_RDWR, libc::O_WRONLY | libc::O_TRUNC] {
            let mut t = looked_up(&format!("open-stale-{flags}"), change);
            host_change(&t.dir, "f", change);

            let error = open_file(&mut t.proc, t.node, flags as u32).unwrap_err();
            assert_eq!(error, -libc::ESTALE, "{change:?} {flags:#x}");
            assert_host_file_untouched(&t.dir, change);
        }
    }
}

#[test]
fn open_of_a_node_replaced_by_another_type_is_stale() {
    type Make = fn(&Path);
    let others: [(&str, Make); 3] = [
        ("folder", |path| std::fs::create_dir(path).unwrap()),
        ("outside-link", |path| {
            std::os::unix::fs::symlink("/etc/hostname", path).unwrap()
        }),
        ("socket", |path| {
            drop(std::os::unix::net::UnixListener::bind(path).unwrap())
        }),
    ];
    for (name, make) in others {
        let mut t = looked_up(&format!("open-{name}"), HostChange::Deleted);
        std::fs::remove_file(t.dir.join("f")).unwrap();
        make(&t.dir.join("f"));
        let error = open_file(&mut t.proc, t.node, libc::O_RDONLY as u32).unwrap_err();
        assert_eq!(error, -libc::ESTALE, "{name}");
    }
}

#[test]
fn open_still_truncates_an_unchanged_file_only_with_write_access() {
    let mut t = looked_up("open-truncate", HostChange::Replaced);
    for flags in [
        libc::O_RDONLY | libc::O_TRUNC,
        libc::O_WRONLY | libc::O_APPEND | libc::O_TRUNC,
    ] {
        let error = open_file(&mut t.proc, t.node, flags as u32).unwrap_err();
        assert_eq!(error, -libc::EIO, "{flags:#x}");
        assert_eq!(std::fs::read(t.dir.join("f")).unwrap(), OLD);
    }
    open_file(&mut t.proc, t.node, (libc::O_WRONLY | libc::O_TRUNC) as u32).unwrap();
    assert_eq!(std::fs::read(t.dir.join("f")).unwrap(), b"");
}

fn attributes(valid: u32, fh: u64) -> FuseSetAttrIn {
    FuseSetAttrIn {
        valid,
        padding: 0,
        fh,
        size: 0,
        lock_owner: 0,
        atime: 0,
        mtime: 1_000,
        ctime: 0,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: 0o700,
        unused4: 0,
        uid: 0,
        gid: 0,
        unused5: 0,
    }
}

fn setattr(proc: &mut FuseProcessor, node: u64, valid: u32, fh: u64) -> Result<FuseAttr, i32> {
    let response = request(proc, FUSE_SETATTR, node, fuse::as_bytes(&attributes(valid, fh)));
    reply_body::<FuseAttrOut>(&response).map(|out| out.attr)
}

fn contents(proc: &mut FuseProcessor, fh: u64) -> Vec<u8> {
    let mut file = proc.file_handles.get_file(fh).unwrap().try_clone().unwrap();
    std::io::Seek::rewind(&mut file).unwrap();
    let mut contents = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut contents).unwrap();
    contents
}

/// What a guest's `ftruncate` sends.
#[test]
fn emptying_a_replaced_or_deleted_file_leaves_the_host_file_unchanged() {
    for change in CHANGES {
        let mut t = looked_up("setattr-size-handle", change);
        let fh = open_file(&mut t.proc, t.node, libc::O_RDWR as u32).unwrap();
        host_change(&t.dir, "f", change);

        let attr = setattr(&mut t.proc, t.node, FATTR_SIZE | FATTR_FH, fh).unwrap();
        assert_eq!(attr.size, 0, "{change:?}");
        assert_eq!(contents(&mut t.proc, fh), b"", "the open file was not emptied");
        assert_host_file_untouched(&t.dir, change);
    }
}

/// The path is not opened at all: a file made read-only since the guest opened
/// it can still be truncated through the handle.
#[test]
fn a_size_change_with_a_handle_never_uses_the_path() {
    let mut t = looked_up("setattr-handle-only", HostChange::Replaced);
    let fh = open_file(&mut t.proc, t.node, libc::O_RDWR as u32).unwrap();
    std::fs::set_permissions(t.dir.join("f"), std::os::unix::fs::PermissionsExt::from_mode(0o400)).unwrap();

    setattr(&mut t.proc, t.node, FATTR_SIZE | FATTR_FH, fh).unwrap();
    assert_eq!(std::fs::read(t.dir.join("f")).unwrap(), b"");
    for foreign in [fh + 1, u64::MAX] {
        let error = setattr(&mut t.proc, t.node, FATTR_SIZE | FATTR_FH, foreign).unwrap_err();
        assert_eq!(error, -libc::EBADF);
    }
}

#[test]
fn setattr_by_path_on_a_replaced_or_deleted_node_changes_nothing() {
    // The kernel sends the first after OPEN for O_TRUNC: it names no handle.
    let requests = [
        FATTR_SIZE,
        FATTR_MODE,
        FATTR_MTIME,
        FATTR_UID,
        FATTR_MODE | FATTR_SIZE | FATTR_FH,
        FATTR_MTIME | FATTR_SIZE | FATTR_FH,
    ];
    for change in CHANGES {
        for valid in requests {
            let mut t = looked_up(&format!("setattr-stale-{valid}"), change);
            let fh = open_file(&mut t.proc, t.node, libc::O_RDWR as u32).unwrap();
            host_change(&t.dir, "f", change);
            let before = std::fs::metadata(t.dir.join("f")).ok();

            let error = setattr(&mut t.proc, t.node, valid, fh).unwrap_err();
            assert_eq!(error, -libc::ESTALE, "{change:?} {valid:#x}");
            assert_eq!(contents(&mut t.proc, fh), OLD);
            assert_host_file_untouched(&t.dir, change);
            if let Some(before) = before {
                let after = std::fs::metadata(t.dir.join("f")).unwrap();
                assert_eq!((after.mode(), after.mtime()), (before.mode(), before.mtime()));
            }
        }
    }
}

/// An authority during whose mode change the host puts another file at the
/// path, after the node was compared and before the path is used again.
struct ReplacingAuthority(std::path::PathBuf);

impl crate::GuestMetadataAuthority for ReplacingAuthority {
    fn set_mode(&self, relative_path: &[u8], _mode: u16) -> std::io::Result<()> {
        let name = std::str::from_utf8(relative_path).unwrap();
        host_change(&self.0, name, HostChange::Replaced);
        Ok(())
    }

    fn set_times(
        &self,
        _: &[u8],
        _: capsem_proto::upstream_grant::GuestFileTime,
        _: capsem_proto::upstream_grant::GuestFileTime,
    ) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_size_change_by_path_compares_the_file_it_opened() {
    let mut t = looked_up("setattr-size-race", HostChange::Replaced);
    t.proc.metadata_authority = Some(Arc::new(ReplacingAuthority(t.dir.clone())));

    let error = setattr(&mut t.proc, t.node, FATTR_MODE | FATTR_SIZE, 0).unwrap_err();
    assert_eq!(error, -libc::ESTALE);
    assert_host_file_untouched(&t.dir, HostChange::Replaced);
}

fn names(names: &[&str]) -> Vec<u8> {
    names.iter().flat_map(|name| name.bytes().chain([0])).collect()
}

fn body<T>(input: &T, rest: &[&str]) -> Vec<u8> {
    let mut body = fuse::as_bytes(input).to_vec();
    body.extend(names(rest));
    body
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Every request that reaches the host through the folder `d`, sent after the
/// host replaced or deleted it.
#[test]
fn requests_under_a_replaced_or_deleted_folder_are_stale_and_change_nothing() {
    let create = FuseCreateIn {
        flags: libc::O_RDWR as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };
    let mkdir = FuseMkdirIn { mode: 0o755, umask: 0 };
    let mknod = FuseMknodIn {
        mode: libc::S_IFIFO | 0o644,
        rdev: 0,
        umask: 0,
        padding: 0,
    };
    for change in CHANGES {
        for case in 0..12 {
            let dir = temp_share(&format!("folder-stale-{case}-{change:?}"));
            std::fs::create_dir_all(dir.join("d/sub")).unwrap();
            std::fs::write(dir.join("d/inner"), OLD).unwrap();
            std::fs::write(dir.join("keep"), OLD).unwrap();
            let mut proc = mount_processor(&dir);
            let d = lookup(&mut proc, 1, "d").unwrap();
            let keep = lookup(&mut proc, 1, "keep").unwrap();
            std::fs::rename(dir.join("d"), dir.join("d.old")).unwrap();
            if change == HostChange::Replaced {
                std::fs::create_dir_all(dir.join("d/sub")).unwrap();
                std::fs::write(dir.join("d/inner"), NEW).unwrap();
            }

            let (opcode, node, input) = match case {
                0 => (FUSE_OPENDIR, d, Vec::new()),
                1 => (FUSE_LOOKUP, d, names(&["inner"])),
                2 => (FUSE_CREATE, d, body(&create, &["made"])),
                3 => (FUSE_MKDIR, d, body(&mkdir, &["made"])),
                4 => (FUSE_UNLINK, d, names(&["inner"])),
                5 => (FUSE_RMDIR, d, names(&["sub"])),
                6 => (FUSE_RENAME, d, body(&FuseRenameIn { newdir: 1 }, &["inner", "moved"])),
                7 => (FUSE_RENAME, 1, body(&FuseRenameIn { newdir: d }, &["keep", "moved"])),
                8 => (FUSE_MKNOD, d, body(&mknod, &["made"])),
                9 => (FUSE_SYMLINK, d, names(&["made", "keep"])),
                10 => (FUSE_LINK, d, body(&FuseLinkIn { oldnodeid: keep }, &["made"])),
                _ => (FUSE_GETATTR, d, Vec::new()),
            };
            let response = request(&mut proc, opcode, node, &input);

            assert_eq!(response_error(&response), -libc::ESTALE, "{change:?} request {case}");
            assert_eq!(std::fs::read(dir.join("keep")).unwrap(), OLD, "request {case}");
            if change == HostChange::Replaced {
                assert_eq!(listing(&dir.join("d")), ["inner", "sub"], "request {case}");
                assert_eq!(std::fs::read(dir.join("d/inner")).unwrap(), NEW);
            } else {
                assert!(!dir.join("d").exists(), "request {case}");
            }
        }
    }
}

#[test]
fn a_replaced_folder_takes_its_files_with_it() {
    let dir = temp_share("folder-children");
    std::fs::create_dir(dir.join("d")).unwrap();
    std::fs::write(dir.join("d/f"), OLD).unwrap();
    let mut proc = mount_processor(&dir);
    let d = lookup(&mut proc, 1, "d").unwrap();
    let f = lookup(&mut proc, d, "f").unwrap();
    let fh = open_file(&mut proc, f, libc::O_RDWR as u32).unwrap();
    std::fs::rename(dir.join("d"), dir.join("d.old")).unwrap();
    std::fs::create_dir(dir.join("d")).unwrap();
    std::fs::write(dir.join("d/f"), NEW).unwrap();

    let new_d = lookup(&mut proc, 1, "d").unwrap();
    assert_ne!(new_d, d);
    assert_eq!(
        open_file(&mut proc, f, libc::O_RDONLY as u32).unwrap_err(),
        -libc::ESTALE
    );
    assert_ne!(lookup(&mut proc, new_d, "f").unwrap(), f);
    // The held file is still the old one.
    assert_eq!(getattr(&mut proc, f, Some(fh)).unwrap().size, OLD.len() as u64);
}

#[test]
fn readlink_and_link_from_a_replaced_or_deleted_node_are_stale() {
    for change in CHANGES {
        let mut t = looked_up("link-source", change);
        host_change(&t.dir, "f", change);
        let input = body(&FuseLinkIn { oldnodeid: t.node }, &["hard"]);
        let response = request(&mut t.proc, FUSE_LINK, 1, &input);
        assert_eq!(response_error(&response), -libc::ESTALE, "{change:?}");
        assert!(!t.dir.join("hard").exists());

        let dir = temp_share(&format!("readlink-stale-{change:?}"));
        std::os::unix::fs::symlink("old", dir.join("f")).unwrap();
        let mut proc = mount_processor(&dir);
        let node = lookup(&mut proc, 1, "f").unwrap();
        std::fs::rename(dir.join("f"), dir.join("f.old")).unwrap();
        if change == HostChange::Replaced {
            std::os::unix::fs::symlink("new", dir.join("f")).unwrap();
        }
        let response = request(&mut proc, FUSE_READLINK, node, &[]);
        assert_eq!(response_error(&response), -libc::ESTALE, "{change:?}");
    }
}

#[test]
fn a_created_file_replaced_before_the_reply_is_stale() {
    let dir = temp_share("create-race");
    let mut proc = mount_processor(&dir);
    proc.metadata_authority = Some(Arc::new(ReplacingAuthority(dir.clone())));
    let create = FuseCreateIn {
        flags: libc::O_RDWR as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };

    let response = request(&mut proc, FUSE_CREATE, 1, &body(&create, &["f"]));
    assert_eq!(response_error(&response), -libc::ESTALE);
    assert_eq!(std::fs::read(dir.join("f")).unwrap(), NEW);
    assert!(proc.file_handles.file_for_inode(2).is_none(), "a handle was kept");
    assert!(proc.inodes.get(2).is_none(), "the refused create kept a reference");
}

/// A refused CREATE gives the guest no entry, so it will never send the FORGET
/// for a reference the server kept.
#[test]
fn a_refused_create_keeps_no_inode_reference() {
    let create = FuseCreateIn {
        flags: libc::O_RDWR as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };
    for (kind, processor) in [
        ("mount", mount_processor as fn(&Path) -> FuseProcessor),
        ("session", test_processor),
    ] {
        // An existing folder; an existing and a new file with no free handle.
        for (name, errno) in [("folder", libc::EACCES), ("old", libc::EMFILE), ("new", libc::EMFILE)] {
            let dir = temp_share(&format!("create-reference-{kind}-{name}"));
            std::fs::create_dir(dir.join("folder")).unwrap();
            std::fs::write(dir.join("old"), OLD).unwrap();
            let mut proc = processor(&dir);
            proc.file_handles = FileHandleTable::with_limit(0);

            let response = request(&mut proc, FUSE_CREATE, 1, &body(&create, &[name]));
            assert_eq!(response_error(&response), -errno, "{kind} {name}");

            let node = lookup(&mut proc, 1, name).unwrap();
            proc.inodes.forget(node, 1);
            assert!(proc.inodes.get(node).is_none(), "{kind} {name}: a reference was kept");
        }
    }
}

#[test]
fn a_restored_server_still_treats_the_share_as_edited_by_the_host() {
    let dir = temp_share("cache-restore");
    std::fs::write(dir.join("f"), OLD).unwrap();
    let device = || {
        let share = VirtioFsShare {
            tag: "capsem-mount-0".into(),
            host_path: dir.clone(),
            read_only: false,
            metadata_authority: Some(super::metadata_tests::metadata_authority(&dir)),
            disk_reserve: None,
            host_edits: true,
        };
        VirtioFsDevice::for_share(&share, -1, Arc::new(AtomicU32::new(0))).unwrap()
    };
    let mut before = device();
    let node = lookup(before.processor.as_mut().unwrap(), 1, "f").unwrap();
    before.quiesce().unwrap();
    let state = before.checkpoint_state().unwrap();

    let mut after = device();
    after.restore_checkpoint_state(&state).unwrap();
    let mut proc = after.processor.take().unwrap();
    assert_eq!(negotiate(&mut proc, FUSE_AUTO_INVAL_DATA), FUSE_AUTO_INVAL_DATA);
    host_change(&dir, "f", HostChange::Replaced);
    assert_eq!(getattr(&mut proc, node, None).unwrap_err(), -libc::ESTALE);
}
