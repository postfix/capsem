//! Host folders shared with a VM: which requests are accepted and which VM
//! holds which folder. Every check fails closed.

use crate::lifecycle_readiness::SelectionRefusal;
use crate::upstream_broker::MetadataShare;
use crate::ServiceState;
use axum::http::StatusCode;
use capsem_api::{HostMount, ProvisionRequest, VmLifecycleIntent};
use capsem_core::net::policy_config::{load_mount_access, policy_file_paths, MountAccess};
use capsem_foundation::unix::contained::ContainedDir;
use capsem_logger::events::EnvironmentRevisionParent;
use capsem_service::errors::AppError;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

mod detached;
mod reservations;
mod sources;

pub(crate) use detached::run_detached;
use reservations::{Folder, Held, Holding, Identity, Refusal, Reservations};

#[cfg(test)]
mod tests;

/// How long `check_request` waits for the source folders.
const CHECK_LIMIT: Duration = Duration::from_secs(10);
/// How long `prepare` waits on a create attempt and on a resume.
pub(crate) const CREATE_LIMIT: Duration = Duration::from_secs(10);
pub(crate) const RESUME_LIMIT: Duration = Duration::from_secs(25);
const RETRY: Duration = Duration::from_millis(100);

/// What the service knows about mounts for its whole life.
pub(crate) struct HostMounts {
    reservations: Arc<Reservations>,
    homes: Vec<PathBuf>,
    capsem_home: Option<PathBuf>,
    /// The programs the service starts that its state does not name itself.
    programs: Vec<PathBuf>,
}

impl HostMounts {
    pub(crate) fn new(homes: Vec<PathBuf>, capsem_home: Option<PathBuf>, programs: Vec<PathBuf>) -> Self {
        Self {
            reservations: Arc::default(),
            homes,
            capsem_home,
            programs,
        }
    }

    /// Read the service's own environment. Blocking, once at startup. Without
    /// a home folder, or if the password database cannot be read, every mount
    /// is refused.
    pub(crate) fn discover(programs: Vec<PathBuf>) -> Self {
        let uid = capsem_foundation::unix::process::current_uid();
        let homes = match capsem_foundation::unix::account::by_uid(uid) {
            Ok(account) => {
                let mut homes: Vec<PathBuf> = std::env::var_os("HOME")
                    .filter(|home| !home.is_empty())
                    .map(PathBuf::from)
                    .into_iter()
                    .chain(account.map(|account| account.home))
                    .collect();
                homes.dedup();
                homes
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read the password database; host folder mounts are refused");
                Vec::new()
            }
        };
        Self::new(homes, capsem_foundation::paths::capsem_home_opt(), programs)
    }

    /// The source rules as the settings are now. Blocking.
    fn rules(&self, state: &ServiceState) -> Result<sources::Rules, String> {
        let uid = capsem_foundation::unix::process::current_uid();
        let capsem = self
            .capsem_home
            .iter()
            .cloned()
            .chain([
                state.run_dir.clone(),
                state.assets_dir.clone(),
                // The short socket folder, composed so it is not created.
                PathBuf::from(format!("/tmp/capsem-{uid}")),
            ])
            .collect();
        let programs = self
            .programs
            .iter()
            .cloned()
            .chain([state.process_binary.clone(), state.proxy_binary.clone()])
            // The router and MCP programs are beside the VM process program.
            .chain(state.process_binary.parent().map(Path::to_path_buf))
            .collect();
        Ok(sources::Rules {
            homes: self.homes.clone(),
            capsem,
            rule_files: policy_file_paths()?,
            programs,
        })
    }
}

#[cfg(test)]
impl HostMounts {
    /// Reserve a made-up folder for `vm_id`, as a start with a mount does.
    pub(crate) fn reserve_for_test(&self, vm_id: &str) -> PreparedMounts {
        let folder = Folder {
            identity: Identity { dev: 0, ino: 0 },
            parents: Vec::new(),
            writable: true,
        };
        let held = self.reservations.reserve(vm_id, vec![folder]).unwrap();
        PreparedMounts {
            held,
            mounts: Vec::new(),
            folders: Vec::new(),
        }
    }

    /// `None` without a reservation; `Some(true)` once only the exit of the
    /// registered process is awaited.
    pub(crate) fn held_until_exit(&self, vm_id: &str) -> Option<bool> {
        match self.reservations.holding(vm_id) {
            Holding::Free => None,
            holding => Some(holding == Holding::Stopping),
        }
    }

