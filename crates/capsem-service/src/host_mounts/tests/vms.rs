//! Mounts through the life of a VM, with a stand-in for the VM process.

use super::service::{fixture_with, mount, Fixture, Guards};
use crate::host_mounts::{prepare, CheckedMounts, Prepared, PreparedMounts};
use crate::tests::{
    insert_fake_instance_with_session_dir, install_test_ledger_worker, install_test_runtime_assets, route_request,
    test_persistent_entry, test_provision_options,
};
use crate::{CloneFrom, ProvisionOptions};
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use capsem_api::{HostMount, ProvisionRequest};
use capsem_logger::events::EnvironmentRevisionParent;
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);
/// Records its arguments, sends the frame of `<script>.frame` to its broker,
/// reports the launch and stays; fails once like a launchd cleanup when
/// `<script>.fail-once` exists. With `<script>.changed` it ends after that many
/// seconds as a VM process does that cannot share its first folder.
const VM_PROCESS: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$0.args"
if [ -e "$0.frame" ]; then cat "$0.frame" >&0; fi
if [ -e "$0.changed" ]; then
  : > "$0.failing"
  sleep "$(cat "$0.changed")"
  while [ "$#" -gt 0 ]; do
    if [ "$1" = "--spawn-generation" ]; then generation="$2"; fi
    shift
  done
  echo "Error: mount identity changed generation=$generation index=0" >&2
  exit 1
fi
if [ -e "$0.fail-once" ]; then
  rm "$0.fail-once"
  echo "com.apple.security.virtualization entitlement"
  exit 1
fi
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--uds-path" ]; then
    printf launched > "${2%.sock}.launched"
    printf ready > "${2%.sock}.ready"
    shift 2
  else
    shift
  fi
done
exec sleep 30
"#;

pub(super) async fn vms() -> (Guards, Fixture) {
    let (guards, fixture) = fixture_with(|state, directory| {
        use std::os::unix::fs::PermissionsExt;
        let script = directory.join("bin/fake-capsem-process");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, VM_PROCESS).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        state.process_binary = script;
        install_test_ledger_worker(state, directory);
    })
    .await;
    install_test_runtime_assets(&fixture.state);
    (guards, fixture)
}

async fn prepared(fixture: &Fixture, id: &str, mounts: &[HostMount]) -> PreparedMounts {
    match prepare(&fixture.state, id, mounts, LIMIT).await {
        Ok(Prepared::Mounts(mounts)) => mounts,
        Ok(Prepared::AlreadyRunning) => panic!("{id} is already running"),
        Err(refusal) => panic!("{refusal}"),
    }
}

