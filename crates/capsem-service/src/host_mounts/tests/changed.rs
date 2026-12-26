//! A VM process that finds a mounted folder changed: the start answers 409 with
//! the path, and the VM is not treated as broken.

use super::service::{mount, Fixture};
use super::vms::*;
use axum::http::{Method, StatusCode};
use capsem_api::{HostMount, ProvisionRequest};
use serde_json::json;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

fn break_the_folder(fixture: &Fixture, after_seconds: &str) {
    std::fs::write(beside_the_stand_in(fixture, ".changed"), after_seconds).unwrap();
}

fn repair_the_folder(fixture: &Fixture) {
    std::fs::remove_file(beside_the_stand_in(fixture, ".changed")).unwrap();
}

async fn provision(
    fixture: &Fixture,
    request: serde_json::Value,
    mounts: &[HostMount],
) -> Result<String, (StatusCode, String)> {
    let payload: ProvisionRequest = serde_json::from_value(request).unwrap();
    let state = fixture.state.clone();
    tokio::time::timeout(
        LIMIT,
        crate::vm_files::provision_checked(state, payload, None, checked(mounts)),
    )
    .await
    .expect("a create ends")
    .map(|response| response.0.id)
    .map_err(|error| (error.status, error.body.error))
}

async fn released(fixture: &Fixture, id: &str) {
    tokio::time::timeout(LIMIT, async {
        while fixture.state.host_mounts.held_until_exit(id).is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the exit releases the folders");
}

#[tokio::test]
async fn a_create_with_a_changed_folder_is_409_and_leaves_the_name_free() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    break_the_folder(&fixture, "0");
    for request in [json!({}), json!({"name": "wanted"})] {
        let (status, error) = provision(&fixture, request.clone(), &mounts).await.unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT, "{request}: {error}");
        assert!(error.contains(&mounts[0].source), "{request}: {error}");
        assert!(fixture.state.instances.lock().unwrap().is_empty(), "{request}");
        assert!(fixture
            .state
            .persistent_registry
            .lock()
            .unwrap()
            .get("wanted")
            .is_none());
        let kept = std::fs::read_dir(fixture.state.run_dir.join("persistent")).map_or(0, |sessions| sessions.count());
        assert_eq!(kept, 0, "{request}");
    }
    repair_the_folder(&fixture);
    let id = provision(&fixture, json!({"name": "wanted"}), &mounts).await.unwrap();
    stop(&fixture, &id).await;
}

#[tokio::test]
async fn a_discard_does_not_block_a_resume_that_waits_for_the_vz_lock() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let stopped = create(&fixture, "stopped", Create::mounting(&[])).await.unwrap();
    stop(&fixture, &stopped).await;
    resumable(&fixture, "stopped");

    // The create holds the VZ lock shared until its VM process ends, a second
    // from now and far within a mounted create's wait; the resume queues for
    // the lock exclusively meanwhile.
    break_the_folder(&fixture, "1");
    let failing = beside_the_stand_in(&fixture, ".failing");
    let creating = provision(&fixture, json!({"name": "wanted"}), &mounts);
    let resuming = async {
        tokio::time::timeout(LIMIT, async {
            while !failing.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the create starts its VM process");
        repair_the_folder(&fixture);
        tokio::time::timeout(LIMIT, resume(&fixture, &stopped))
            .await
            .expect("the resume ends")
    };
    let (created, (status, body)) = tokio::join!(creating, resuming);
    assert_eq!(created.map_err(|refusal| refusal.0), Err(StatusCode::CONFLICT));
    assert_eq!(status, StatusCode::OK, "{body}");
    stop(&fixture, &stopped).await;
}

#[tokio::test]
async fn a_resume_with_a_changed_folder_is_409_and_the_vm_can_be_resumed_later() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let id = create(&fixture, "mounted", Create::mounting(&mounts)).await.unwrap();
    stop(&fixture, &id).await;
    resumable(&fixture, "mounted");
    // At once, and after the service has started to wait for readiness.
    for after in ["0", "1"] {
        break_the_folder(&fixture, after);
        let (status, body) = tokio::time::timeout(LIMIT, resume(&fixture, &id))
            .await
            .expect("a resume ends");
        assert_eq!(status, StatusCode::CONFLICT, "{after}: {body}");
        assert!(body["error"].as_str().unwrap().contains(&mounts[0].source), "{body}");
        released(&fixture, &id).await;
        // A fatal line of an older boot must not make this start's failure one.
        let session = entry(&fixture, "mounted").session_dir;
        std::fs::write(session.join("serial.log"), "Kernel panic - not syncing\n").unwrap();
        fixture
            .state
            .last_defunct_reconcile_ms
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = send(&fixture, Method::GET, &format!("/vms/{id}/status"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["can_resume"], true, "{body}");
        assert!(!entry(&fixture, "mounted").defunct, "{after}");
    }

    repair_the_folder(&fixture);
    let (status, body) = resume(&fixture, &id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    stop(&fixture, &id).await;
}

#[tokio::test]
async fn the_log_of_a_failed_create_is_read_where_the_session_is() {
    let (_guards, fixture) = vms().await;
    let generation = uuid::Uuid::from_u128(7);
    let mounts = [mount(std::path::Path::new("/host/folder"), "/workspace/folder", false)];
    let line = capsem_proto::host_mounts::identity_error(generation, 0);
    let run = fixture.state.run_dir.clone();
    // A temporary VM before and after the reaper renamed its session, and a
    // named VM.
    for (id, directory, persistent) in [
        ("running", "sessions/running", false),
        ("copied", "sessions/copied-failed-20260101", false),
        ("named", "persistent/named", true),
    ] {
        let directory = run.join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("process.log"), format!("Error: {line}\n")).unwrap();
        let named = crate::vm_files::changed_source_of_create(
            fixture.state.clone(),
            id.into(),
            persistent,
            generation,
            mounts.to_vec(),
        )
        .await;
        assert_eq!(named.as_deref(), Some("/host/folder"), "{id}");
        let other = crate::vm_files::changed_source_of_create(
            fixture.state.clone(),
            id.into(),
            persistent,
            uuid::Uuid::from_u128(8),
            mounts.to_vec(),
        )
        .await;
        assert_eq!(other, None, "{id}");
    }
}

/// The folder is found changed only after the wait an unmounted create has.
#[tokio::test]
async fn a_mounted_create_that_fails_late_is_still_409() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    break_the_folder(&fixture, "1.5");
    let (status, error) = provision(&fixture, json!({"name": "wanted"}), &mounts)
        .await
        .unwrap_err();
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert!(error.contains(&mounts[0].source), "{error}");
    assert!(fixture
        .state
        .persistent_registry
        .lock()
        .unwrap()
        .get("wanted")
        .is_none());
}

#[tokio::test]
async fn a_healthy_mounted_create_returns_at_the_launch() {
    let (_guards, fixture) = vms().await;
    let mounts = one_mount(&fixture);
    let started = std::time::Instant::now();
    let id = provision(&fixture, json!({"name": "wanted"}), &mounts).await.unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(8), "waited out the limit: {took:?}");
    stop(&fixture, &id).await;
}

#[tokio::test]
async fn a_create_without_mounts_still_waits_no_longer_than_before() {
    let (_guards, fixture) = vms().await;
    break_the_folder(&fixture, "3");
    let started = std::time::Instant::now();
    // The stand-in neither launches nor ends within the wait.
    let id = provision(&fixture, json!({"name": "wanted"}), &[]).await.unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    tokio::time::timeout(LIMIT, async {
        while fixture.state.instances.lock().unwrap().contains_key(&id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stand-in ends");
}
