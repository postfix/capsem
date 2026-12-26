//! The service's use of the rules: request checks, `prepare` and the
//! repository rule.

use crate::host_mounts::{
    changed_source, check_mounts, check_request, prepare, refuse_repositories, run_detached, Prepared, PreparedMounts,
};
use crate::tests::{
    insert_fake_instance_with_session_dir, install_empty_settings_env, test_persistent_entry, test_state,
    SETTINGS_ENV_LOCK,
};
use crate::ServiceState;
use axum::http::StatusCode;
use capsem_api::{HostMount, ProvisionRequest};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

/// What the process shares between tests, held for the whole of one.
pub(super) struct Guards {
    _env: crate::tests::SettingsEnvGuard,
    _settings_directory: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

pub(super) struct Fixture {
    pub(super) state: Arc<ServiceState>,
    pub(super) home: PathBuf,
    settings: PathBuf,
    pub(super) directory: tempfile::TempDir,
}

pub(super) async fn fixture() -> (Guards, Fixture) {
    fixture_with(|_, _| {}).await
}

/// The fixture with the state adjusted before it is shared.
pub(super) async fn fixture_with(adjust: impl FnOnce(&mut ServiceState, &Path)) -> (Guards, Fixture) {
    let settings_directory = tempfile::tempdir().unwrap();
    let settings = settings_directory.path().join("settings.toml");
    // In this order: the lock is taken before the environment changes.
    let guards = Guards {
        _lock: SETTINGS_ENV_LOCK.lock().await,
        _env: install_empty_settings_env(&settings_directory).0,
        _settings_directory: settings_directory,
    };
    let directory = tempfile::tempdir().unwrap();
    let mut state = test_state(directory.path().join("run"), directory.path().join("assets"), None);
    adjust(&mut state, directory.path());
    let state = Arc::new(state);
    let home = directory.path().canonicalize().unwrap().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let fixture = Fixture {
        state,
        home,
        settings,
        directory,
    };
    (guards, fixture)
}

impl Fixture {
    pub(super) fn folder(&self, name: &str) -> PathBuf {
        let path = self.home.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    pub(super) fn setting(&self, value: &str) {
        std::fs::write(
            &self.settings,
            format!("[settings]\n\"vm.mounts.access\" = {{ value = {value}, modified = \"2026-01-01T00:00:00Z\" }}\n"),
        )
        .unwrap();
    }

    fn break_settings(&self) {
        std::fs::write(&self.settings, "broken = [").unwrap();
    }
}

pub(super) fn mount(source: &Path, target: &str, read_only: bool) -> HostMount {
    HostMount {
        source: source.to_str().unwrap().into(),
        target: target.into(),
        read_only,
    }
}

fn request(mounts: &[HostMount]) -> ProvisionRequest {
    serde_json::from_value(json!({"container": {"image": "alpine"}, "mounts": mounts})).unwrap()
}

async fn status_of(fixture: &Fixture, request: &ProvisionRequest) -> (StatusCode, String) {
    let error = check_mounts(&fixture.state, request)
        .await
        .expect_err("the request must be refused");
    (error.status, error.body.error)
}

#[tokio::test]
async fn a_request_without_mounts_reads_no_settings() {
    let (_guards, fixture) = fixture().await;
    fixture.break_settings();
    let checked = check_request(&fixture.state, &request(&[])).await.unwrap();
    assert!(checked.mounts.is_empty() && checked.warnings.is_empty());
    let prepared = prepare(&fixture.state, "vm", &[], Duration::ZERO).await;
    assert!(matches!(prepared, Ok(Prepared::Mounts(mounts)) if mounts.mounts().is_empty()));
}

#[tokio::test]
async fn an_accepted_request_has_canonical_sources_and_warnings() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let agent = fixture.folder(".claude");
    let link = fixture.home.join("link");
    std::os::unix::fs::symlink(&project, &link).unwrap();
    let wanted = request(&[
        mount(&link, "/workspace/project", false),
        mount(&agent, "/workspace/claude", false),
    ]);
    let checked = check_mounts(&fixture.state, &wanted).await.unwrap();
    assert_eq!(checked.mounts[0].source, project.to_str().unwrap());
    assert_eq!(checked.mounts[1].source, agent.to_str().unwrap());
    assert_eq!(checked.warnings.len(), 1);
    assert!(checked.warnings[0].starts_with(agent.to_str().unwrap()));

