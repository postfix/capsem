//! The host folders this VM shares with its guest.
//!
//! The service checked each folder and passes its device and inode numbers.
//! This process holds the folder it opened before confinement and compares it,
//! and the folder the same path leads to afterwards, with those numbers. The
//! guest can reach nothing through a mount that fails this comparison, because
//! the VM does not boot.

use anyhow::{Context, Result};
use capsem_core::fs_monitor::{MountedFolder, Mounts};
use capsem_core::host_disk::DiskReserve;
use capsem_core::net::upstream_grant::UpstreamGrantClient;
use capsem_core::VirtioFsShare;
use capsem_foundation::unix::contained::ContainedDir;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::SystemTime;

/// One `--mount INDEX:MODE:DEV:INO:PATH`. The path is last and may hold colons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountSpec {
    index: u8,
    read_only: bool,
    dev: u64,
    ino: u64,
    path: PathBuf,
}

impl MountSpec {
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub(crate) fn read_only(&self) -> bool {
        self.read_only
    }
}

impl FromStr for MountSpec {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let malformed = || format!("mount {value:?} is not INDEX:MODE:DEV:INO:PATH");
        let mut fields = value.splitn(5, ':');
        let mut field = || fields.next().ok_or_else(malformed);
        let index: u8 = field()?.parse().map_err(|_| malformed())?;
        let read_only = match field()? {
            "ro" => true,
            "rw" => false,
            _ => return Err(malformed()),
        };
        let dev = field()?.parse().map_err(|_| malformed())?;
        let ino = field()?.parse().map_err(|_| malformed())?;
        let path = PathBuf::from(field()?);
        if index >= capsem_proto::upstream_grant::MAX_GUEST_SHARE_NUMBER || !path.is_absolute() {
            return Err(malformed());
        }
        Ok(Self {
            index,
            read_only,
            dev,
            ino,
            path,
        })
    }
}

/// One `--mount-target INDEX:PATH`: where the workload sees that mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountTarget {
    index: u8,
    target: String,
}

impl FromStr for MountTarget {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let malformed = || format!("mount target {value:?} is not INDEX:PATH");
        let (index, target) = value.split_once(':').ok_or_else(malformed)?;
        let index: u8 = index.parse().map_err(|_| malformed())?;
        if index >= capsem_proto::upstream_grant::MAX_GUEST_SHARE_NUMBER || !target.starts_with('/') {
            return Err(malformed());
        }
        Ok(Self {
            index,
            target: target.to_owned(),
        })
    }
}

/// The mounts of one start, each with the folder opened before confinement.
pub(crate) struct HostFolders {
    generation: String,
    folders: Vec<(MountSpec, ContainedDir)>,
}

/// The error of every mount that cannot be shared as the folder that was
/// checked. The service recognizes its first line in the process log.
pub(crate) fn refused(generation: &str, index: u8, cause: anyhow::Error) -> anyhow::Error {
    cause.context(capsem_proto::host_mounts::identity_error(generation, index))
}

/// Open the folder at `spec`'s path and require it to be the checked one.
fn open_checked(spec: &MountSpec) -> Result<ContainedDir> {
    let folder = ContainedDir::open_root_no_follow(&spec.path)
        .with_context(|| format!("open mounted folder {:?}", spec.path))?;
    require_checked(&folder, spec)?;
    Ok(folder)
}

fn require_checked(folder: &ContainedDir, spec: &MountSpec) -> Result<()> {
    let metadata = folder.metadata()?;
    anyhow::ensure!(
        (metadata.dev(), metadata.ino()) == (spec.dev, spec.ino),
        "{:?} is not the folder that was checked",
        spec.path
    );
    Ok(())
}

/// Open each folder. `generation` is the start the service named.
pub(crate) fn open(specs: &[MountSpec], generation: Option<&str>) -> Result<HostFolders> {
    if specs.is_empty() {
        return Ok(HostFolders {
            generation: String::new(),
            folders: Vec::new(),
        });
    }
    let generation = generation.context("mounts need --spawn-generation")?.to_owned();
    let mut folders = Vec::with_capacity(specs.len());
    for (position, spec) in specs.iter().enumerate() {
        anyhow::ensure!(
            usize::from(spec.index) == position,
            "mounts must be numbered in order from 0"
        );
        let folder = open_checked(spec).map_err(|cause| refused(&generation, spec.index, cause))?;
        folders.push((spec.clone(), folder));
    }
    Ok(HostFolders { generation, folders })
}

impl HostFolders {
    /// Compare the held folder, and the one its path leads to now, with the
    /// checked one. Run after confinement, before the VM boots.
    pub(crate) fn verify(&self) -> Result<()> {
        for (spec, held) in &self.folders {
            require_checked(held, spec)
                .and_then(|()| open_checked(spec).map(drop))
                .map_err(|cause| refused(&self.generation, spec.index, cause))?;
        }
        Ok(())
    }

    /// What the file monitor watches: each held folder with its target.
    pub(crate) fn monitored(
        &self,
        targets: &[MountTarget],
        workdir: Option<String>,
        started: SystemTime,
    ) -> Result<Mounts> {
        anyhow::ensure!(
            targets.len() == self.folders.len()
                && targets
                    .iter()
                    .zip(&self.folders)
                    .all(|(target, (spec, _))| target.index == spec.index),
            "each mount needs its --mount-target, in order"
        );
        let folders = targets
            .iter()
            .zip(&self.folders)
            .map(|(target, (_, folder))| {
                Ok(MountedFolder {
                    folder: folder.try_clone()?,
                    target: target.target.clone(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Mounts {
            folders,
            workdir,
            started,
        })
    }

    /// A startup step that failed because a folder changed reports the mount.
    pub(crate) fn explain<T>(&self, result: Result<T>) -> Result<T> {
        match result {
            Err(error) => Err(self.verify().err().unwrap_or(error)),
            ok => ok,
        }
    }

    /// One share for each mount, in order.
    pub(crate) fn shares(&self, reserve: DiskReserve, grants: &UpstreamGrantClient) -> Vec<VirtioFsShare> {
        self.folders
            .iter()
            .map(|(spec, _)| VirtioFsShare {
                tag: format!("capsem-mount-{}", spec.index),
                host_path: spec.path.clone(),
                read_only: spec.read_only,
                metadata_authority: Some(Arc::new(grants.mount_authority(spec.index))),
                disk_reserve: Some(reserve),
                host_edits: true,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
