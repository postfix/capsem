//! Metadata FUSE operations: INIT, LOOKUP, GETATTR, SETATTR, STATFS, FORGET.

use super::FuseProcessor;
use crate::hypervisor::fuse::{self, *};
use tracing::debug;

const MAX_FUSE_IO_SIZE: u32 = 1024 * 1024;
const MAX_FUSE_IO_PAGES: u16 = (MAX_FUSE_IO_SIZE / 4096) as u16;
const SUPPORTED_INIT_FLAGS: u32 = FUSE_ASYNC_READ | FUSE_BIG_WRITES | FUSE_MAX_PAGES;

/// The SETATTR changes that reach a file only by its path.
const PATH_ATTRIBUTES: u32 =
    FATTR_MODE | FATTR_UID | FATTR_GID | FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW;

fn attr_response(header: &FuseInHeader, meta: &std::fs::Metadata) -> Vec<u8> {
    let attr_out = FuseAttrOut {
        attr_valid: fuse::ATTR_CACHE_SECONDS,
        attr_valid_nsec: 0,
        dummy: 0,
        attr: fuse::metadata_to_fuse_attr(header.nodeid, meta, header),
    };
    fuse::success_response(header.unique, fuse::as_bytes(&attr_out))
}

fn attr_of_open(header: &FuseInHeader, file: &std::fs::File) -> Vec<u8> {
    match file.metadata() {
        Ok(meta) => attr_response(header, &meta),
        Err(e) => fuse::error_response(header.unique, -fuse::io_error_to_errno(&e)),
    }
}

impl FuseProcessor {
    pub(super) fn do_init(&self, header: &FuseInHeader, body: &[u8]) -> Vec<u8> {
        let Some(init_in) = fuse::read_struct::<FuseInitIn>(body) else {
            return fuse::error_response(header.unique, -libc::EIO);
        };
        // A guest drops its cached contents on a new time or size only if
        // asked to, which matters where someone else changes the files.
        let supported = if self.inodes.tracks_host_files() {
            SUPPORTED_INIT_FLAGS | FUSE_AUTO_INVAL_DATA
        } else {
            SUPPORTED_INIT_FLAGS
        };
        let flags = init_in.flags & supported;
        let max_readahead = init_in.max_readahead.min(MAX_FUSE_IO_SIZE);

        let init_out = FuseInitOut {
            major: FUSE_KERNEL_VERSION,
            minor: FUSE_KERNEL_MINOR_VERSION,
            max_readahead,
            flags,
            max_background: 16,
            congestion_threshold: 12,
            max_write: MAX_FUSE_IO_SIZE,
            time_gran: 1,
            max_pages: if flags & FUSE_MAX_PAGES != 0 {
                MAX_FUSE_IO_PAGES
            } else {
                0
            },
            map_alignment: 0,
            unused: [0; 8],
        };

        debug!(
            event_name = "virtio.fs.init",
            kernel_major = init_in.major,
            kernel_minor = init_in.minor,
            requested_flags = init_in.flags,
            negotiated_flags = init_out.flags,
            requested_max_readahead = init_in.max_readahead,
            negotiated_max_readahead = init_out.max_readahead,
            max_write = init_out.max_write,
            max_pages = init_out.max_pages,
            max_background = init_out.max_background,
            "virtio-fs FUSE init negotiated"
        );

        fuse::success_response(header.unique, fuse::as_bytes(&init_out))
    }

    pub(super) fn do_lookup(&mut self, header: &FuseInHeader, body: &[u8]) -> Vec<u8> {
        if let Some(refusal) = self.refuse_stale(header, &[header.nodeid]) {
            return refusal;
        }
        let name = match fuse::extract_name(body) {
            Some(n) => n,
            None => return fuse::error_response(header.unique, -libc::ENOENT),
        };
        let ino = match self.inodes.lookup(header.nodeid, name) {
            Ok(i) => i,
            Err(errno) => return fuse::error_response(header.unique, -errno),
        };
        let path = match self.inodes.get(ino) {
            Some(p) => p.clone(),
            None => return fuse::error_response(header.unique, -libc::ENOENT),
        };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => return fuse::error_response(header.unique, -libc::ENOENT),
        };