    let accepted = check_request(&fixture.state, &wanted).await;
    if cfg!(target_os = "linux") {
        assert_eq!(accepted.unwrap().mounts, checked.mounts);
    } else {
        // Only the Linux VM process can share a folder.
        assert_eq!(accepted.unwrap_err().status, StatusCode::NOT_IMPLEMENTED);
    }
}

#[tokio::test]
async fn a_prepared_start_hands_over_the_folders_it_checked() {
    use std::os::unix::fs::MetadataExt as _;
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("a:b/pro ject \u{fc}");
    let data = fixture.folder("data");
    let wanted = [
        mount(&project, "/workspace/project", false),
        mount(&data, "/workspace/data", true),
    ];
    let Ok(Prepared::Mounts(prepared)) = prepare(&fixture.state, "vm", &wanted, LIMIT).await else {
        panic!("the folders must be prepared");
    };
    let identity = |path: &Path| {
        let metadata = std::fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let (first, second) = (identity(&project), identity(&data));
    let value = |index: u8, mode: &str, (dev, ino): (u64, u64), path: &Path| {
        format!("{index}:{mode}:{dev}:{ino}:{}", path.display())
    };
    assert_eq!(
        prepared.process_args(),
        [
            "--mount".to_string(),
            value(0, "rw", first, &project),
            "--mount-target".to_string(),
            format!("0:{}", prepared.mounts()[0].target),
            "--mount".to_string(),
            value(1, "ro", second, &data),
            "--mount-target".to_string(),
            format!("1:{}", prepared.mounts()[1].target),
        ]
    );

    // The broker's descriptors are those of the check, not a second look.
    std::fs::rename(&project, fixture.home.join("moved")).unwrap();
    std::os::unix::fs::symlink(&data, &project).unwrap();
    let shares: Vec<_> = prepared
        .metadata_shares()
        .unwrap()
        .iter()
        .map(|share| {
            let metadata = share.root.metadata().unwrap();
            ((metadata.dev(), metadata.ino()), share.read_only)
        })
        .collect();
    assert_eq!(shares, [(first, false), (second, true)]);
}

#[test]
fn a_changed_folder_is_named_only_for_the_start_that_reported_it() {
    let session = tempfile::tempdir().unwrap();
    let log = |text: &str| std::fs::write(session.path().join("process.log"), text).unwrap();
    let (this, earlier) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
    let mounts = [
        mount(Path::new("/host/first"), "/workspace/first", false),
        mount(Path::new("/host/second"), "/workspace/second", false),
    ];
    let named = |lines| changed_source(session.path(), this, &mounts, lines);
    assert_eq!(named(20), None, "there is no log");

    let line = capsem_proto::host_mounts::identity_error(this, 1);
    log(&format!("starting\nError: {line}\n\nCaused by:\n    missing\n"));
    assert_eq!(named(20).as_deref(), Some("/host/second"));
    assert_eq!(named(1), None, "only the last lines are searched");

    let old = capsem_proto::host_mounts::identity_error(earlier, 0);
    log(&format!("Error: {old}\nstarting again\nthread 'main' panicked\n"));
    assert_eq!(named(20), None, "an earlier start's line is not this start's");

    log(&format!(
        "Error: {}\n",
        capsem_proto::host_mounts::identity_error(this, 3)
    ));
    assert_eq!(named(20), None, "no such mount");
}

#[tokio::test]
async fn a_malformed_mount_a_refused_source_and_a_missing_image_are_400() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let secret = fixture.folder(".ssh");
    let good = mount(&project, "/workspace/project", false);
    for (bad, part) in [
        (
            HostMount {
                source: "relative".into(),
                ..good.clone()
            },
            "source",
        ),
        (mount(&project, "/etc", false), "/etc"),
        (mount(&fixture.home.join("gone"), "/workspace/gone", false), "gone"),
        (mount(&secret, "/workspace/keys", true), "secret folder"),
    ] {
        let wanted = request(std::slice::from_ref(&bad));
        let (status, error) = status_of(&fixture, &wanted).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert!(error.contains(part), "{error}");
        assert_eq!(check_request(&fixture.state, &wanted).await.unwrap_err().status, status);
    }
    let mut without_image = request(std::slice::from_ref(&good));
    without_image.container = None;
    let (status, error) = status_of(&fixture, &without_image).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error.contains("image"), "{error}");
}

#[tokio::test]
async fn sources_of_one_request_that_overlap_are_refused_when_one_is_writable() {
    let (_guards, fixture) = fixture().await;
    let outer = fixture.folder("outer");
    let inner = fixture.folder("outer/inner");
    for (first, second) in [(&outer, &inner), (&inner, &outer), (&outer, &outer)] {
        let wanted = request(&[
            mount(first, "/workspace/one", true),
            mount(second, "/workspace/two", false),
        ]);
        let (status, error) = status_of(&fixture, &wanted).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error.contains("overlap"), "{error}");
    }
    let shared = request(&[
        mount(&outer, "/workspace/one", true),
        mount(&inner, "/workspace/two", true),
    ]);
    let read_only = HostMount {
        read_only: true,
        ..shared.mounts[0].clone()
    };
    let read_only = request(&[
        read_only.clone(),
        HostMount {
            read_only: true,
            ..shared.mounts[1].clone()
        },
    ]);
    check_mounts(&fixture.state, &read_only).await.unwrap();
}