    pub(crate) fn is_stuck(&self, vm_id: &str) -> bool {
        self.reservations.holding(vm_id) == Holding::Stuck
    }
}

/// The accepted mounts of a request, with canonical sources.
#[derive(Debug, Default)]
pub(crate) struct CheckedMounts {
    pub(crate) mounts: Vec<HostMount>,
    pub(crate) warnings: Vec<String>,
}

/// Everything a create must pass before any state exists.
pub(crate) async fn check_request(
    state: &Arc<ServiceState>,
    request: &ProvisionRequest,
) -> Result<CheckedMounts, AppError> {
    let checked = check_mounts(state, request).await?;
    // Only the Linux VM process can share a folder.
    if !checked.mounts.is_empty() && !cfg!(target_os = "linux") {
        return Err(AppError::new(
            StatusCode::NOT_IMPLEMENTED,
            "host folder mounts are not supported on this system yet".into(),
        ));
    }
    Ok(checked)
}

/// All checks of [`check_request`] except the refusal of the system itself.
pub(crate) async fn check_mounts(
    state: &Arc<ServiceState>,
    request: &ProvisionRequest,
) -> Result<CheckedMounts, AppError> {
    if request.mounts.is_empty() {
        return Ok(CheckedMounts::default());
    }
    capsem_api::validate_mounts(&request.mounts).map_err(|error| AppError::new(StatusCode::BAD_REQUEST, error))?;
    require_image(state, request).await?;
    require_access(state, &request.mounts).await?;
    let deadline = Instant::now() + CHECK_LIMIT;
    let checked = check_sources(state, &request.mounts, false, deadline).await?;
    for warning in &checked.warnings {
        tracing::warn!("{warning}");
    }
    Ok(CheckedMounts {
        mounts: checked.mounts,
        warnings: checked.warnings,
    })
}

/// Only an image workload has a place to put a mount.
async fn require_image(state: &Arc<ServiceState>, request: &ProvisionRequest) -> Result<(), AppError> {
    // A saved environment without an image is refused with its selection.
    if request.container.is_some() || request.environment.is_some() {
        return Ok(());
    }
    let no_image = || {
        AppError::new(
            StatusCode::BAD_REQUEST,
            "a mount needs an image workload: give an image, a saved environment with an image, or --from a session \
             with one"
                .into(),
        )
    };
    let from = request.from.clone().ok_or_else(no_image)?;
    state
        .off_worker(move |state| {
            let source = state.lifecycle_selection(&from, VmLifecycleIntent::Clone)?;
            crate::container_setup::recorded_image(&state, &source.id).map_err(|error| {
                AppError::new(
                    StatusCode::CONFLICT,
                    format!("cannot read the image of the source session {from:?}: {error}"),
                )
            })
        })
        .await??
        .map(|_| ())
        .ok_or_else(no_image)
}

/// The corporate and user setting, read again each time.
async fn require_access(state: &Arc<ServiceState>, mounts: &[HostMount]) -> Result<(), AppError> {
    let access = state.off_worker(|_| load_mount_access()).await?.map_err(unreadable)?;
    let refused = match access {
        MountAccess::Allowed => return Ok(()),
        MountAccess::ReadOnly if mounts.iter().all(|mount| mount.read_only) => return Ok(()),
        MountAccess::ReadOnly => "settings allow only read-only host folder mounts (vm.mounts.access)",
        MountAccess::Forbidden => "settings forbid host folder mounts (vm.mounts.access)",
    };
    Err(AppError::new(StatusCode::FORBIDDEN, refused.into()))
}

fn unreadable(error: String) -> AppError {
    AppError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("cannot read the settings for host folder mounts: {error}"),
    )
}

struct Sources {
    mounts: Vec<HostMount>,
    folders: Vec<Folder>,
    /// The opened folders, in the order of `folders`.
    directories: Vec<ContainedDir>,
    warnings: Vec<String>,
}

