use super::*;
use std::time::Duration;

#[tokio::test]
async fn snapshot_replies_require_the_exact_operation_and_phase() {
    let jobs = Arc::new(JobStore::new());
    let (host, mut guest) = crate::guest_control::channel(4);
    let pending = {
        let jobs = Arc::clone(&jobs);
        tokio::spawn(async move { snapshot_transition(&host, &jobs, Duration::from_secs(1), false).await })
    };
    let HostToGuest::SnapshotTransition { id, frozen: false } = guest.recv().await.unwrap() else {
        panic!("wrong request")
    };
    jobs.finish_snapshot_transition(id - 1, false, None);
    jobs.finish_snapshot_transition(id, true, None);
    jobs.finish_snapshot_transition(id, false, None);
    pending.await.unwrap().unwrap();
}

#[tokio::test]
async fn snapshot_timeout_and_cancellation_release_waiters_and_reject_late_replies() {
    let jobs = Arc::new(JobStore::new());
    let (host, mut guest) = crate::guest_control::channel(4);
    let first = snapshot_transition(&host, &jobs, Duration::from_millis(10), true).await;
    assert!(first.unwrap_err().to_string().contains("timed out"));
    let HostToGuest::SnapshotTransition { id: old, .. } = guest.recv().await.unwrap() else {
        panic!("wrong request")
    };
    let second = {
        let jobs = Arc::clone(&jobs);
        let host = host.clone();
        tokio::spawn(async move { snapshot_transition(&host, &jobs, Duration::from_secs(1), false).await })
    };
    let HostToGuest::SnapshotTransition { id, .. } = guest.recv().await.unwrap() else {
        panic!("wrong request")
    };
    assert_ne!(id, old);
    jobs.finish_snapshot_transition(old, true, None);
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    let third = {
        let jobs = Arc::clone(&jobs);
        tokio::spawn(async move { snapshot_transition(&host, &jobs, Duration::from_secs(1), false).await })
    };
    let HostToGuest::SnapshotTransition { id: latest, .. } = guest.recv().await.unwrap() else {
        panic!("wrong request")
    };
    jobs.finish_snapshot_transition(id, false, None);
    jobs.finish_snapshot_transition(latest, false, Some("ext4 still frozen".into()));
    assert!(third
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("ext4 still frozen"));
}

#[tokio::test]
async fn snapshot_ack_deadline_includes_a_full_control_queue() {
    let jobs = Arc::new(JobStore::new());
    let (host, _guest) = crate::guest_control::channel(1);
    host.send(HostToGuest::Shutdown).await.unwrap();
    assert!(snapshot_transition(&host, &jobs, Duration::from_millis(10), false)
        .await
        .is_err());
    assert!(jobs.snapshot_transition.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_lost_snapshot_request_is_sent_again() {
    let jobs = Arc::new(JobStore::new());
    let (host, mut guest) = crate::guest_control::channel(4);
    let pending = {
        let jobs = Arc::clone(&jobs);
        tokio::spawn(async move { snapshot_transition(&host, &jobs, Duration::from_secs(5), true).await })
    };
    let HostToGuest::SnapshotTransition { id: lost, .. } = guest.recv().await.unwrap() else {
        panic!("wrong request")
    };
    let resent = tokio::time::timeout(Duration::from_secs(2), guest.recv()).await;
    let Ok(Some(HostToGuest::SnapshotTransition { id, frozen: true })) = resent else {
        panic!("the request was not sent again")
    };
    assert_eq!(id, lost, "a resend answers the same waiter");
    jobs.finish_snapshot_transition(id, true, None);
    pending.await.unwrap().unwrap();
}

/// Answers every freeze and thaw, as a guest on a working connection does.
fn answering_guest(jobs: Arc<JobStore>) -> crate::guest_control::Sender {
    let (host, mut guest) = crate::guest_control::channel(4);
    tokio::spawn(async move {
        while let Some(message) = guest.recv().await {
            if let HostToGuest::SnapshotTransition { id, frozen } = message {
                jobs.finish_snapshot_transition(id, frozen, None);
            }
        }
    });
    host
}

#[tokio::test]
async fn a_copy_that_spans_a_guest_reconnect_fails() {
    let jobs = Arc::new(JobStore::new());
    let host = answering_guest(Arc::clone(&jobs));
    let reconnecting = Arc::clone(&jobs);
    let result = with_quiescence(&host, &jobs, Duration::from_secs(1), || async move {
        // The guest thawed to reconnect, then answered the thaw as usual.
        reconnecting.note_control_connection();
        Ok(())
    })
    .await;
    let error = result.expect_err("a copy of an unfrozen disk succeeded");
    assert!(format!("{error:#}").contains("reconnected"), "{error:#}");

    let quiet = with_quiescence(&host, &jobs, Duration::from_secs(1), || async { Ok(7) }).await;
    assert_eq!(quiet.unwrap(), 7, "an earlier reconnect must not fail a later copy");
}