pub(super) struct Create {
    mounts: Vec<HostMount>,
    workdir: Option<String>,
    from: Option<(&'static str, bool)>,
    environment: Option<EnvironmentRevisionParent>,
}

impl Create {
    pub(super) fn mounting(mounts: &[HostMount]) -> Self {
        Self {
            mounts: mounts.to_vec(),
            workdir: None,
            from: None,
            environment: None,
        }
    }
}

/// A named VM, as the producer under `POST /vms/create` makes it.
pub(super) async fn create(fixture: &Fixture, name: &'static str, request: Create) -> anyhow::Result<String> {
    let id = crate::new_persistent_vm_id();
    let prepared = prepared(fixture, &id, &request.mounts).await;
    let vm_id = id.clone();
    fixture
        .state
        .off_worker(move |state| {
            state.provision_sandbox_generation(
                ProvisionOptions {
                    persistent: true,
                    environment: request.environment,
                    mounts: request.mounts,
                    workdir: request.workdir,
                    prepared: Some(prepared),
                    from: request.from.map(|(source, replace_image)| CloneFrom {
                        source: source.into(),
                        expected: None,
                        cancel: None,
                        replace_image,
                    }),
                    ..test_provision_options(&vm_id, name)
                },
                capsem_crypto::uuid_v4(),
            )
        })
        .await
        .unwrap()?;
    Ok(id)
}

pub(super) async fn send(fixture: &Fixture, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    route_request(crate::build_service_router(fixture.state.clone()), method, uri, body).await
}

pub(super) async fn stop(fixture: &Fixture, id: &str) {
    let (status, body) = send(fixture, Method::POST, &format!("/vms/{id}/stop"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tokio::time::timeout(LIMIT, async {
        while fixture.state.host_mounts.held_until_exit(id).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the exit releases the folders");
}

/// The stand-in boots no guest, so give the session the disk a resume wants.
pub(super) fn resumable(fixture: &Fixture, name: &str) {
    let mut registry = fixture.state.persistent_registry.lock().unwrap();
    let entry = registry.get_mut(name).expect("registered");
    let rootfs = capsem_core::session::system_overlay_image_path(&entry.session_dir);
    std::fs::create_dir_all(rootfs.parent().unwrap()).unwrap();
    std::fs::File::create(rootfs).unwrap().set_len(1 << 30).unwrap();
    entry.defunct = false;
    entry.last_error = None;
    drop(registry);
}

pub(super) fn entry(fixture: &Fixture, name: &str) -> crate::PersistentVmEntry {
    fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .get(name)
        .expect("registered")
        .clone()
}

pub(super) fn one_mount(fixture: &Fixture) -> [HostMount; 1] {
    [mount(&fixture.folder("project"), "/workspace/project", false)]
}

#[tokio::test]
async fn a_created_vm_records_its_mounts_holds_them_until_the_exit_and_shows_them() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let id = create(
        &fixture,
        "mounted",
        Create {
            workdir: Some("/workspace/project".into()),
            ..Create::mounting(&mounts)
        },
    )
    .await
    .unwrap();
    let saved = entry(&fixture, "mounted");
    assert_eq!(saved.mounts, mounts);
    assert_eq!(saved.workdir.as_deref(), Some("/workspace/project"));
    {
        let instances = fixture.state.instances.lock().unwrap();
        assert_eq!(instances[&id].mounts, mounts);
        assert_eq!(instances[&id].workdir.as_deref(), Some("/workspace/project"));
        drop(instances);
    }
    assert!(fixture.state.host_mounts.held_until_exit(&id).is_some());
    let info = format!("/vms/{id}/info");
    let shown = |body: &Value| serde_json::from_value::<Vec<HostMount>>(body["mounts"].clone()).ok();
    assert_eq!(
        shown(&send(&fixture, Method::GET, &info, None).await.1),
        Some(mounts.to_vec())
    );
    stop(&fixture, &id).await;
    assert_eq!(
        shown(&send(&fixture, Method::GET, &info, None).await.1),
        Some(mounts.to_vec())
    );
}

#[tokio::test]
async fn a_producer_refuses_mounts_that_were_not_prepared() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let id = crate::new_persistent_vm_id();
    let vm_id = id.clone();
    let result = fixture
        .state
        .off_worker(move |state| {
            state.provision_sandbox_generation(
                ProvisionOptions {
                    persistent: true,
                    mounts: mounts.to_vec(),
                    ..test_provision_options(&vm_id, "unprepared")
                },
                capsem_crypto::uuid_v4(),
            )
        })
        .await
        .unwrap();
    assert!(result.unwrap_err().to_string().contains("prepared"));
    assert!(!fixture.state.run_dir.join("persistent").join(&id).exists());
}

pub(super) async fn resume(fixture: &Fixture, id: &str) -> (StatusCode, Value) {
    send(fixture, Method::POST, &format!("/vms/{id}/resume"), None).await
}

#[tokio::test]
async fn a_stopped_vm_with_mounts_starts_only_with_its_prepared_folders() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let id = create(&fixture, "mounted", Create::mounting(&mounts)).await.unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "mounted");

    let other = [mount(&fixture.folder("other"), "/workspace/other", false)];
    for prepared in [None, Some(prepared(&fixture, &id, &other).await)] {
        let vm = id.clone();
        let error = fixture
            .state
            .off_worker(move |state| state.resume_sandbox(&vm, None, None, None, prepared))
            .await
            .unwrap()
            .unwrap_err();
        let refusal = error
            .downcast::<crate::lifecycle_readiness::SelectionRefusal>()
            .expect("a typed refusal");
        assert_eq!(refusal.0.status, StatusCode::CONFLICT, "{refusal}");
        assert!(fixture.state.instances.lock().unwrap().is_empty());
    }

    let (status, body) = resume(&fixture, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.state.instances.lock().unwrap()[&id].mounts, mounts);
    assert!(fixture.state.host_mounts.held_until_exit(&id).is_some());
    let (status, body) = resume(&fixture, &id).await;
    assert_eq!(status, StatusCode::OK, "a running VM resumes: {body}");
    stop(&fixture, &id).await;
}

#[tokio::test]
async fn each_refusal_reaches_the_resume_caller_with_its_status() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let id = create(&fixture, "mounted", Create::mounting(&mounts)).await.unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "mounted");
    let source = Path::new(&mounts[0].source);
    let refused = |status: StatusCode, part: &'static str| {
        let (fixture, id) = (&fixture, &id);
        async move {
            let (actual, body) = resume(fixture, id).await;
            assert_eq!(actual, status, "{body}");
            assert!(body["error"].as_str().unwrap().contains(part), "{body}");
            assert!(fixture.state.instances.lock().unwrap().is_empty());
        }
    };

    fixture.setting("\"forbidden\"");
    refused(StatusCode::FORBIDDEN, "forbid").await;
    fixture.setting("\"allowed\"");

    let other = prepared(
        &fixture,
        "another-vm",
        &[mount(&fixture.home.join("project"), "/workspace/o", false)],
    )
    .await;
    std::fs::create_dir(source.join("inner")).unwrap();
    let inner = [mount(&source.join("inner"), "/workspace/i", false)];
    let conflict = prepare(&fixture.state, "third-vm", &inner, LIMIT).await;
    assert_eq!(
        conflict.err().map(|refusal| refusal.0.status),
        Some(StatusCode::CONFLICT)
    );
    drop(other);

    std::fs::remove_dir_all(source).unwrap();
    refused(StatusCode::CONFLICT, "project").await;
    // A link where the folder was, then the folder moved away.
    std::os::unix::fs::symlink(fixture.folder("elsewhere"), source).unwrap();
    refused(StatusCode::CONFLICT, "project").await;
    std::fs::remove_file(source).unwrap();
    std::fs::create_dir(source).unwrap();
    std::fs::rename(source, fixture.home.join("moved")).unwrap();
    refused(StatusCode::CONFLICT, "project").await;

    std::fs::create_dir(source).unwrap();
    let _starting = prepared(&fixture, &id, &mounts).await;
    let (state, vm) = (fixture.state.clone(), id.clone());
    let waiting = tokio::spawn(async move {
        route_request(
            crate::build_service_router(state),
            Method::POST,
            &format!("/vms/{vm}/resume"),
            None,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!waiting.is_finished(), "a resume waits for the other start");
    fixture.state.lifecycle.begin_shutdown();
    let (status, body) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("restart"), "{body}");
}

