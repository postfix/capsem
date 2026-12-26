//! Which host folders may be mounted at all. Folders are compared by device
//! and inode along the parent chain, never as text, so the rules also hold on
//! file systems that ignore case. Any error while looking refuses the folder.

use super::reservations::{Folder, Identity};
use axum::http::StatusCode;
use capsem_foundation::unix::contained::ContainedDir;
use capsem_service::errors::AppError;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Neither mounted, nor inside a mounted folder.
const SECRET: [&str; 16] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".config/gh",
    ".password-store",
    ".local/share/keyrings",
    "Library/Keychains",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
];
/// The host runs their contents without a further step.
const READ_ONLY: [&str; 6] = [
    ".config/autostart",
    ".config/systemd",
    "Library/LaunchAgents",
    ".config/git",
    ".config/fish",
    ".local/bin",
];
/// Agents' settings: writable with a warning.
const AGENT: [&str; 3] = [".claude", ".codex", ".gemini"];
const MAX_LINKS: usize = 40;

/// The host paths the rules are about.
pub(crate) struct Rules {
    /// The user's home folders; with none, every mount is refused.
    pub(crate) homes: Vec<PathBuf>,
    /// Capsem's own directories.
    pub(crate) capsem: Vec<PathBuf>,
    /// Files that define Capsem's rules.
    pub(crate) rule_files: Vec<PathBuf>,
    /// Programs that the service starts.
    pub(crate) programs: Vec<PathBuf>,
}

/// Open the folder a mount names. At create the path is resolved first. At a
/// later start the stored path must still be that folder, without any link.
pub(crate) fn open_source(
    source: &str,
    writable: bool,
    stored: bool,
) -> Result<(String, Folder, ContainedDir), AppError> {
    let missing = |error: io::Error| {
        if stored {
            AppError::new(
                StatusCode::CONFLICT,
                format!("mount source {source:?} is missing or now resolves elsewhere: {error}"),
            )
        } else {
            refused(format!("cannot open mount source {source:?}: {error}"))
        }
    };
    let canonical = if stored {
        PathBuf::from(source)
    } else {
        std::fs::canonicalize(source).map_err(missing)?
    };
    let text = canonical
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        // Refused, never altered: an altered path could name another folder.
        .ok_or_else(|| {
            refused(format!(
                "mount source {source:?} resolves to a path that is not UTF-8 or has a control character"
            ))
        })?
        .to_owned();
    let directory = ContainedDir::open_root_no_follow(&canonical).map_err(missing)?;
    let metadata = directory.metadata().map_err(missing)?;
    if metadata.uid() != capsem_foundation::unix::process::current_uid() {
        return Err(refused(format!("mount source {text:?} is not owned by you")));
    }
    let parents = match canonical.parent() {
        Some(parent) => chain(parent).map_err(missing)?,
        None => Vec::new(),
    };
    let folder = Folder {
        identity: identity(&metadata),
        parents,
        writable,
    };
    Ok((text, folder, directory))
}

