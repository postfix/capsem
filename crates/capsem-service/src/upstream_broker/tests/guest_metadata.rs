use super::super::guest_metadata::MetadataShare;
use super::*;
use capsem_foundation::unix::contained::ContainedDir;
use capsem_proto::upstream_grant::GuestFileTime;
use std::os::unix::fs::{symlink, PermissionsExt as _};

#[tokio::test]
async fn guest_mode_requests_are_confined_to_the_session_share() {
    let session = tempfile::tempdir().unwrap();
    let guest = session.path().join(capsem_core::GUEST_SHARE_DIR);
    std::fs::create_dir_all(guest.join("workspace/nested")).unwrap();
    std::fs::write(guest.join("workspace/nested/tool"), b"tool").unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    std::fs::write(&secret, b"secret").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&secret, guest.join("workspace/link")).unwrap();

    let (client, _publisher, authority, task) =
        start_broker_for_session(test_policy("policy-a", None, Vec::new()), session.path().to_path_buf());
    let (response, fds) = client
        .request(&UpstreamGrantRequest::SetGuestMode {
            request_id: 1,
            relative_path: b"workspace/nested/tool".to_vec(),
            mode: 0o751,
            share: 0,
        })
        .await;
    assert_eq!(response, UpstreamGrantResponse::GuestModeSet { request_id: 1 });
    assert!(fds.is_empty());
    assert_eq!(
        std::fs::metadata(guest.join("workspace/nested/tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o751
    );

    let (response, fds) = client
        .request(&UpstreamGrantRequest::SetGuestMode {
            request_id: 2,
            relative_path: b"workspace/link".to_vec(),
            mode: 0o777,
            share: 0,
        })
        .await;
    assert_eq!(
        response,
        UpstreamGrantResponse::Denied {
            request_id: 2,
            reason: UpstreamGrantDenial::NotAllowed,
        }
    );
    assert!(fds.is_empty());
    assert_eq!(std::fs::metadata(secret).unwrap().permissions().mode() & 0o7777, 0o600);
    stop_broker(authority, task).await;
}

#[tokio::test]
async fn guest_timestamp_requests_are_confined_to_the_session_share() {
    let session = tempfile::tempdir().unwrap();
    let guest = session.path().join(capsem_core::GUEST_SHARE_DIR);
    std::fs::create_dir_all(guest.join("workspace/nested")).unwrap();
    let tool = guest.join("workspace/nested/tool");
    std::fs::write(&tool, b"tool").unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    std::fs::write(&secret, b"secret").unwrap();
    symlink(&secret, guest.join("workspace/link")).unwrap();

    let (client, _publisher, authority, task) =
        start_broker_for_session(test_policy("policy-a", None, Vec::new()), session.path().to_path_buf());
    let timestamp = 1_700_000_123_i64;
    let (response, fds) = client
        .request(&UpstreamGrantRequest::SetGuestTimes {
            request_id: 1,
            relative_path: b"workspace/nested/tool".to_vec(),
            atime: GuestFileTime::Omit,
            mtime: GuestFileTime::Exact {
                seconds: timestamp,
                nanoseconds: 456_000_000,
            },
            share: 0,
        })
        .await;
    assert_eq!(response, UpstreamGrantResponse::GuestTimesSet { request_id: 1 });
    assert!(fds.is_empty());
    assert_eq!(
        std::fs::metadata(&tool)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap(),
        Duration::new(timestamp.cast_unsigned(), 456_000_000)
    );

    let secret_modified = std::fs::metadata(&secret).unwrap().modified().unwrap();
    let (response, fds) = client
        .request(&UpstreamGrantRequest::SetGuestTimes {
            request_id: 2,
            relative_path: b"workspace/link".to_vec(),
            atime: GuestFileTime::Now,
            mtime: GuestFileTime::Now,
            share: 0,
        })
        .await;
    assert_eq!(response, UpstreamGrantResponse::GuestTimesSet { request_id: 2 });
    assert!(fds.is_empty());
    assert_eq!(std::fs::metadata(secret).unwrap().modified().unwrap(), secret_modified);
    stop_broker(authority, task).await;
}

/// A folder shared with the guest: `tool` is a file and `dir` a folder in it.
fn shared_folder() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("tool"), b"tool").unwrap();
    std::fs::create_dir(folder.path().join("dir")).unwrap();
    for name in ["tool", "dir"] {
        std::fs::set_permissions(folder.path().join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    folder
}

fn metadata_share(folder: &tempfile::TempDir, read_only: bool) -> MetadataShare {
    let root = ContainedDir::open_root_no_follow(&folder.path().canonicalize().unwrap()).unwrap();
    MetadataShare::new(root, read_only)
}

fn mode_of(folder: &tempfile::TempDir, name: &str) -> u32 {
    std::fs::metadata(folder.path().join(name))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn set_mode(request_id: u64, share: u8, path: &str, mode: u16) -> UpstreamGrantRequest {
    UpstreamGrantRequest::SetGuestMode {
        request_id,
        relative_path: path.into(),
        mode,
        share,
    }
}

fn refused(request_id: u64) -> UpstreamGrantResponse {
    UpstreamGrantResponse::Denied {
        request_id,
        reason: UpstreamGrantDenial::NotAllowed,
    }
}

type Running = (
    TestClient,
    PolicyPublisher,
    WorkerAuthority,
    tokio::task::JoinHandle<Result<BrokerCompletion, String>>,
);

fn start_broker_with_shares(shares: Vec<MetadataShare>) -> Running {
    let (pending, publisher) = PendingBroker::pair(test_policy("policy-a", None, Vec::new())).unwrap();
    let pending = pending.with_metadata_shares(shares);
    let client = TestClient::new(pending.worker.try_clone().unwrap());
    let authority = WorkerAuthority::default();
    let task = tokio::spawn(run(pending, authority.grant()));
    (client, publisher, authority, task)
}

#[tokio::test]
async fn a_change_reaches_only_the_writable_folder_of_its_share_number() {
    let (first, second, third) = (shared_folder(), shared_folder(), shared_folder());
    let (client, _publisher, authority, task) = start_broker_with_shares(vec![
        metadata_share(&first, false),
        metadata_share(&second, true),
        metadata_share(&third, false),
    ]);
    let done = |request_id| UpstreamGrantResponse::GuestModeSet { request_id };
    // Set-user-ID never stays; set-group-ID stays on a folder only.
    let (response, _) = client.request(&set_mode(1, 1, "tool", 0o6755)).await;
    assert_eq!(response, done(1));
    let (response, _) = client.request(&set_mode(2, 1, "dir", 0o6755)).await;
    assert_eq!(response, done(2));
    assert_eq!((mode_of(&first, "tool"), mode_of(&first, "dir")), (0o755, 0o2755));
    assert_eq!((mode_of(&third, "tool"), mode_of(&third, "dir")), (0o700, 0o700));

    // Read-only, not mounted, and the session share this broker does not have.
    for (request_id, share) in [(3, 2), (4, 4)] {
        let (response, _) = client.request(&set_mode(request_id, share, "tool", 0o600)).await;
        assert_eq!(response, refused(request_id), "share {share}");
    }
    let (response, _) = client.request(&set_mode(5, 0, "tool", 0o600)).await;
    assert_eq!(
        response,
        UpstreamGrantResponse::Denied {
            request_id: 5,
            reason: UpstreamGrantDenial::NotConfigured,
        }
    );
    assert_eq!(mode_of(&second, "tool"), 0o700);

    let times = |request_id, share| UpstreamGrantRequest::SetGuestTimes {
        request_id,
        relative_path: b"tool".to_vec(),
        atime: GuestFileTime::Omit,
        mtime: GuestFileTime::Exact {
            seconds: 1_000,
            nanoseconds: 0,
        },
        share,
    };
    let modified = |folder: &tempfile::TempDir| {
        std::fs::metadata(folder.path().join("tool"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let untouched = (modified(&second), modified(&third));
    let (response, _) = client.request(&times(6, 1)).await;
    assert_eq!(response, UpstreamGrantResponse::GuestTimesSet { request_id: 6 });
    assert_eq!(modified(&first), std::time::UNIX_EPOCH + Duration::from_secs(1_000));
    let (response, _) = client.request(&times(7, 2)).await;
    assert_eq!(response, refused(7));
    assert_eq!((modified(&second), modified(&third)), untouched);
    stop_broker(authority, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_folder_refuses_its_own_changes_and_holds_up_nothing_else() {
    let (hung, other) = (shared_folder(), shared_folder());
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let mut stalled = metadata_share(&hung, false);
    stalled.stall = Some(Arc::clone(&gate));
    let (client, publisher, authority, task) = start_broker_with_shares(vec![stalled, metadata_share(&other, false)]);
    let held = gate.lock().await;

    let started = std::time::Instant::now();
    let (response, _) = client.request(&set_mode(1, 1, "tool", 0o755)).await;
    assert_eq!(response, refused(1));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(5), "{waited:?}");
    assert!(waited < Duration::from_secs(10), "{waited:?}");

    // At once: no second task is queued behind the hung one.
    let started = std::time::Instant::now();
    let (response, _) = client.request(&set_mode(2, 1, "tool", 0o755)).await;
    assert_eq!(response, refused(2));
    assert!(started.elapsed() < Duration::from_secs(2));

    let (response, _) = client.request(&set_mode(3, 2, "tool", 0o755)).await;
    assert_eq!(response, UpstreamGrantResponse::GuestModeSet { request_id: 3 });
    publisher
        .publish(test_policy("policy-b", None, Vec::new()))
        .await
        .unwrap();
    let (response, _listener) = client
        .request(&UpstreamGrantRequest::OpenLoopbackListener { request_id: 4, port: 0 })
        .await;
    let UpstreamGrantResponse::LoopbackListenerGranted { grant_id, .. } = response else {
        panic!("no listener: {response:?}");
    };
    client.send(&UpstreamGrantRequest::Adopted { grant_id }).await;

    // The abandoned change finishes once the folder answers, and the share
    // then accepts changes again.
    drop(held);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut request_id = 5;
    loop {
        let (response, _) = client.request(&set_mode(request_id, 1, "dir", 0o755)).await;
        if response == (UpstreamGrantResponse::GuestModeSet { request_id }) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{response:?}");
        request_id += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!((mode_of(&hung, "tool"), mode_of(&hung, "dir")), (0o755, 0o755));
    stop_broker(authority, task).await;
}

#[tokio::test]
async fn a_revoked_broker_does_not_wait_for_a_hung_folder() {
    let hung = shared_folder();
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let mut stalled = metadata_share(&hung, false);
    stalled.stall = Some(Arc::clone(&gate));
    let (client, _publisher, authority, task) = start_broker_with_shares(vec![stalled]);
    let held = gate.lock().await;
    client.send(&set_mode(1, 1, "tool", 0o755)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!task.is_finished());
    // `stop_broker` allows one second, well under the change's own limit.
    stop_broker(authority, task).await;
    drop(held);
}
