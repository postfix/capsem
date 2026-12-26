//! `O_EXCL` creation: lock files rely on the create failing when the name
//! exists, even when the guest's own lookup ran before the file appeared.

use std::os::unix::fs::symlink;
use std::path::Path;

use super::tests::{build_request, lookup, make_header, response_error, temp_share, test_processor};
use super::FuseProcessor;
use crate::hypervisor::fuse::{self, *};

fn create(proc: &mut FuseProcessor, name: &str, flags: i32) -> i32 {
    let create_in = FuseCreateIn {
        flags: flags as u32,
        mode: 0o644,
        umask: 0,
        open_flags: 0,
    };
    let mut body = fuse::as_bytes(&create_in).to_vec();
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    response_error(&proc.handle_request(&build_request(&make_header(FUSE_CREATE, 1, 1), &body)))
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

const EXCLUSIVE: i32 = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;

#[test]
fn an_exclusive_create_of_an_existing_file_fails_and_leaves_it_unchanged() {
    let dir = temp_share("excl-file");
    std::fs::write(dir.join("index.lock"), b"held").unwrap();
    let mut proc = test_processor(&dir);

    for flags in [EXCLUSIVE, EXCLUSIVE | libc::O_TRUNC] {
        assert_eq!(create(&mut proc, "index.lock", flags), -libc::EEXIST);
        assert_eq!(read(&dir.join("index.lock")), b"held");
    }

    // A refused create hands the guest no reference, so one FORGET after one
    // LOOKUP must drop the inode.
    let ino = lookup(&mut proc, 1, "index.lock").unwrap();
    proc.inodes.forget(ino, 1);
    assert!(proc.inodes.get(ino).is_none(), "the refused create kept a reference");
}

#[test]
fn an_exclusive_create_treats_a_link_or_folder_as_existing() {
    let dir = temp_share("excl-other");
    std::fs::write(dir.join("target"), b"kept").unwrap();
    symlink("target", dir.join("link")).unwrap();
    symlink("absent", dir.join("dangling")).unwrap();
    std::fs::create_dir(dir.join("folder")).unwrap();
    let mut proc = test_processor(&dir);

    for name in ["link", "dangling", "folder"] {
        assert_eq!(
            create(&mut proc, name, EXCLUSIVE | libc::O_TRUNC),
            -libc::EEXIST,
            "{name}"
        );
    }
    assert_eq!(read(&dir.join("target")), b"kept");
    assert!(!dir.join("absent").exists(), "a dangling link was followed");
}

#[test]
fn an_exclusive_create_of_a_free_name_creates_it() {
    let dir = temp_share("excl-free");
    let mut proc = test_processor(&dir);

    assert_eq!(create(&mut proc, "index.lock", EXCLUSIVE), 0);
    assert!(dir.join("index.lock").is_file());
}