/// Open every source and apply the source rules. A stored source must still be
/// the folder it names. No lock is held here, and a folder that does not answer
/// delays only its own request.
async fn check_sources(
    state: &Arc<ServiceState>,
    mounts: &[HostMount],
    stored: bool,
    deadline: Instant,
) -> Result<Sources, AppError> {
    let rules = state
        .off_worker(|state| state.host_mounts.rules(&state))
        .await?
        .map_err(unreadable)?;
    let rules = Arc::new(rules);
    let mut sources = Sources {
        mounts: Vec::new(),
        folders: Vec::new(),
        directories: Vec::new(),
        warnings: Vec::new(),
    };
    for mount in mounts {
        let (rules, source, writable) = (Arc::clone(&rules), mount.source.clone(), !mount.read_only);
        let limit = deadline.saturating_duration_since(Instant::now());
        let (source, folder, directory, warning) = run_detached(&mount.source, limit, move || {
            let (path, folder, directory) = sources::open_source(&source, writable, stored)?;
            let warning = rules.check(&path, &folder)?;
            Ok::<_, AppError>((path, folder, directory, warning))
        })
        .await
        .ok_or_else(|| {
            AppError::new(
                StatusCode::CONFLICT,
                format!("mount source {:?} did not respond in time", mount.source),
            )
        })??;
        sources.mounts.push(HostMount {
            source,
            ..mount.clone()
        });
        sources.folders.push(folder);
        sources.directories.push(directory);
        sources.warnings.extend(warning);
    }
    refuse_overlapping_sources(&sources)?;
    Ok(sources)
}

