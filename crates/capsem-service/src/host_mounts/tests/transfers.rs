//! A file transfer must not reach the folder that a mount hides.

use super::*;
use crate::host_mounts::{is_mount_point, transfer_refusal};

fn mount(source: &str, target: &str) -> HostMount {
    HostMount {
        source: source.into(),
        target: target.into(),
        read_only: false,
    }
}

fn mounts() -> Vec<HostMount> {
    vec![
        mount("/h/project", "/workspace/my-app"),
        mount("/h/tools", "/home/capsem/tools"),
        mount("/h/opt", "/opt/reference"),
    ]
}

#[test]
fn every_spelling_at_or_below_a_target_is_refused_and_names_the_host_path() {
    for (relative, host) in [
        ("my-app", "/h/project"),
        ("my-app/", "/h/project"),
        ("./my-app", "/h/project"),
        ("my-app/src/main.rs", "/h/project/src/main.rs"),
        ("./my-app/./src//main.rs", "/h/project/src/main.rs"),
        ("capsem/tools", "/h/tools"),
        ("capsem/./tools/run.sh", "/h/tools/run.sh"),
    ] {
        for ignore_case in [false, true] {
            let refused = transfer_refusal(&mounts(), relative, ignore_case).expect_err(relative);
            assert_eq!(refused.status, StatusCode::CONFLICT, "{relative}");
            let message = refused.into_message();
            assert!(message.contains(&format!("{host:?}")), "{relative}: {message}");
        }
    }
}

#[test]
fn neighbors_parents_and_folders_outside_the_workspace_stay_allowed() {
    // The empty path is the workspace itself, which a listing may name. A
    // target outside the workspace hides nothing in it.
    for relative in [
        "",
        ".",
        "my-app-two/a",
        "my-ap",
        "other/my-app",
        "capsem",
        "capsem/toolsx",
        "tools",
        "reference/a",
        "opt/reference/a",
        "workspace/my-app",
    ] {
        for ignore_case in [false, true] {
            assert!(transfer_refusal(&mounts(), relative, ignore_case).is_ok(), "{relative}");
        }
    }
}

/// On macOS a different case names the same folder; on Linux another one.
#[test]
fn a_case_variant_is_the_same_folder_only_where_the_file_system_ignores_case() {
    for relative in ["My-App/a", "CAPSEM/Tools"] {
        assert!(transfer_refusal(&mounts(), relative, true).is_err(), "{relative}");
        assert!(transfer_refusal(&mounts(), relative, false).is_ok(), "{relative}");
    }
    assert_eq!(
        crate::host_mounts::refuse_transfer(&mounts(), "My-App/a").is_err(),
        cfg!(target_os = "macos")
    );
}

#[test]
fn only_the_target_itself_is_a_mount_point() {
    for (relative, expected) in [
        ("my-app", true),
        ("capsem/tools", true),
        ("capsem", false),
        ("my-app/src", false),
        ("reference", false),
    ] {
        assert_eq!(is_mount_point(&mounts(), relative), expected, "{relative}");
    }
}
