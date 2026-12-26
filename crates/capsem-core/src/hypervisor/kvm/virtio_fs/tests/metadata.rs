use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use capsem_foundation::unix::contained::{ContainedDir, FileTimeSpec};
use capsem_proto::upstream_grant::GuestFileTime;

use super::tests::{build_request, lookup, make_header, response_error, temp_share, test_processor};
use super::*;

struct LocalMetadataAuthority(PathBuf);

impl crate::GuestMetadataAuthority for LocalMetadataAuthority {
    fn set_mode(&self, relative_path: &[u8], mode: u16) -> std::io::Result<()> {
        let root = ContainedDir::open_root(&self.0)?;
        root.set_relative_mode(Path::new(std::ffi::OsStr::from_bytes(relative_path)), u32::from(mode))
    }

    fn set_times(&self, relative_path: &[u8], atime: GuestFileTime, mtime: GuestFileTime) -> std::io::Result<()> {
        let convert = |value| match value {
            GuestFileTime::Omit => FileTimeSpec::Omit,
            GuestFileTime::Now => FileTimeSpec::Now,
            GuestFileTime::Exact { seconds, nanoseconds } => FileTimeSpec::Exact { seconds, nanoseconds },
        };
        let root = ContainedDir::open_root(&self.0)?;
        root.set_relative_times(
            Path::new(std::ffi::OsStr::from_bytes(relative_path)),
            convert(atime),
            convert(mtime),
        )
    }
}

pub(super) fn metadata_authority(dir: &Path) -> Arc<dyn crate::GuestMetadataAuthority> {
    Arc::new(LocalMetadataAuthority(dir.to_path_buf()))
}

#[test]
fn setattr_timestamps_use_the_metadata_authority() {
    let dir = temp_share("setattr-times");
    let path = dir.join("f.txt");
    std::fs::write(&path, b"x").unwrap();
    let mut proc = test_processor(&dir);
    let ino = lookup(&mut proc, 1, "f.txt").unwrap();
    let attr_in = FuseSetAttrIn {
        valid: FATTR_ATIME | FATTR_MTIME,
        padding: 0,
        fh: 0,
        size: 0,
        lock_owner: 0,
        atime: 1_234_567,
        mtime: 2_345_678,
        ctime: 0,
        atimensec: 123_456_789,
        mtimensec: 987_654_321,
        ctimensec: 0,
        mode: 0,
        unused4: 0,
        uid: 0,
        gid: 0,
        unused5: 0,
    };

    let h = make_header(FUSE_SETATTR, ino, 4);
    let resp = proc.handle_request(&build_request(&h, fuse::as_bytes(&attr_in)));

    assert_eq!(response_error(&resp), 0);
    let metadata = std::fs::metadata(path).unwrap();
    assert_eq!((metadata.atime(), metadata.atime_nsec()), (1_234_567, 123_456_789));
    assert_eq!((metadata.mtime(), metadata.mtime_nsec()), (2_345_678, 987_654_321));
}

#[test]
fn setattr_timestamps_never_fall_back_to_owner_authority() {
    let dir = temp_share("setattr-times-no-broker");
    let path = dir.join("f.txt");
    std::fs::write(&path, b"x").unwrap();
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut proc = test_processor(&dir);
    proc.metadata_authority = None;
    let ino = lookup(&mut proc, 1, "f.txt").unwrap();
    let attr_in = FuseSetAttrIn {
        valid: FATTR_MTIME_NOW,
        padding: 0,
        fh: 0,
        size: 0,
        lock_owner: 0,
        atime: 0,
        mtime: 0,
        ctime: 0,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: 0,
        unused4: 0,
        uid: 0,
        gid: 0,
        unused5: 0,
    };

    let h = make_header(FUSE_SETATTR, ino, 5);
    let resp = proc.handle_request(&build_request(&h, fuse::as_bytes(&attr_in)));

    assert_eq!(response_error(&resp), -libc::EPERM);
    assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), before);
}

/// A mounted folder's authority: a mount never gets a set-user-ID bit, and the
/// set-group-ID bit only on folders. It records the modes it was asked for.
struct MountAuthority {
    local: LocalMetadataAuthority,
    modes: Mutex<Vec<(String, u16)>>,
}

impl crate::GuestMetadataAuthority for MountAuthority {
    fn set_mode(&self, relative_path: &[u8], mode: u16) -> std::io::Result<()> {
        let path = String::from_utf8_lossy(relative_path).into_owned();
        self.modes.lock().unwrap().push((path, mode));
        self.local.set_mode(relative_path, mode)
    }

    fn set_times(&self, relative_path: &[u8], atime: GuestFileTime, mtime: GuestFileTime) -> std::io::Result<()> {
        self.local.set_times(relative_path, atime, mtime)
    }