#[tokio::test]
async fn the_setting_refuses_with_403_and_unreadable_settings_with_503_on_create_and_start() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let writable = mount(&project, "/workspace/project", false);
    let read_only = mount(&project, "/workspace/project", true);
    let cases: [(Option<&str>, &HostMount, Option<StatusCode>); 4] = [
        (Some("\"forbidden\""), &read_only, Some(StatusCode::FORBIDDEN)),
        (Some("\"read_only\""), &writable, Some(StatusCode::FORBIDDEN)),
        (Some("\"read_only\""), &read_only, None),
        (None, &read_only, Some(StatusCode::SERVICE_UNAVAILABLE)),
    ];
    for (value, wanted, refusal) in cases {
        match value {
            Some(value) => fixture.setting(value),
            None => fixture.break_settings(),
        }
        let created = check_mounts(&fixture.state, &request(std::slice::from_ref(wanted))).await;
        assert_eq!(created.err().map(|error| error.status), refusal, "create {value:?}");
        let started = prepare(&fixture.state, "vm", std::slice::from_ref(wanted), LIMIT).await;
        assert_eq!(started.err().map(|error| error.0.status), refusal, "start {value:?}");
    }
}

#[tokio::test]
async fn the_image_of_a_from_source_comes_from_its_record() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let session = fixture.state.run_dir.join("persistent/source");
    std::fs::create_dir_all(&session).unwrap();
    let entry = test_persistent_entry("source", session.clone());
    fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .data
        .vms
        .insert(entry.name.clone(), entry);
    let from = |source: &str| {
        let mut wanted = request(&[mount(&project, "/workspace/project", false)]);
        wanted.container = None;
        wanted.from = Some(source.into());
        wanted
    };
    let (status, error) = status_of(&fixture, &from("source")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(error.contains("image"), "{error}");

    std::fs::write(session.join("container.json"), "not a record").unwrap();
    let (status, error) = status_of(&fixture, &from("source")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");

    let (status, _) = status_of(&fixture, &from("no-such-session")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn reserve(fixture: &Fixture, vm: &str, source: &Path, read_only: bool) -> PreparedMounts {
    match prepare(
        &fixture.state,
        vm,
        &[mount(source, "/workspace/shared", read_only)],
        LIMIT,
    )
    .await
    {
        Ok(Prepared::Mounts(mounts)) => mounts,
        Ok(Prepared::AlreadyRunning) => panic!("{vm} is not running"),
        Err(refusal) => panic!("{refusal}"),
    }
}

async fn refusal(fixture: &Fixture, vm: &str, source: &Path, limit: Duration) -> (StatusCode, String) {
    let wanted = [mount(source, "/workspace/shared", false)];
    match prepare(&fixture.state, vm, &wanted, limit).await {
        Err(refusal) => (refusal.0.status, refusal.0.body.error),
        Ok(_) => panic!("{vm} must be refused"),
    }
}

#[tokio::test]
async fn a_start_reserves_its_folders_against_other_vms_until_dropped() {
    let (_guards, fixture) = fixture().await;
    let outer = fixture.folder("outer");
    let inner = fixture.folder("outer/inner");
    for (held, wanted) in [(&outer, &inner), (&inner, &outer)] {
        let holder = reserve(&fixture, "first", held, false).await;
        let (status, error) = refusal(&fixture, "second", wanted, LIMIT).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.contains(wanted.to_str().unwrap()), "{error}");
        drop(holder);
        reserve(&fixture, "second", wanted, false).await;
    }
    let _first = reserve(&fixture, "first", &outer, false).await;
    let _same_folder = reserve(&fixture, "second", &outer, false).await;
}

#[tokio::test]
async fn a_stored_source_that_is_gone_or_now_a_link_is_409() {
    let (_guards, fixture) = fixture().await;
    let elsewhere = fixture.folder("elsewhere");
    let moved = fixture.home.join("moved");
    let (status, error) = refusal(&fixture, "vm", &moved, LIMIT).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(error.contains(moved.to_str().unwrap()), "{error}");
    std::os::unix::fs::symlink(&elsewhere, &moved).unwrap();
    let (status, error) = refusal(&fixture, "vm", &moved, LIMIT).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(error.contains(moved.to_str().unwrap()), "{error}");
}

#[tokio::test]
async fn a_start_of_a_running_vm_says_so() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    insert_fake_instance_with_session_dir(&fixture.state, "vm", 1, fixture.directory.path().join("session"));
    let wanted = [mount(&project, "/workspace/project", false)];
    let prepared = prepare(&fixture.state, "vm", &wanted, LIMIT).await;
    assert!(matches!(prepared, Ok(Prepared::AlreadyRunning)));
}

#[tokio::test]
async fn a_second_start_waits_for_the_first_without_a_limit() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let first = reserve(&fixture, "vm", &project, false).await;
    let state = Arc::clone(&fixture.state);
    let wanted = [mount(&project, "/workspace/project", false)];
    let second = tokio::spawn(async move { prepare(&state, "vm", &wanted, Duration::from_secs(1)).await.is_ok() });
    // Longer than the second start's limit: only a counted wait ends here.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!second.is_finished());
    drop(first);
    assert!(second.await.unwrap());
}

