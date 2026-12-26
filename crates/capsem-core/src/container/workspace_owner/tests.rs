use super::*;
use std::os::unix::fs::{symlink, PermissionsExt};

fn stage(session: &std::path::Path) -> std::path::PathBuf {
    session.join(crate::session::IMAGE_SHARE_DIR)
}

#[test]
fn writable_legacy_options_cannot_become_trusted_launch_authority() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let writable = session
        .join(crate::GUEST_SHARE_DIR)
        .join(crate::session::WORKSPACE_DIR)
        .join(super::super::STAGE);
    std::fs::create_dir_all(&writable).unwrap();
    std::fs::write(writable.join("options.json"), br#"{"env":{"INJECTED":"yes"}}"#).unwrap();
    let error = refresh(&session).unwrap_err().to_string();
    assert!(error.contains("guest-writable"), "{error}");
    assert!(!stage(&session).join("options.json").exists());
}

fn legacy_stage(session: &std::path::Path) -> std::path::PathBuf {
    let stage = stage(session);
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(
        stage.join("options.json"),
        serde_json::to_vec(&serde_json::json!({
            "manifest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "env": {"KEEP": "yes"}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(stage.join("launch.py"), b"legacy launcher").unwrap();
    std::fs::write(stage.join("runtime_console.py"), b"legacy console owner").unwrap();
    stage
}

#[test]
fn cold_rebind_preserves_options_and_refuses_another_environment_revision() {
    use crate::container::stage::EnvironmentLaunchContext;
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    let original = EnvironmentLaunchContext {
        session_id: uuid::Uuid::from_u128(1),
        owner_generation: uuid::Uuid::from_u128(2),
        environment_id: uuid::Uuid::from_u128(3),
        revision_id: uuid::Uuid::from_u128(4),
    };
    let options = serde_json::json!({"env":{"KEEP":"yes"},"environment":original});
    std::fs::write(stage.join("options.json"), serde_json::to_vec(&options).unwrap()).unwrap();
    let next = EnvironmentLaunchContext {
        session_id: uuid::Uuid::from_u128(5),
        owner_generation: uuid::Uuid::from_u128(6),
        ..original
    };
    rebind_environment(&session, &next).unwrap();
    let bound: serde_json::Value = serde_json::from_slice(&std::fs::read(stage.join("options.json")).unwrap()).unwrap();
    assert_eq!(bound["env"], options["env"]);
    assert_eq!(bound["environment"], serde_json::to_value(next).unwrap());
    let changed = EnvironmentLaunchContext {
        revision_id: uuid::Uuid::from_u128(7),
        ..next
    };
    assert!(rebind_environment(&session, &changed).is_err());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(stage.join("options.json")).unwrap()).unwrap(),
        bound
    );
}

#[test]
#[cfg(target_os = "linux")]
fn legacy_stage_is_upgraded_once_without_losing_options() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);

    assert!(refresh(&session).unwrap());
    let options: serde_json::Value =
        serde_json::from_slice(&std::fs::read(stage.join("options.json")).unwrap()).unwrap();
    assert_eq!(options["workspace_owner"], "image_user");
    assert_eq!(options["env"]["KEEP"], "yes");
    assert_eq!(std::fs::read(stage.join("launch.py")).unwrap(), super::super::LAUNCHER);
    for name in std::iter::once("options.json").chain(super::super::LAUNCHER_FILES.iter().map(|(name, _)| *name)) {
        let mode = std::fs::metadata(stage.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "migration must not widen {name}");
    }
    assert!(!refresh(&session).unwrap(), "current stage must be idempotent");
}

#[test]
fn an_existing_owner_policy_does_not_keep_an_obsolete_launcher() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    let options = br#"{ "workspace_owner": "image_user", "env": {"KEEP":"yes"} }"#;
    std::fs::write(stage.join("options.json"), options).unwrap();
    std::fs::write(stage.parent().unwrap().join("user-data"), b"keep workspace").unwrap();

    assert!(refresh(&session).unwrap());
    assert_eq!(std::fs::read(stage.join("launch.py")).unwrap(), super::super::LAUNCHER);
    assert_eq!(std::fs::read(stage.join("options.json")).unwrap(), options);
    assert_eq!(
        std::fs::read(stage.parent().unwrap().join("user-data")).unwrap(),
        b"keep workspace"
    );
    let mode = std::fs::metadata(stage.join("launch.py")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(!refresh(&session).unwrap());
}

#[test]
#[cfg(target_os = "macos")]
fn macos_launcher_refresh_preserves_the_image_ownership_contract() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    let options = std::fs::read(stage.join("options.json")).unwrap();

    assert!(refresh(&session).unwrap());
    assert_eq!(std::fs::read(stage.join("options.json")).unwrap(), options);
    assert_eq!(std::fs::read(stage.join("launch.py")).unwrap(), super::super::LAUNCHER);
    assert!(!refresh(&session).unwrap());
}