    fn mode_mask(&self, is_folder: bool) -> u32 {
        if is_folder {
            0o3777
        } else {
            0o1777
        }
    }
}

fn mount_authority(dir: &Path) -> Arc<MountAuthority> {
    Arc::new(MountAuthority {
        local: LocalMetadataAuthority(dir.to_path_buf()),
        modes: Mutex::default(),
    })
}

/// The server of a mounted folder, built as `KvmHypervisor::boot` does.
pub(super) fn mount_processor(dir: &Path, read_only: bool) -> FuseProcessor {
    share_processor(dir, read_only, mount_authority(dir))
}

fn share_processor(dir: &Path, read_only: bool, authority: Arc<MountAuthority>) -> FuseProcessor {
    let share = VirtioFsShare {
        tag: "capsem-mount-0".into(),
        host_path: dir.into(),
        read_only,
        metadata_authority: Some(authority),
        disk_reserve: None,
        host_edits: true,
    };
    let mut device = VirtioFsDevice::for_share(&share, -1, Arc::new(AtomicU32::new(0))).unwrap();
    device.processor.take().unwrap()
}

/// CREATE, MKDIR or MKNOD of `name` in the share root, asking for `mode`.
fn make(proc: &mut FuseProcessor, opcode: u32, name: &str, mode: u32) {
    let mut body = match opcode {
        FUSE_CREATE => fuse::as_bytes(&FuseCreateIn {
            flags: libc::O_RDWR as u32,
            mode,
            umask: 0,
            open_flags: 0,
        })
        .to_vec(),
        FUSE_MKDIR => fuse::as_bytes(&FuseMkdirIn { mode, umask: 0 }).to_vec(),
        _ => fuse::as_bytes(&FuseMknodIn {
            mode,
            rdev: 0,
            umask: 0,
            padding: 0,
        })
        .to_vec(),
    };
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    let response = proc.handle_request(&build_request(&make_header(opcode, 1, 3), &body));
    assert_eq!(response_error(&response), 0, "{name}");
}

fn host_mode(path: PathBuf) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode()
}

#[test]
fn a_mount_masks_the_mode_of_new_files_folders_and_nodes() {
    let dir = temp_share("mode-mask");
    let authority = mount_authority(&dir);
    let mut proc = share_processor(&dir, false, Arc::clone(&authority));

    make(&mut proc, FUSE_CREATE, "file", libc::S_IFREG | 0o7755);
    make(&mut proc, FUSE_MKDIR, "folder", 0o7755);
    make(&mut proc, FUSE_MKNOD, "fifo", libc::S_IFIFO | 0o7600);
    make(&mut proc, FUSE_MKNOD, "node", libc::S_IFREG | 0o7600);

    assert_eq!(host_mode(dir.join("file")), libc::S_IFREG | 0o1755);
    assert_eq!(host_mode(dir.join("folder")), libc::S_IFDIR | 0o3755);
    // The type bits of a device node stay; MKNOD asks no authority.
    assert_eq!(host_mode(dir.join("fifo")), libc::S_IFIFO | 0o1600);
    assert_eq!(host_mode(dir.join("node")), libc::S_IFREG | 0o1600);
    assert_eq!(
        *authority.modes.lock().unwrap(),
        [("file".to_string(), 0o1755), ("folder".to_string(), 0o3755)]
    );
}

#[test]
fn the_session_share_keeps_every_mode_bit_and_a_fifo_stays_a_fifo() {
    let dir = temp_share("mode-session");
    let mut proc = test_processor(&dir);

    make(&mut proc, FUSE_CREATE, "file", libc::S_IFREG | 0o4755);
    make(&mut proc, FUSE_MKNOD, "fifo", libc::S_IFIFO | 0o4600);

    assert_eq!(host_mode(dir.join("file")), libc::S_IFREG | 0o4755);
    assert_eq!(host_mode(dir.join("fifo")), libc::S_IFIFO | 0o4600);
}

/// The host gives a new folder its parent's set-group-ID bit, which the guest
/// does not send: setting the requested mode would clear it.
#[test]
fn a_new_folder_in_a_mount_keeps_the_inherited_set_group_id_bit() {
    for (kind, inherited) in [("mount", 0o2000), ("session", 0)] {
        let dir = temp_share(&format!("mode-setgid-{kind}"));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let mut proc = match kind {
            "mount" => mount_processor(&dir, false),
            _ => test_processor(&dir),
        };

        make(&mut proc, FUSE_MKDIR, "child", 0o755);

        assert_eq!(
            host_mode(dir.join("child")),
            libc::S_IFDIR | 0o755 | inherited,
            "{kind}"
        );
    }
}
