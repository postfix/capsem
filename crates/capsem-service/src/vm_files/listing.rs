//! The files API's directory listing of a session workspace.

use super::*;
use capsem_api::HostMount;

/// Recursively list a directory up to `max_depth`. Symlinks and special
/// files are neither followed nor shown. A mount's target is marked and not
/// entered: what lies there in the workspace is hidden from the VM.
pub(crate) fn list_dir_recursive(
    dir: &ContainedDir,
    rel_prefix: &str,
    current_depth: u32,
    max_depth: u32,
    mounts: &[HostMount],
) -> Vec<FileListEntry> {
    let mut items = match dir.entries() {
        Ok(items) => items,
        Err(_) => return Vec::new(),
    };
    items.retain(|item| item.kind != EntryKind::Other);
    items.sort_by(|a, b| {
        let a_is_dir = a.kind == EntryKind::Directory;
        let b_is_dir = b.kind == EntryKind::Directory;
        b_is_dir.cmp(&a_is_dir).then_with(|| a.name.cmp(&b.name))
    });

    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let name = item.name.to_string_lossy().into_owned();
        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };

        if item.kind == EntryKind::Directory {
            let mount = crate::host_mounts::is_mount_point(mounts, &rel_path);
            let children = if !mount && current_depth < max_depth {
                dir.descend(&item.name)
                    .ok()
                    .map(|child| list_dir_recursive(&child, &rel_path, current_depth + 1, max_depth, mounts))
            } else {
                None
            };
            entries.push(FileListEntry {
                name,
                path: rel_path,
                entry_type: api::FileEntryType::Directory,
                size: 0,
                mtime: item.mtime_secs,
                mime: None,
                label: None,
                is_text: None,
                children,
                mount,
            });
        } else {
            let file_type = match dir.open_file(&item.name, ContainedOpenOptions::read_only()) {
                Ok(mut file) => identify_file(StdPath::new(&name), &mut file),
                Err(_) => FileType::UNKNOWN,
            };
            entries.push(FileListEntry {
                name,
                path: rel_path,
                entry_type: api::FileEntryType::File,
                size: item.size,
                mtime: item.mtime_secs,
                mime: Some(file_type.mime.to_string()),
                label: Some(file_type.label.to_string()),
                is_text: Some(file_type.is_text),
                children: None,
                mount: false,
            });
        }
    }
    entries
}

pub(crate) async fn handle_list_files(
    State(state): State<Arc<ServiceState>>,
    Path(id): Path<String>,
    Query(params): Query<FileListQuery>,
) -> Result<Json<FileListResponse>, AppError> {
    let depth = params.depth.min(6);
    let container = crate::container_setup::runs_container(&state, &id).await;
    let rel_path = resolve_dir_path(params.path.as_deref().unwrap_or(""), params.exact, container)?;
    let mounts = crate::host_mounts::mounts_of(&state, &id);
    crate::host_mounts::refuse_transfer(&mounts, &rel_path)?;
    let target = workspace_root(&state, &id)?
        .walk(StdPath::new(&rel_path))
        .map_err(workspace_io_error)?;

    // Directory reads are blocking I/O -- run in spawn_blocking
    let entries = tokio::task::spawn_blocking(move || list_dir_recursive(&target, &rel_path, 1, depth, &mounts))
        .await
        .map_err(|e| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("list: {e}")))?;

    Ok(Json(FileListResponse { entries }))
}
