use super::*;

/// The launcher in the guest is held to the same list.
const TARGETS: &str = include_str!("../../../../tests/fixtures/oci/mount_targets.json");

#[derive(Deserialize)]
struct TargetCases {
    accepted: Vec<Vec<String>>,
    refused: Vec<Vec<String>>,
}

fn mount(source: &str, target: &str) -> HostMount {
    HostMount {
        source: source.into(),
        target: target.into(),
        read_only: false,
    }
}

fn request(targets: &[String]) -> Vec<HostMount> {
    targets
        .iter()
        .enumerate()
        .map(|(index, target)| mount(&format!("/srv/{index}"), target))
        .collect()
}

#[test]
fn shared_target_list_is_accepted_and_refused_as_written() {
    let cases: TargetCases = serde_json::from_str(TARGETS).unwrap();
    assert!(!cases.accepted.is_empty() && !cases.refused.is_empty());
    let wrongly_refused: Vec<_> = cases
        .accepted
        .iter()
        .filter_map(|targets| validate_mounts(&request(targets)).err().map(|error| (targets, error)))
        .collect();
    let wrongly_accepted: Vec<_> = cases
        .refused
        .iter()
        .filter(|targets| validate_mounts(&request(targets)).is_ok())
        .collect();
    assert!(wrongly_refused.is_empty(), "refused: {wrongly_refused:#?}");
    assert!(wrongly_accepted.is_empty(), "accepted: {wrongly_accepted:#?}");
}

#[test]
fn a_target_has_at_most_4096_characters() {
    let longest = format!("/opt/{}", "a".repeat(4091));
    assert_eq!(longest.len(), 4096);
    validate_mounts(&[mount("/srv/a", &longest)]).unwrap();
    assert!(validate_mounts(&[mount("/srv/a", &format!("{longest}a"))]).is_err());
}

#[test]
fn at_most_four_mounts_are_accepted() {
    let four: Vec<_> = (0..4).map(|i| mount("/srv/a", &format!("/opt/{i}"))).collect();
    validate_mounts(&four).unwrap();
    let five: Vec<_> = (0..5).map(|i| mount("/srv/a", &format!("/opt/{i}"))).collect();
    let error = validate_mounts(&five).unwrap_err();
    assert!(error.contains("at most 4"), "{error}");
}

#[test]
fn a_source_must_be_absolute_and_free_of_control_characters() {
    for source in ["/srv/my app", "/srv/a:b", "/srv/a, b ", "/srv/café"] {
        validate_mounts(&[mount(source, "/opt/a")]).unwrap_or_else(|error| panic!("{source:?}: {error}"));
    }
    for source in [
        "",
        "srv/a",
        "~/a",
        "./a",
        "/srv/a\n",
        "/srv/a\0",
        "/srv/\u{7f}",
        "/srv/\u{85}",
    ] {
        let error = validate_mounts(&[mount(source, "/opt/a")]).unwrap_err();
        assert!(error.contains("source"), "{source:?}: {error}");
    }
}

#[test]
fn a_workdir_at_or_below_a_removed_mount_is_dropped() {
    let removed = [mount("/srv/a", "/workspace/my-app")];
    for workdir in [
        "/workspace/my-app",
        "/workspace/my-app/src",
        "/home/my-app",
        "/home/MY-APP/src",
    ] {
        assert_eq!(carried_workdir(Some(workdir), &removed, &[]), None, "{workdir}");
    }
    assert_eq!(carried_workdir(None, &removed, &[]), None);
}

#[test]
fn a_workdir_elsewhere_is_kept() {
    let removed = [mount("/srv/a", "/workspace/my-app"), mount("/srv/b", "/opt/App")];
    for workdir in [
        "/workspace",
        "/workspace/my-app-two",
        "/workspace/other",
        "/opt/app",
        "/srv/x",
    ] {
        assert_eq!(
            carried_workdir(Some(workdir), &removed, &[]).as_deref(),
            Some(workdir),
            "{workdir}"
        );
    }
}

#[test]
fn a_new_mount_at_the_same_target_keeps_the_workdir() {
    let removed = [mount("/srv/a", "/workspace/my-app")];
    let added = [mount("/srv/b", "/home/My-App")];
    let workdir = "/workspace/my-app/src";
    assert_eq!(
        carried_workdir(Some(workdir), &removed, &added).as_deref(),
        Some(workdir)
    );
    let elsewhere = [mount("/srv/b", "/workspace/my-app/src")];
    assert_eq!(carried_workdir(Some(workdir), &removed, &elsewhere), None);
}