#[test]
fn missing_workspace_stage_or_options_is_not_a_migration() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    std::fs::create_dir_all(&session).unwrap();
    assert!(!refresh(&session).unwrap());
    std::fs::create_dir_all(stage(&session)).unwrap();
    assert!(!refresh(&session).unwrap());
}

#[test]
fn missing_launcher_is_repaired_for_a_valid_stage() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    std::fs::remove_file(stage.join("launch.py")).unwrap();
    assert!(refresh(&session).unwrap());
    assert_eq!(std::fs::read(stage.join("launch.py")).unwrap(), super::super::LAUNCHER);
}

#[test]
fn a_current_launcher_still_refreshes_its_missing_console_module() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    std::fs::write(stage.join("options.json"), br#"{"workspace_owner":"image_user"}"#).unwrap();
    std::fs::write(stage.join("launch.py"), super::super::LAUNCHER).unwrap();
    std::fs::remove_file(stage.join("runtime_console.py")).unwrap();
    assert!(refresh(&session).unwrap());
    assert_eq!(
        std::fs::read(stage.join("runtime_console.py")).unwrap(),
        include_bytes!("../../../../../guest/artifacts/container/runtime_console.py")
    );
    assert!(!refresh(&session).unwrap());
}

#[test]
fn control_file_links_are_refused_without_touching_their_targets() {
    for name in std::iter::once("options.json").chain(super::super::LAUNCHER_FILES.iter().map(|(name, _)| *name)) {
        let root = tempfile::tempdir().unwrap();
        let session = root.path().join("session");
        let stage = legacy_stage(&session);
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        // The legacy fixture predates new modules. An old ordinary helper
        // can become a link just as an existing control file can.
        if !stage.join(name).exists() {
            std::fs::write(stage.join(name), b"old helper").unwrap();
        }
        std::fs::remove_file(stage.join(name)).unwrap();
        symlink(&outside, stage.join(name)).unwrap();

        assert!(refresh(&session).is_err(), "{name} link must be refused");
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
    }
}

#[test]
fn oversized_options_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    let stage = legacy_stage(&session);
    std::fs::File::options()
        .write(true)
        .open(stage.join("options.json"))
        .unwrap()
        .set_len(CONTROL_FILE_LIMIT + 1)
        .unwrap();
    let error = refresh(&session).unwrap_err().to_string();
    assert!(error.contains("control-file limit"), "{error}");
}

fn mount(target: &str, read_only: bool) -> capsem_api::HostMount {
    capsem_api::HostMount {
        source: "/srv/host-only".into(),
        target: target.into(),
        read_only,
    }
}

fn options_of(session: &std::path::Path) -> serde_json::Value {
    let path = crate::session::image_share_path(session).join("options.json");
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn replacing_mounts_rewrites_only_the_two_fields_and_never_another_session() {
    let root = tempfile::tempdir().unwrap();
    let (source, copy) = (root.path().join("source"), root.path().join("copy"));
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(&copy).unwrap();
    let original = br#"{"manifest":"m","env":{"KEEP":"yes"},"mounts":[{"index":0,"target":"/workspace/old","read_only":false}],"workdir":"/workspace/old"}"#;
    crate::session::publish_launch_control(&source, "options.json", original).unwrap();
    // A clone can hold the source's own inode; rewriting it must not reach back.
    let share = crate::session::prepare_image_share(&copy).unwrap();
    std::fs::hard_link(
        crate::session::image_share_path(&source).join("options.json"),
        share.join("options.json"),
    )
    .unwrap();

    assert!(replace_mounts(&copy, &[mount("/opt/new", true)], Some("/opt/new/src")).unwrap());
    assert_eq!(
        options_of(&copy),
        serde_json::json!({
            "manifest": "m",
            "env": {"KEEP": "yes"},
            "mounts": [{"index": 0, "target": "/opt/new", "read_only": true}],
            "workdir": "/opt/new/src",
        })
    );
    assert!(replace_mounts(&copy, &[], None).unwrap());
    assert_eq!(
        options_of(&copy),
        serde_json::json!({"manifest": "m", "env": {"KEEP": "yes"}})
    );
    assert_eq!(
        std::fs::read(crate::session::image_share_path(&source).join("options.json")).unwrap(),
        original
    );
}

#[test]
fn replacing_mounts_without_staged_options_changes_nothing_and_refuses_a_link() {
    let root = tempfile::tempdir().unwrap();
    let session = root.path().join("session");
    std::fs::create_dir_all(&session).unwrap();
    let mounts = [mount("/workspace/project", false)];
    assert!(!replace_mounts(&session, &mounts, None).unwrap());
    assert!(!crate::session::image_share_path(&session).exists());
    let share = crate::session::prepare_image_share(&session).unwrap();
    assert!(!replace_mounts(&session, &mounts, None).unwrap());
    assert_eq!(std::fs::read_dir(&share).unwrap().count(), 0);

    let outside = root.path().join("outside");
    std::fs::write(&outside, b"{}").unwrap();
    std::os::unix::fs::symlink(&outside, share.join("options.json")).unwrap();
    assert!(replace_mounts(&session, &mounts, None).is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"{}");
}