/// Within one request a writable source may not share anything with another.
fn refuse_overlapping_sources(sources: &Sources) -> Result<(), AppError> {
    for (index, one) in sources.folders.iter().enumerate() {
        for (other_index, other) in sources.folders.iter().enumerate().skip(index + 1) {
            let shared = one.identity == other.identity || one.is_inside(other) || other.is_inside(one);
            if shared && (one.writable || other.writable) {
                return Err(AppError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "mount sources {:?} and {:?} overlap and one of them is writable",
                        sources.mounts[index].source, sources.mounts[other_index].source
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// The reservations of one start, kept until its VM process has exited.
pub(crate) struct PreparedMounts {
    held: Held,
    mounts: Vec<HostMount>,
    /// The folders that were checked, in mount order, and what they were then.
    /// Held until the VM process has exited.
    folders: Vec<(ContainedDir, Identity)>,
}

impl PreparedMounts {
    pub(crate) fn mounts(&self) -> &[HostMount] {
        &self.mounts
    }

    /// The `--mount INDEX:MODE:DEV:INO:PATH` and `--mount-target INDEX:PATH`
    /// arguments of the VM process. Each path comes last, so it may contain
    /// colons.
    pub(crate) fn process_args(&self) -> Vec<String> {
        self.mounts
            .iter()
            .zip(&self.folders)
            .enumerate()
            .flat_map(|(index, (mount, (_, identity)))| {
                let mode = if mount.read_only { "ro" } else { "rw" };
                let (dev, ino) = (identity.dev, identity.ino);
                [
                    "--mount".to_string(),
                    format!("{index}:{mode}:{dev}:{ino}:{}", mount.source),
                    "--mount-target".to_string(),
                    format!("{index}:{}", mount.target),
                ]
            })
            .collect()
    }

    /// The broker's own descriptors of the checked folders.
    pub(crate) fn metadata_shares(&self) -> io::Result<Vec<MetadataShare>> {
        self.mounts
            .iter()
            .zip(&self.folders)
            .map(|(mount, (folder, _))| Ok(MetadataShare::new(folder.try_clone()?, mount.read_only)))
            .collect()
    }

    /// The child process now owns them: only [`Self::release`] frees them.
    pub(crate) fn hand_over(&mut self) {
        self.held.hand_over();
    }

    pub(crate) fn registered(&self) {
        self.held.registered();
    }

    pub(crate) fn release(self) {
        self.held.release();
    }
}

pub(crate) enum Prepared {
    Mounts(PreparedMounts),
    /// The VM is running, or started to run during the wait.
    AlreadyRunning,
}

/// Check the stored mounts again and reserve their folders, before a start and
/// before any lifecycle or policy lock. An earlier process of the same VM is
/// waited for. `limit` covers that wait and the file system calls.
pub(crate) async fn prepare(
    state: &Arc<ServiceState>,
    vm_id: &str,
    mounts: &[HostMount],
    limit: Duration,
) -> Result<Prepared, SelectionRefusal> {
    let table = &state.host_mounts.reservations;
    if mounts.is_empty() {
        return Ok(Prepared::Mounts(PreparedMounts {
            held: Held::none(table),
            mounts: Vec::new(),
            folders: Vec::new(),
        }));
    }
    let names = mounts
        .iter()
        .map(|mount| format!("{:?}", mount.source))
        .collect::<Vec<_>>()
        .join(", ");
    let conflict = |message: String| SelectionRefusal(AppError::new(StatusCode::CONFLICT, message));
    let mut deadline = Instant::now() + limit;
    loop {
        if state.instances.lock().unwrap().contains_key(vm_id) {
            return Ok(Prepared::AlreadyRunning);
        }
        if let Err(ending) = state.lifecycle.check_accepting_launches() {
            return Err(conflict(ending.to_string()));
        }
        let holding = table.holding(vm_id);
        if holding == Holding::Starting {
            // Another start of this VM ends within its own limits.
            tokio::time::sleep(RETRY).await;
            deadline += RETRY;
            continue;
        }
        if holding == Holding::Stuck {
            return Err(conflict(format!(
                "the earlier VM process that mounted {names} could not be waited for; restart the service"
            )));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(conflict(format!(
                "timed out preparing mount source {names}; an earlier process may still be stopping, try again"
            )));
        }
        if holding == Holding::Stopping {
            tokio::time::sleep(RETRY.min(deadline - now)).await;
            continue;
        }
        let attempt = tokio::time::timeout_at(deadline, async {
            require_access(state, mounts).await?;
            check_sources(state, mounts, true, deadline).await
        });
        let sources = tokio::select! {
            sources = attempt => match sources {
                Ok(sources) => sources.map_err(SelectionRefusal)?,
                Err(_) => continue,
            },
            // The end of the service does not wait for a hung folder.
            () = ending(state) => continue,
        };
        let identities: Vec<Identity> = sources.folders.iter().map(|folder| folder.identity).collect();
        match table.reserve(vm_id, sources.folders) {
            Ok(held) => {
                return Ok(Prepared::Mounts(PreparedMounts {
                    held,
                    mounts: sources.mounts,
                    folders: sources.directories.into_iter().zip(identities).collect(),
                }))
            }
            // Another start of this VM came first: wait for it.
            Err(Refusal::SameVm) => tokio::time::sleep(RETRY).await,
            Err(Refusal::Overlap(index)) => {
                return Err(conflict(format!(
                    "mount source {:?} overlaps a folder that another VM has mounted writable, or is writable and \
                     holds a folder that another VM has mounted",
                    sources.mounts[index].source
                )))
            }
            Err(Refusal::Stuck(index)) => {
                return Err(conflict(format!(
                    "mount source {:?} is held by a VM process that could not be waited for; restart the service",
                    sources.mounts[index].source
                )))
            }
        }
    }
}

/// The source of the mount that the start `generation` of this session could
/// not share, as the last `lines` of its process log say.
pub(crate) fn changed_source(
    session_dir: &Path,
    generation: uuid::Uuid,
    mounts: &[HostMount],
    lines: usize,
) -> Option<String> {
    let tail = crate::vm_files::read_process_log_tail(session_dir, lines);
    let index = capsem_proto::host_mounts::identity_error_index(&tail, generation)?;
    mounts.get(usize::from(index)).map(|mount| mount.source.clone())
}

/// [`changed_source`] for the last start that recorded itself in this session.
pub(crate) fn changed_source_of_last_start(session_dir: &Path, mounts: &[HostMount], lines: usize) -> Option<String> {
    if mounts.is_empty() {
        return None;
    }
    let session = ContainedDir::open_root(session_dir).ok()?;
    let started = capsem_core::session::read_spawn_identity(&session).ok()??;
    changed_source(session_dir, started.generation(), mounts, lines)
}

/// The answer to a start whose VM process found `source` changed.
pub(crate) fn changed_refusal(source: &str) -> AppError {
    AppError::new(
        StatusCode::CONFLICT,
        format!("mounted folder {source:?} changed while the VM was starting; check the folder and try again"),
    )
}

async fn ending(state: &ServiceState) {
    while state.lifecycle.check_accepting_launches().is_ok() {
        tokio::time::sleep(RETRY).await;
    }
}

/// A repository is checked out below the workspace, so a mount that equals,
/// holds or is inside its destination would receive the clone.
pub(crate) fn refuse_repositories(
    mounts: &[HostMount],
    repositories: &[capsem_config::environment::EnvironmentRepository],
) -> Result<(), SelectionRefusal> {
    for mount in mounts {
        let Some(below) = below_workspace(&mount.target) else {
            continue;
        };
        for repository in repositories {
            let destination = PathBuf::from(repository.destination.to_ascii_lowercase());
            if below.starts_with(&destination) || destination.starts_with(&below) {
                return Err(SelectionRefusal(AppError::new(
                    StatusCode::CONFLICT,
                    format!(
                        "mount target {:?} overlaps the environment's repository destination {:?}",
                        mount.target, repository.destination
                    ),
                )));
            }
        }
    }
    Ok(())
}

/// The part of a target below the workspace, which is shown at `/workspace`
/// and at `/home`. ASCII case is ignored, as for all targets there.
fn below_workspace(target: &str) -> Option<PathBuf> {
    let lower = target.to_ascii_lowercase();
    let mut components = Path::new(&lower).components();
    let root = components.next() == Some(Component::RootDir);
    let view = matches!(components.next(), Some(Component::Normal(name)) if name == "workspace" || name == "home");
    (root && view).then(|| components.as_path().to_path_buf())
}

/// The mounts of a VM, from the running instance or else from its record.
pub(crate) fn mounts_of(state: &ServiceState, id: &str) -> Vec<HostMount> {
    let running = state
        .instances
        .lock()
        .unwrap()
        .get(id)
        .map(|instance| instance.mounts.clone());
    running.unwrap_or_else(|| {
        crate::vm_lifecycle::find_persistent_entry_by_route_id(state, id)
            .map(|entry| entry.mounts)
            .unwrap_or_default()
    })
}

/// The names of a path, without empty and `.` components.
fn names(path: &str) -> Vec<&str> {
    path.split('/').filter(|name| !matches!(*name, "" | ".")).collect()
}

/// A target as a path in the session workspace, when the workspace shows it.
fn in_workspace(target: &str) -> Option<Vec<&str>> {
    match names(target).split_first() {
        Some((&("workspace" | "home"), rest)) => Some(rest.to_vec()),
        _ => None,
    }
}

fn same_name(left: &str, right: &str, ignore_case: bool) -> bool {
    left == right || ignore_case && left.eq_ignore_ascii_case(right)
}

/// Refuse a file transfer at or below a mount's target: it would reach the
/// folder underneath the mount. `relative` is the path in the session
/// workspace, empty for the workspace itself.
pub(crate) fn refuse_transfer(mounts: &[HostMount], relative: &str) -> Result<(), AppError> {
    transfer_refusal(mounts, relative, cfg!(target_os = "macos"))
}

/// [`refuse_transfer`] on a file system that ignores ASCII case, or not.
pub(crate) fn transfer_refusal(mounts: &[HostMount], relative: &str, ignore_case: bool) -> Result<(), AppError> {
    let path = names(relative);
    for mount in mounts {
        let Some(target) = in_workspace(&mount.target) else {
            continue;
        };
        if path.len() >= target.len() && target.iter().zip(&path).all(|(a, b)| same_name(a, b, ignore_case)) {
            let host = path[target.len()..]
                .iter()
                .fold(PathBuf::from(&mount.source), |host, name| host.join(name));
            return Err(AppError::new(
                StatusCode::CONFLICT,
                format!(
                    "{relative:?} is in the host folder mounted at {:?}; use {host:?} on the host instead",
                    mount.target
                ),
            ));
        }
    }
    Ok(())
}

/// Whether `relative`, a path in the session workspace, is a mount's target.
pub(crate) fn is_mount_point(mounts: &[HostMount], relative: &str) -> bool {
    let path = names(relative);
    mounts
        .iter()
        .filter_map(|mount| in_workspace(&mount.target))
        .any(|target| {
            target.len() == path.len()
                && target
                    .iter()
                    .zip(&path)
                    .all(|(a, b)| same_name(a, b, cfg!(target_os = "macos")))
        })
}

/// [`refuse_repositories`] for the environment revision that a start will use.
/// Blocking: call it from a worker that may wait for the store.
pub(crate) fn refuse_environment_repositories(
    state: &ServiceState,
    mounts: &[HostMount],
    environment: Option<&EnvironmentRevisionParent>,
) -> anyhow::Result<()> {
    let (false, Some(reference)) = (mounts.is_empty(), environment) else {
        return Ok(());
    };
    let revision = tokio::runtime::Handle::current()
        .block_on(
            state
                .environments
                .load_revision(&reference.environment_id, &reference.revision_id),
        )
        // The context that the later load of the same revision gives.
        .map_err(|error| anyhow::Error::new(error).context("verify environment boot revision"))?;
    Ok(refuse_repositories(mounts, &revision.specification.repositories)?)
}