#[tokio::test]
async fn an_earlier_process_is_waited_for_within_the_limit() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let mut earlier = reserve(&fixture, "vm", &project, false).await;
    earlier.hand_over();
    earlier.registered();
    let (status, error) = refusal(&fixture, "vm", &project, Duration::from_millis(300)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(error.contains(project.to_str().unwrap()), "{error}");

    let state = Arc::clone(&fixture.state);
    let wanted = [mount(&project, "/workspace/project", false)];
    let next = tokio::spawn(async move { prepare(&state, "vm", &wanted, LIMIT).await.is_ok() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!next.is_finished());
    earlier.release();
    assert!(next.await.unwrap());
}

#[tokio::test]
async fn an_unwaited_process_keeps_its_folders_until_the_service_restarts() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let mut earlier = reserve(&fixture, "vm", &project, false).await;
    earlier.hand_over();
    drop(earlier);
    let inner = fixture.folder("project/inner");
    for (vm, source) in [("vm", &project), ("other", &inner)] {
        let (status, error) = refusal(&fixture, vm, source, LIMIT).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.contains("restart the service"), "{error}");
    }
}

#[tokio::test]
async fn the_end_of_the_service_ends_a_wait() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let _first = reserve(&fixture, "vm", &project, false).await;
    let state = Arc::clone(&fixture.state);
    let wanted = [mount(&project, "/workspace/project", false)];
    let second = tokio::spawn(async move { prepare(&state, "vm", &wanted, LIMIT).await.err() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    fixture.state.lifecycle.begin_shutdown();
    let refusal = second.await.unwrap().expect("refused");
    assert_eq!(refusal.0.status, StatusCode::CONFLICT);
    assert!(refusal.0.body.error.contains("restart"), "{refusal}");
}

/// Occupy the one thread of `source` until the returned sender is used.
async fn hang(source: &Path) -> mpsc::Sender<()> {
    let (release, released) = mpsc::channel::<()>();
    let hung = run_detached(source.to_str().unwrap(), Duration::from_millis(1), move || {
        let _ = released.recv();
    })
    .await;
    assert!(hung.is_none());
    release
}

#[tokio::test]
async fn a_folder_that_does_not_answer_is_409_and_does_not_hold_up_the_service_end() {
    let (_guards, fixture) = fixture().await;
    let project = fixture.folder("project");
    let release = hang(&project).await;
    let (status, error) = refusal(&fixture, "vm", &project, Duration::from_millis(300)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(error.contains(project.to_str().unwrap()), "{error}");
    let other = fixture.folder("other");
    reserve(&fixture, "other-vm", &other, false).await;

    let state = Arc::clone(&fixture.state);
    let wanted = [mount(&project, "/workspace/project", false)];
    let waiting = tokio::spawn(async move { prepare(&state, "vm", &wanted, LIMIT).await.err() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    fixture.state.lifecycle.begin_shutdown();
    let ended = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    let refusal = ended
        .expect("the end of the service must not wait for the folder")
        .unwrap();
    assert!(refusal.expect("refused").0.body.error.contains("restart"));
    release.send(()).unwrap();
}

#[test]
fn a_target_that_meets_a_repository_destination_is_refused() {
    let repository = |destination: &str| capsem_config::environment::EnvironmentRepository {
        url: "https://example.com/r.git".into(),
        reference: "main".into(),
        resolved_commit: "0".repeat(40),
        destination: destination.into(),
    };
    let repositories = [repository("src/Tool")];
    let at = |target: &str| mount(Path::new("/host"), target, false);
    for target in [
        "/workspace/src/Tool",
        "/workspace/src",
        "/workspace/src/tool/sub",
        "/home/SRC/tool",
    ] {
        let error = refuse_repositories(&[at(target)], &repositories).unwrap_err().0;
        assert_eq!(error.status, StatusCode::CONFLICT, "{target}");
        assert!(error.body.error.contains(target) && error.body.error.contains("src/Tool"));
    }
    for target in ["/workspace/src2", "/workspace/other", "/data/src/tool", "/tmp/src/Tool"] {
        refuse_repositories(&[at(target)], &repositories).unwrap();
    }
}