fn fake_instance(fixture: &Fixture, id: &str, persistent: bool, mounts: &[HostMount]) {
    let session = fixture.directory.path().join(id);
    std::fs::create_dir_all(&session).unwrap();
    insert_fake_instance_with_session_dir(&fixture.state, id, 1, session);
    let mut instances = fixture.state.instances.lock().unwrap();
    let instance = instances.get_mut(id).unwrap();
    instance.persistent = persistent;
    instance.mounts = mounts.to_vec();
    instance.workdir = Some("/opt".into());
    drop(instances);
}

#[tokio::test]
async fn a_vm_with_mounted_folders_cannot_be_suspended() {
    let (_guards, fixture) = vms().await;
    fake_instance(&fixture, "kept", true, &one_mount(&fixture));
    let (status, body) = send(&fixture, Method::POST, "/vms/kept/pause", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "a VM with mounted host folders cannot be suspended");
}

#[tokio::test]
async fn saving_an_ephemeral_vm_copies_its_mounts() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    fake_instance(&fixture, "brief", false, &mounts);
    let (status, body) = send(
        &fixture,
        Method::POST,
        "/vms/brief/save",
        Some(json!({"name": "saved"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved = entry(&fixture, "saved");
    assert_eq!(
        (saved.mounts, saved.workdir.as_deref()),
        (mounts.to_vec(), Some("/opt"))
    );
}

#[tokio::test]
async fn a_fork_has_no_mounts_and_keeps_only_a_workdir_outside_them() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    for (source, workdir, kept, fork) in [
        ("inside", "/workspace/project/src", None, "fork-inside"),
        ("outside", "/opt/app", Some("/opt/app"), "fork-outside"),
    ] {
        let request = Create {
            workdir: Some(workdir.into()),
            ..Create::mounting(&mounts)
        };
        let id = create(&fixture, source, request).await.unwrap();
        stop(&fixture, &id).await;
        let (status, body) = send(
            &fixture,
            Method::POST,
            &format!("/vms/{id}/fork"),
            Some(json!({"name": fork})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let copy = entry(&fixture, fork);
        assert!(copy.mounts.is_empty());
        assert_eq!(copy.workdir.as_deref(), kept);
    }
}

/// Name, the request's mounts and workdir, whether it boots another image, and
/// the workdir the clone records.
type CloneCase<'a> = (&'static str, &'a [HostMount], Option<&'a str>, bool, Option<&'a str>);

#[tokio::test]
async fn a_clone_takes_the_requests_mounts_and_carries_the_workdir_by_the_rule() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let source = Create {
        workdir: Some("/workspace/project/src".into()),
        ..Create::mounting(&mounts)
    };
    let id = create(&fixture, "source", source).await.unwrap();
    stop(&fixture, &id).await;
    let replaced = [mount(&fixture.folder("other"), "/workspace/project", false)];
    let inherited = "/workspace/project/src";
    let cases: [CloneCase<'_>; 4] = [
        ("without", &[], None, false, None),
        ("replaced", &replaced, None, false, Some(inherited)),
        ("asked", &[], Some("/opt"), false, Some("/opt")),
        ("new-image", &replaced, None, true, None),
    ];
    for (name, wanted, asked, new_image, stored) in cases {
        let request = Create {
            workdir: asked.map(Into::into),
            from: Some(("source", new_image)),
            ..Create::mounting(wanted)
        };
        let id = create(&fixture, name, request).await.unwrap();
        let clone = entry(&fixture, name);
        assert_eq!(clone.mounts, wanted, "{name}");
        assert_eq!(clone.workdir.as_deref(), stored, "{name}");
        stop(&fixture, &id).await;
    }
}

/// A saved environment that clones a repository to `src/tool`.
async fn repository_environment(fixture: &Fixture) -> EnvironmentRevisionParent {
    let id = |n: u64| format!("00000000-0000-4000-8000-{n:012x}");
    let mut specification: Box<capsem_config::environment::EnvironmentSpecification> =
        Box::new(toml::from_str("name='tools'").unwrap());
    specification.image = Some(capsem_config::environment::EnvironmentImage {
        reference: "registry.example/app:1".into(),
        resolved_digest: format!("sha256:{}", "a".repeat(64)),
        resolved_version: None,
        update_policy: Default::default(),
        auto_update: None,
    });
    specification.repositories = vec![capsem_config::environment::EnvironmentRepository {
        url: "https://example.com/tool.git".into(),
        reference: "main".into(),
        resolved_commit: "0".repeat(40),
        destination: "src/tool".into(),
    }];
    let revision = capsem_logger::events::PreparedEnvironmentRevision {
        environment_id: id(1),
        revision_id: id(2),
        previous_revision_id: None,
        fork_parent: None,
        timestamp_unix_ms: 1,
        actor: "operator".into(),
        reason: "repository clash proof".into(),
        request_id: None,
        payload_event_id: format!("{:012x}", 2),
        specification,
    };
    fixture.state.environments.commit(revision, 10).wait().await.unwrap();
    EnvironmentRevisionParent {
        environment_id: id(1),
        revision_id: id(2),
    }
}

#[tokio::test]
async fn a_mount_over_a_repository_destination_is_refused_on_create_and_resume() {
    let (_guards, fixture) = vms().await;
    let environment = repository_environment(&fixture).await;
    let mounts = [mount(&fixture.folder("project"), "/workspace/src", false)];
    let request = Create {
        environment: Some(environment.clone()),
        ..Create::mounting(&mounts)
    };
    let error = create(&fixture, "created", request).await.unwrap_err();
    let refusal = error
        .downcast::<crate::lifecycle_readiness::SelectionRefusal>()
        .unwrap_or_else(|error| panic!("a typed refusal: {error:#}"));
    assert_eq!(refusal.0.status, StatusCode::CONFLICT);
    assert!(refusal.0.body.error.contains("src/tool"), "{refusal}");
    assert!(std::fs::read_dir(fixture.state.run_dir.join("persistent"))
        .map_or(true, |mut sessions| sessions.next().is_none()));

    let session = fixture.state.run_dir.join("persistent/stopped");
    std::fs::create_dir_all(&session).unwrap();
    let mut stopped = test_persistent_entry("stopped", session);
    stopped.environment = Some(environment);
    stopped.mounts = mounts.to_vec();
    let id = stopped.id.clone();
    fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .data
        .vms
        .insert("stopped".into(), stopped);
    let (status, body) = resume(&fixture, &id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("src/tool"), "{body}");
}

#[tokio::test]
async fn a_saved_environment_without_an_image_refuses_mounts() {
    let (_guards, fixture) = vms().await;
    let id = |n: u64| format!("00000000-0000-4000-8000-{n:012x}");
    let revision = capsem_logger::events::PreparedEnvironmentRevision {
        environment_id: id(7),
        revision_id: id(8),
        previous_revision_id: None,
        fork_parent: None,
        timestamp_unix_ms: 1,
        actor: "operator".into(),
        reason: "no image".into(),
        request_id: None,
        payload_event_id: format!("{:012x}", 8),
        specification: Box::new(toml::from_str("name='plain'").unwrap()),
    };
    fixture.state.environments.commit(revision, 10).wait().await.unwrap();
    let selected = capsem_api::environments::EnvironmentRevisionReference {
        environment_id: id(7),
        revision_id: id(8),
    };
    let mounts = one_mount(&fixture);
    crate::environment_launch::validate_selection(&fixture.state, &selected, false, &[])
        .await
        .unwrap();
    let error = crate::environment_launch::validate_selection(&fixture.state, &selected, false, &mounts)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(error.body.error.contains("image"), "{}", error.body.error);
}

fn mounted_request(mounts: &[HostMount], extra: Value) -> Value {
    let mut request = json!({"container": {"image": "alpine"}, "mounts": mounts});
    for (key, value) in extra.as_object().unwrap() {
        request[key] = value.clone();
    }
    request
}

fn managed() -> Value {
    json!({"request_id": "fc120782-2272-4b3d-a2e6-a26ee2f8ab61", "ownership_token": "af".repeat(32)})
}

#[tokio::test]
async fn a_refused_create_leaves_no_session_and_no_managed_ownership() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let secret = [mount(&fixture.folder(".ssh"), "/workspace/keys", true)];
    for (wanted, status) in [(&secret, StatusCode::BAD_REQUEST)] {
        let named = mounted_request(wanted, json!({"name": "refused"}));
        let (actual, body) = send(&fixture, Method::POST, "/vms/create", Some(named)).await;
        assert_eq!(actual, status, "{body}");
        let owned = mounted_request(wanted, json!({"managed": managed()}));
        let (actual, body) = send(&fixture, Method::POST, "/vms/create", Some(owned)).await;
        assert_eq!(actual, status, "{body}");
        assert_eq!(body["code"], "mount_refused", "{body}");
        assert!(!body["error"].as_str().unwrap().is_empty());
    }
    // A source without an image, then one whose record cannot be read.
    let session = fixture.directory.path().join("plain");
    std::fs::create_dir_all(&session).unwrap();
    let entry = test_persistent_entry("plain", session.clone());
    fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .data
        .vms
        .insert("plain".into(), entry);
    for status in [StatusCode::BAD_REQUEST, StatusCode::CONFLICT] {
        let request = json!({"from": "plain", "mounts": mounts, "managed": managed()});
        let (actual, body) = send(&fixture, Method::POST, "/vms/create", Some(request)).await;
        assert_eq!(
            (actual, body["code"].as_str()),
            (status, Some("mount_refused")),
            "{body}"
        );
        std::fs::write(session.join("container.json"), "not a record").unwrap();
    }
    let claim = "/vms/managed/fc120782-2272-4b3d-a2e6-a26ee2f8ab61/claim";
    let token = json!({"ownership_token": "af".repeat(32)});
    let (status, body) = send(&fixture, Method::POST, claim, Some(token)).await;
    assert_ne!(status, StatusCode::OK, "no managed session was created: {body}");
    assert!(fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .get("refused")
        .is_none());
    assert!(fixture.state.instances.lock().unwrap().is_empty());
    assert!(!fixture.state.run_dir.join("sessions").exists());
    assert!(!fixture.state.run_dir.join("persistent").exists());
}

pub(super) fn checked(mounts: &[HostMount]) -> CheckedMounts {
    CheckedMounts {
        mounts: mounts.to_vec(),
        warnings: vec!["a consequence".into()],
    }
}

#[tokio::test]
async fn a_retried_create_keeps_its_mounts_and_answers_with_the_warnings() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let mut marker = fixture.state.process_binary.clone().into_os_string();
    marker.push(".fail-once");
    std::fs::write(&marker, "").unwrap();
    let payload: ProvisionRequest = serde_json::from_value(json!({"name": "retried"})).unwrap();
    let response = crate::vm_files::provision_checked(fixture.state.clone(), payload, None, checked(&mounts))
        .await
        .unwrap_or_else(|error| panic!("{}", error.body.error))
        .0;
    assert!(!Path::new(&marker).exists(), "the first attempt ran and failed");
    assert_eq!(response.warnings, ["a consequence"]);
    assert_eq!(entry(&fixture, "retried").mounts, mounts);
    assert_eq!(fixture.state.instances.lock().unwrap()[&response.id].mounts, mounts);
    stop(&fixture, &response.id).await;
}

#[tokio::test]
async fn a_managed_session_starts_with_its_mounts() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    // A clone of a stopped session brings an image workload's shape without
    // pulling an image.
    let id = create(&fixture, "source", Create::mounting(&[])).await.unwrap();
    stop(&fixture, &id).await;
    let payload: ProvisionRequest =
        serde_json::from_value(json!({"managed": managed(), "from": "source", "mounts": mounts})).unwrap();
    let created = crate::managed_routes::create_checked(fixture.state.clone(), payload, vec!["a consequence".into()]);
    let response = match created.await {
        Ok(response) => response.0,
        Err(error) => {
            let body = axum::body::to_bytes(error.into_response().into_body(), usize::MAX).await;
            panic!("{}", String::from_utf8_lossy(&body.unwrap()))
        }
    };
    assert_eq!(response.warnings, ["a consequence"]);
    assert_eq!(fixture.state.instances.lock().unwrap()[&response.id].mounts, mounts);
    assert!(fixture.state.host_mounts.held_until_exit(&response.id).is_some());
}