        let entry = FuseEntryOut {
            nodeid: ino,
            generation: 0,
            entry_valid: 1,
            attr_valid: fuse::ATTR_CACHE_SECONDS,
            entry_valid_nsec: 0,
            attr_valid_nsec: 0,
            attr: fuse::metadata_to_fuse_attr(ino, &meta, header),
        };
        fuse::success_response(header.unique, fuse::as_bytes(&entry))
    }

    pub(super) fn do_getattr(&mut self, header: &FuseInHeader, body: &[u8]) -> Vec<u8> {
        // A missing or short body names no handle.
        let handle = fuse::read_struct::<FuseGetattrIn>(body)
            .filter(|getattr| getattr.getattr_flags & FUSE_GETATTR_FH != 0)
            .map(|getattr| getattr.fh);
        self.getattr_reply(header, handle)
    }

    /// The node's attributes. In a share the host edits, a handle answers from
    /// its open file, and so does the node alone once the host has replaced or
    /// deleted the file at its path.
    fn getattr_reply(&mut self, header: &FuseInHeader, handle: Option<u64>) -> Vec<u8> {
        if !self.inodes.tracks_host_files() {
            return self.getattr_path(header);
        }
        if let Some(fh) = handle {
            return match self.file_handles.file_of(fh, header.nodeid) {
                Some(file) => attr_of_open(header, file),
                None => fuse::error_response(header.unique, -libc::EBADF),
            };
        }
        match self.inodes.check_current(header.nodeid) {
            Ok(()) => self.getattr_path(header),
            Err(errno) => match self.file_handles.file_for_inode(header.nodeid) {
                Some(file) => attr_of_open(header, file),
                None => fuse::error_response(header.unique, -errno),
            },
        }
    }

    fn getattr_path(&self, header: &FuseInHeader) -> Vec<u8> {
        let path = match self.inodes.get(header.nodeid) {
            Some(p) => p.clone(),
            None => return fuse::error_response(header.unique, -libc::ENOENT),
        };
        if !self.inodes.is_contained_entry(&path) {
            return fuse::error_response(header.unique, -libc::EACCES);
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => return fuse::error_response(header.unique, -fuse::io_error_to_errno(&e)),
        };
        attr_response(header, &meta)
    }

    pub(super) fn do_setattr(&mut self, header: &FuseInHeader, body: &[u8]) -> Vec<u8> {
        if self.read_only {
            return fuse::error_response(header.unique, -libc::EROFS);
        }
        let attr_in: FuseSetAttrIn = match fuse::read_struct(body) {
            Some(s) => s,
            None => return fuse::error_response(header.unique, -libc::EIO),
        };
        // In a share the host edits, a size change through a handle reaches
        // the open file, never whatever is now at the node's path.
        let handle = (self.inodes.tracks_host_files() && attr_in.valid & FATTR_FH != 0).then_some(attr_in.fh);
        if let Some(fh) = handle {
            if attr_in.valid & FATTR_SIZE != 0 && attr_in.valid & PATH_ATTRIBUTES == 0 {
                return match self.set_open_size(header.nodeid, fh, attr_in.size) {
                    Ok(()) => self.getattr_reply(header, handle),
                    Err(errno) => fuse::error_response(header.unique, -errno),
                };
            }
        }
        // Everything else is by path: a stale node changes nothing at all.
        if let Some(refusal) = self.refuse_stale(header, &[header.nodeid]) {
            return refusal;
        }
        let path = match self.inodes.get(header.nodeid) {
            Some(p) => p.clone(),
            None => return fuse::error_response(header.unique, -libc::ENOENT),
        };
        // Attributes are set on the inode itself, never on what a guest
        // symlink points at: the parent path must be contained and every
        // syscall below is the no-follow variant. chmod has none on Linux, so
        // a mode change on a symlink is refused rather than applied elsewhere.
        if !self.inodes.is_contained_entry(&path) {
            return fuse::error_response(header.unique, -libc::EACCES);
        }
        let is_symlink = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink());

        if attr_in.valid & FATTR_MODE != 0 {
            if is_symlink {
                return fuse::error_response(header.unique, -libc::EPERM);
            }
            if let Err(e) = self.set_guest_mode(&path, attr_in.mode) {
                return fuse::error_response(header.unique, -fuse::io_error_to_errno(&e));
            }
        }
        if attr_in.valid & FATTR_SIZE != 0 {
            let resized = match handle {
                Some(fh) => self.set_open_size(header.nodeid, fh, attr_in.size),
                None => self.set_path_size(header.nodeid, &path, attr_in.size),
            };
            if let Err(errno) = resized {
                return fuse::error_response(header.unique, -errno);
            }
        }
        // Ownership is not part of the share: every entry reads back as 0:0,
        // and the guest never changes host ownership. A chown is accepted
        // without effect, as tools running as guest root (cp -a, tar -x)
        // require; it used to reach an unprivileged host
        // lchown and fail with EPERM.
        if attr_in.valid & (FATTR_ATIME | FATTR_MTIME | FATTR_ATIME_NOW | FATTR_MTIME_NOW) != 0 {
            use capsem_proto::upstream_grant::GuestFileTime;
            let atime = if attr_in.valid & FATTR_ATIME_NOW != 0 {
                GuestFileTime::Now
            } else if attr_in.valid & FATTR_ATIME != 0 {
                GuestFileTime::Exact {
                    seconds: attr_in.atime as i64,
                    nanoseconds: attr_in.atimensec,
                }
            } else {
                GuestFileTime::Omit
            };
            let mtime = if attr_in.valid & FATTR_MTIME_NOW != 0 {
                GuestFileTime::Now
            } else if attr_in.valid & FATTR_MTIME != 0 {
                GuestFileTime::Exact {
                    seconds: attr_in.mtime as i64,
                    nanoseconds: attr_in.mtimensec,
                }
            } else {
                GuestFileTime::Omit
            };
            if let Err(error) = self.set_guest_times(&path, atime, mtime) {
                return fuse::error_response(header.unique, -fuse::io_error_to_errno(&error));
            }
        }

        self.getattr_reply(header, handle)
    }

    fn set_open_size(&self, ino: u64, fh: u64, size: u64) -> Result<(), i32> {
        let file = self.file_handles.file_of(fh, ino).ok_or(libc::EBADF)?;
        file.set_len(size).map_err(|e| fuse::io_error_to_errno(&e))
    }

    fn set_path_size(&mut self, ino: u64, path: &std::path::Path, size: u64) -> Result<(), i32> {
        super::ops_file::require_regular_file(path)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        let file = self.open_checked(ino, path, &mut options, libc::O_WRONLY)?;
        file.set_len(size).map_err(|e| fuse::io_error_to_errno(&e))
    }

    pub(super) fn do_statfs(&self, header: &FuseInHeader) -> Vec<u8> {
        let c_path = match std::ffi::CString::new(self.root_path.as_os_str().as_encoded_bytes()) {
            Ok(c) => c,
            Err(_) => return fuse::error_response(header.unique, -libc::EINVAL),
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return fuse::error_response(header.unique, -fuse::errno());
        }
        // The guest sees zero space left exactly where its writes start to
        // fail, not the host's last free gigabytes.
        let fragment = (stat.f_frsize as u64).max(1);
        let withheld = self.space.withheld((stat.f_blocks as u64).saturating_mul(fragment)) / fragment;
        let kstatfs = FuseKStatfs {
            blocks: stat.f_blocks as u64,
            bfree: (stat.f_bfree as u64).saturating_sub(withheld),
            bavail: (stat.f_bavail as u64).saturating_sub(withheld),
            files: stat.f_files as u64,
            ffree: stat.f_ffree as u64,
            bsize: stat.f_bsize as u32,
            namelen: stat.f_namemax as u32,
            frsize: stat.f_frsize as u32,
            padding: 0,
            spare: [0; 6],
        };
        fuse::success_response(header.unique, fuse::as_bytes(&kstatfs))
    }

    pub(super) fn do_forget(&mut self, header: &FuseInHeader, body: &[u8]) {
        if let Some(f) = fuse::read_struct::<FuseForgetIn>(body) {
            self.inodes.forget(header.nodeid, f.nlookup);
        }
    }

    pub(super) fn do_batch_forget(&mut self, body: &[u8]) {
        let batch: FuseBatchForgetIn = match fuse::read_struct(body) {
            Some(b) => b,
            None => return,
        };
        let entries_buf = &body[std::mem::size_of::<FuseBatchForgetIn>()..];
        let esz = std::mem::size_of::<FuseForgetOne>();
        for i in 0..batch.count as usize {
            let off = i * esz;
            let e: FuseForgetOne = match fuse::read_struct(&entries_buf[off..]) {
                Some(e) => e,
                None => break,
            };
            self.inodes.forget(e.nodeid, e.nlookup);
        }
    }
}