impl Rules {
    /// Apply every source rule to an opened folder. The text is a warning the
    /// operator should see.
    pub(crate) fn check(&self, source: &str, folder: &Folder) -> Result<Option<String>, AppError> {
        if self.homes.is_empty() {
            return Err(refused(format!(
                "mount source {source:?} refused: the user's home folder cannot be found"
            )));
        }
        let held = |listed: &Path| Ok::<_, AppError>(resolve_listed(listed)?.held_by(folder));
        let overlapped = |listed: &Path| {
            let listed = resolve_listed(listed)?;
            Ok::<_, AppError>(listed.held_by(folder) || listed.holds(folder))
        };
        let refuse = |why: String| Err(refused(format!("mount source {source:?} {why}")));

        if source == "/" {
            return refuse("is the root folder".into());
        }
        for home in &self.homes {
            if held(home)? {
                return refuse(format!("is or contains the home folder {}", home.display()));
            }
        }
        for directory in &self.capsem {
            if overlapped(directory)? {
                return refuse(format!("overlaps Capsem's own folder {}", directory.display()));
            }
        }
        for home in &self.homes {
            for name in SECRET {
                let secret = home.join(name);
                if overlapped(&secret)? {
                    return refuse(format!("overlaps the secret folder {}", secret.display()));
                }
            }
        }
        if !folder.writable {
            return Ok(None);
        }
        for file in &self.rule_files {
            if held(file)? {
                return refuse(format!(
                    "contains {}, which defines Capsem's rules; use :ro",
                    file.display()
                ));
            }
        }
        for program in &self.programs {
            if held(program)? {
                return refuse(format!(
                    "contains the program {} that Capsem runs; use :ro or an installed Capsem",
                    program.display()
                ));
            }
        }
        for home in &self.homes {
            for name in READ_ONLY {
                let listed = home.join(name);
                if overlapped(&listed)? {
                    return refuse(format!(
                        "overlaps {}, whose contents this computer runs; use :ro",
                        listed.display()
                    ));
                }
            }
        }
        for home in &self.homes {
            for name in AGENT {
                if resolve_listed(&home.join(name))?.holds(folder) {
                    return Ok(Some(format!(
                        "{source} is mounted writable. Programs in the VM can add code there that runs on this \
                         computer without a further step. Use :ro unless you need to write to it."
                    )));
                }
            }
        }
        Ok(None)
    }
}

/// Where a listed path really is.
struct Listed {
    /// The path itself, or its nearest existing parent, then every parent.
    chain: Vec<Identity>,
    exists: bool,
    /// The folders, and their parents, that hold a link on the way there.
    link_folders: Vec<Identity>,
}

impl Listed {
    /// `folder` is the listed path or contains it, its link or, when it does
    /// not exist yet, the place where it would be created.
    fn held_by(&self, folder: &Folder) -> bool {
        self.chain.contains(&folder.identity) || self.link_folders.contains(&folder.identity)
    }

    /// `folder` is the listed path or is inside it.
    fn holds(&self, folder: &Folder) -> bool {
        self.exists
            && self
                .chain
                .first()
                .is_some_and(|listed| *listed == folder.identity || folder.parents.contains(listed))
    }
}

/// Resolve `path` one component at a time, keeping every link's place: a
/// folder that holds a link can redirect what the link names.
fn resolve_listed(path: &Path) -> Result<Listed, AppError> {
    let failed = |error: io::Error| refused(format!("cannot check the protected path {}: {error}", path.display()));
    let absolute = std::path::absolute(path).map_err(failed)?;
    let mut pending: VecDeque<OsString> = names(&absolute);
    let mut current = PathBuf::from("/");
    let mut link_folders = Vec::new();
    let mut links = 0;
    let mut exists = true;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            current.pop();
            continue;
        }
        let next = current.join(&name);
        match std::fs::symlink_metadata(&next) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(failed(io::Error::other("too many links")));
                }
                link_folders.extend(chain(&current).map_err(failed)?);
                let target = std::fs::read_link(&next).map_err(failed)?;
                if target.is_absolute() {
                    current = PathBuf::from("/");
                }
                for name in names(&target).into_iter().rev() {
                    pending.push_front(name);
                }
            }
            Ok(_) => current = next,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                exists = false;
                break;
            }
            Err(error) => return Err(failed(error)),
        }
    }
    Ok(Listed {
        chain: chain(&current).map_err(failed)?,
        exists,
        link_folders,
    })
}

fn names(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

/// The identity of `path`, which holds no links, and of every parent.
fn chain(path: &Path) -> io::Result<Vec<Identity>> {
    path.ancestors()
        .map(|ancestor| std::fs::symlink_metadata(ancestor).map(|metadata| identity(&metadata)))
        .collect()
}

fn identity(metadata: &std::fs::Metadata) -> Identity {
    Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

fn refused(message: String) -> AppError {
    AppError::new(StatusCode::BAD_REQUEST, message)
}