pub(super) fn beside_the_stand_in(fixture: &Fixture, suffix: &str) -> std::path::PathBuf {
    let mut path = fixture.state.process_binary.clone().into_os_string();
    path.push(suffix);
    path.into()
}

/// The values of `flag` the last VM process was started with.
fn arguments_of(fixture: &Fixture, flag: &str) -> Vec<String> {
    let arguments = std::fs::read_to_string(beside_the_stand_in(fixture, ".args")).unwrap();
    let mut lines = arguments.lines();
    let mut values = Vec::new();
    while let Some(line) = lines.next() {
        if line == flag {
            values.extend(lines.next().map(String::from));
        }
    }
    values
}

/// Every VM process shares the folders it was given: its arguments name them,
/// and its broker changes modes in them.
#[tokio::test]
async fn a_created_and_a_resumed_vm_process_gets_its_folders() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let source = Path::new(&mounts[0].source);
    let tool = source.join("tool");
    std::fs::write(&tool, b"tool").unwrap();
    let folder = std::fs::metadata(source).unwrap();
    let expected = format!("0:rw:{}:{}:{}", folder.dev(), folder.ino(), source.display());
    let frame = capsem_proto::upstream_grant::encode_upstream_grant_request(
        &capsem_proto::upstream_grant::UpstreamGrantRequest::SetGuestMode {
            request_id: 1,
            relative_path: b"tool".to_vec(),
            mode: 0o4751,
            share: 1,
        },
    )
    .unwrap();
    std::fs::write(beside_the_stand_in(&fixture, ".frame"), frame).unwrap();

    let mut request = Create::mounting(&mounts);
    request.workdir = Some(mounts[0].target.clone());
    let target = format!("0:{}", mounts[0].target);
    let id = create(&fixture, "mounted", request).await.unwrap();
    for start in ["create", "resume"] {
        tokio::time::timeout(LIMIT, async {
            while std::fs::metadata(&tool).unwrap().permissions().mode() & 0o7777 != 0o751 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{start}: the broker did not change the mounted folder"));
        assert_eq!(
            arguments_of(&fixture, "--mount"),
            std::slice::from_ref(&expected),
            "{start}"
        );
        assert_eq!(
            arguments_of(&fixture, "--mount-target"),
            std::slice::from_ref(&target),
            "{start}"
        );
        assert_eq!(
            arguments_of(&fixture, "--workdir"),
            std::slice::from_ref(&mounts[0].target),
            "{start}"
        );
        stop(&fixture, &id).await;
        if start == "create" {
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(beside_the_stand_in(&fixture, ".args")).unwrap();
            resumable(&fixture, "mounted");
            let (status, body) = resume(&fixture, &id).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
}

fn controls(fixture: &Fixture, name: &str) -> std::path::PathBuf {
    capsem_core::session::image_share_path(&entry(fixture, name).session_dir).join("options.json")
}

/// The copy has only its own mounts; the source's controls are not reached.
#[tokio::test]
async fn a_vm_created_from_another_stages_only_its_own_mounts() {
    let (_guards, fixture) = vms().await;
    let old = one_mount(&fixture);
    let id = create(
        &fixture,
        "source",
        Create {
            workdir: Some("/workspace/project".into()),
            ..Create::mounting(&old)
        },
    )
    .await
    .unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "source");
    let source = entry(&fixture, "source").session_dir;
    let original = br#"{"env":{},"mounts":[{"index":0,"target":"/workspace/project","read_only":false}],"workdir":"/workspace/project"}"#;
    capsem_core::session::publish_launch_control(&source, "options.json", original).unwrap();

    let new = [mount(&fixture.folder("reference"), "/opt/reference", true)];
    create(
        &fixture,
        "copy",
        Create {
            from: Some(("source", false)),
            ..Create::mounting(&new)
        },
    )
    .await
    .unwrap();
    assert_eq!(entry(&fixture, "copy").workdir, None);
    let options: Value = serde_json::from_slice(&std::fs::read(controls(&fixture, "copy")).unwrap()).unwrap();
    assert_eq!(
        options,
        json!({"env": {}, "mounts": [{"index": 0, "target": "/opt/reference", "read_only": true}]})
    );
    assert_eq!(std::fs::read(controls(&fixture, "source")).unwrap(), original);
}

/// A source without an image has no controls to rewrite. The new image, staged
/// later, takes the mounts from the running VM.
#[tokio::test]
async fn a_new_image_over_a_source_without_one_records_the_new_mount_and_writes_no_controls() {
    let (_guards, fixture) = vms().await;
    let id = create(&fixture, "plain", Create::mounting(&[])).await.unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "plain");
    let new = one_mount(&fixture);
    let copy = create(
        &fixture,
        "with-image",
        Create {
            from: Some(("plain", true)),
            workdir: Some("/workspace/project".into()),
            ..Create::mounting(&new)
        },
    )
    .await
    .unwrap();
    assert_eq!(fixture.state.instances.lock().unwrap()[&copy].mounts, new);
    let saved = entry(&fixture, "with-image");
    assert_eq!(
        (saved.mounts, saved.workdir.as_deref()),
        (new.to_vec(), Some("/workspace/project"))
    );
    assert!(!controls(&fixture, "with-image").exists());
}

#[tokio::test]
async fn a_create_from_whose_controls_cannot_be_rewritten_leaves_nothing() {
    let (_guards, fixture) = vms().await;
    let id = create(&fixture, "plain", Create::mounting(&[])).await.unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "plain");
    let source = entry(&fixture, "plain").session_dir;
    capsem_core::session::publish_launch_control(&source, "options.json", b"not json").unwrap();
    let sessions = fixture.state.run_dir.join("persistent");
    let before = std::fs::read_dir(&sessions).unwrap().count();

    let error = create(
        &fixture,
        "broken",
        Create {
            from: Some(("plain", false)),
            ..Create::mounting(&one_mount(&fixture))
        },
    )
    .await
    .unwrap_err();

    assert!(format!("{error:#}").contains("mounts"), "{error:#}");
    assert!(fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .get("broken")
        .is_none());
    assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), before);
}
