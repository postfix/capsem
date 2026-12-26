use super::*;
use capsem_proto::HostToGuest;
use std::time::Duration;

/// The control connection can drop between the host's write and the guest's
/// read. `Shutdown` has no acknowledgement of its own: `ShutdownComplete` is it.
#[tokio::test]
async fn a_lost_shutdown_is_sent_again_until_the_guest_reports() {
    let jobs = Arc::new(JobStore::new());
    let (host, mut guest) = crate::guest_control::channel(16);
    let answering = {
        let jobs = Arc::clone(&jobs);
        tokio::spawn(async move {
            assert!(matches!(guest.recv().await, Some(HostToGuest::Shutdown)), "first send");
            // The first one is lost. Only a second one gets an answer.
            assert!(matches!(guest.recv().await, Some(HostToGuest::Shutdown)), "resend");
            jobs.shutdown_complete.notify_one();
            guest
        })
    };
    assert!(deliver_shutdown(&jobs, &host, Duration::from_secs(3)).await);
    let mut guest = answering.await.unwrap();
    while guest.try_recv().is_ok() {}
    tokio::time::sleep(RESEND_EVERY * 2).await;
    assert!(guest.try_recv().is_err(), "kept sending after the report");
}

#[tokio::test]
async fn a_silent_guest_holds_the_stop_only_for_the_bound() {
    let jobs = Arc::new(JobStore::new());
    // Full after one frame: the bound has to cover a blocked send too.
    let (host, _guest) = crate::guest_control::channel(1);
    let started = std::time::Instant::now();
    assert!(!deliver_shutdown(&jobs, &host, Duration::from_millis(1200)).await);
    assert!(started.elapsed() < Duration::from_secs(3));
}
