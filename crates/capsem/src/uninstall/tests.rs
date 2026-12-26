use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::*;

/// Every name, mode, link target and content below `folder`.
fn checksum(folder: &Path) -> Vec<(String, u32, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let content = if meta.is_symlink() {
                std::fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
            } else if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                pending.push(path.clone());
                Vec::new()
            };
            let name = path.strip_prefix(folder).unwrap().display().to_string();
            found.push((name, meta.permissions().mode(), content));
        }
    }
    found.sort();
    found
}

/// Removing Capsem must never reach the folders its VMs had mounted.
#[test]
fn removing_the_capsem_folder_leaves_mounted_projects_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::write(project.join(".git/config"), "[core]\n").unwrap();
    std::fs::write(project.join("main.rs"), "fn main() {}\n").unwrap();
    // A mode that removal would repair if it ever walked into the project.
    std::fs::set_permissions(project.join(".git"), std::fs::Permissions::from_mode(0o750)).unwrap();
    let before = checksum(root.path().join("project").as_path());

    let home = root.path().join("capsem-home");
    let session = home.join("run/persistent/vm-1");
    // The empty folder a mount covers in the session workspace.
    let mount_point = session.join("guest/workspace/my-app");
    std::fs::create_dir_all(&mount_point).unwrap();
    std::fs::write(
        home.join("run/persistent_registry.json"),
        serde_json::json!({"vms": {"vm-1": {"mounts": [
            {"source": project, "target": "/workspace/my-app", "read_only": false}
        ]}}})
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink(&project, session.join("guest/workspace/link-to-project")).unwrap();
    std::fs::set_permissions(&mount_point, std::fs::Permissions::from_mode(0o000)).unwrap();

    remove_capsem_home(&home);

    assert!(!home.exists(), "the Capsem folder is removed");
    assert_eq!(checksum(&project), before);
}
