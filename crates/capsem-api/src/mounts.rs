//! Host folders shared with a new VM.
//!
//! The service checks a request's targets before any VM state exists and the
//! guest launcher repeats the checks, so both are held to the list in
//! `tests/fixtures/oci/mount_targets.json`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// One VM has this many mount shares at most.
pub const MAX_HOST_MOUNTS: usize = 4;
/// Longest accepted path in the workload, in characters.
const MAX_PATH_CHARS: usize = 4096;
/// The runtime's system folders; nothing may be mounted at or below them.
const SYSTEM_ROOTS: [&str; 10] = ["proc", "dev", "sys", "usr", "bin", "sbin", "lib", "lib64", "etc", "run"];
/// Folders a mount may be below, but must not replace.
const PARENT_ONLY_ROOTS: [&str; 4] = ["workspace", "home", "tmp", "scratch"];
/// The launcher shows one workspace tree at both of these.
const WORKSPACE_VIEWS: [&str; 2] = ["workspace", "home"];
/// The launcher keeps its run markers in this folder of the workspace.
const STAGE: &str = ".capsem-image";
/// The home of Capsem's own images, as a folder of the workspace.
const IMAGE_HOME: &str = "capsem";

/// One host folder shown inside the VM's workload.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HostMount {
    /// Absolute path of the folder on the host.
    pub source: String,
    /// Absolute path at which the workload sees it.
    pub target: String,
    /// The guest cannot write to the folder.
    #[serde(default)]
    pub read_only: bool,
}

/// The rules every mount of one request must pass before the host is touched.
pub fn validate_mounts(mounts: &[HostMount]) -> Result<(), String> {
    if mounts.len() > MAX_HOST_MOUNTS {
        return Err(format!("a VM can have at most {MAX_HOST_MOUNTS} mounts"));
    }
    let mut accepted: Vec<(&str, Vec<String>)> = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let source = mount.source.as_str();
        // Refused, never altered: an altered path could name another folder.
        if !source.starts_with('/') || source.chars().any(char::is_control) {
            return Err(format!(
                "mount source {source:?} is not an absolute path free of control characters"
            ));
        }
        let target = mount.target.as_str();
        let key = checked_target(target).map_err(|reason| format!("mount target {target:?} {reason}"))?;
        if let Some((other, _)) = accepted
            .iter()
            .find(|(_, other)| key.starts_with(other) || other.starts_with(&key))
        {
            return Err(format!("mount targets {other:?} and {target:?} overlap"));
        }
        accepted.push((target, key));
    }
    Ok(())
}

/// The start directory a VM keeps when mounts of its source are removed, and
/// possibly new ones added: none if it was in a folder that is no longer
/// mounted, because the agent would start in an empty folder.
pub fn carried_workdir(workdir: Option<&str>, removed: &[HostMount], added: &[HostMount]) -> Option<String> {
    let workdir = workdir?;
    let key = |path: &str| components(path).map(|parts| comparison_key(&parts));
    let start = key(workdir)?;
    let emptied = removed.iter().filter_map(|mount| key(&mount.target)).any(|target| {
        start.starts_with(&target) && !added.iter().any(|mount| key(&mount.target).as_ref() == Some(&target))
    });
    (!emptied).then(|| workdir.to_string())
}

/// Whether `path` names one place in the workload: absolute, normalized,
/// without `..` or control characters, and not too long.
pub(crate) fn is_normalized_path(path: &str) -> bool {
    path.chars().count() <= MAX_PATH_CHARS && !path.chars().any(char::is_control) && components(path).is_some()
}

/// The components of an absolute path that has no empty, `.` or `..` part.
fn components(path: &str) -> Option<Vec<&str>> {
    let relative = path.strip_prefix('/')?;
    if relative.is_empty() {
        return Some(Vec::new());
    }
    relative
        .split('/')
        .map(|part| (!matches!(part, "" | "." | "..")).then_some(part))
        .collect()
}

/// The form in which two targets are compared: both views of the workspace are
/// one tree, and ASCII case is ignored there because most macOS volumes ignore
/// it.
fn comparison_key(parts: &[&str]) -> Vec<String> {
    match parts.split_first() {
        Some((root, rest)) if WORKSPACE_VIEWS.contains(root) => std::iter::once(WORKSPACE_VIEWS[0].to_string())
            .chain(rest.iter().map(|part| part.to_ascii_lowercase()))
            .collect(),
        _ => parts.iter().map(ToString::to_string).collect(),
    }
}

fn checked_target(target: &str) -> Result<Vec<String>, &'static str> {
    if target.chars().count() > MAX_PATH_CHARS {
        return Err("is longer than 4096 characters");
    }
    if target.chars().any(|c| c.is_control() || c == ':') {
        return Err("contains a control character or a colon");
    }
    let parts = components(target).ok_or("is not an absolute normalized path without `..`")?;
    let Some((&root, rest)) = parts.split_first() else {
        return Err("cannot be the root folder");
    };
    if SYSTEM_ROOTS.contains(&root) {
        return Err("is in a system folder");
    }
    if rest.is_empty() && PARENT_ONLY_ROOTS.contains(&root) {
        return Err("must name a folder below it");
    }
    let key = comparison_key(&parts);
    if WORKSPACE_VIEWS.contains(&root) {
        // The files API removes every other character from a path, so it could
        // not recognize such a target and would write to another folder.
        let plain =
            |part: &&str| !part.contains("..") && part.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !rest.iter().all(plain) {
            return Err("may use only ASCII letters, digits, `.`, `_` and `-` below /workspace and /home");
        }
        if key[1] == STAGE {
            return Err("is used by the image launcher");
        }
        if key[1..] == [IMAGE_HOME] {
            return Err("would hide the user's home; use another folder name");
        }
    }
    Ok(key)
}

#[cfg(test)]
mod tests;
