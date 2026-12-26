//! Correlated guest filesystem barriers, serialized by the lifecycle owner.
use super::*;
use anyhow::Context;
use capsem_proto::HostToGuest;
use std::time::Duration;

pub(crate) struct Waiter {
    pub(super) id: u64,
    pub(super) frozen: bool,
    pub(super) reply: oneshot::Sender<Result<(), String>>,
}

struct Waiting<'a> {
    jobs: &'a JobStore,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut pending = self.jobs.snapshot_transition.lock().unwrap();
        if pending.as_ref().is_some_and(|pending| pending.id == self.id) {
            *pending = None;
        }
    }
}

impl JobStore {
    pub(crate) fn finish_snapshot_transition(&self, id: u64, frozen: bool, error: Option<String>) {
        let reply = {
            let mut pending = self.snapshot_transition.lock().unwrap();
            let reply = if pending
                .as_ref()
                .is_some_and(|pending| pending.id == id && pending.frozen == frozen)
            {
                pending.take().map(|pending| pending.reply)
            } else {
                None
            };
            drop(pending);
            reply
        };
        if let Some(reply) = reply {
            let _ = reply.send(error.map_or(Ok(()), Err));
        }
    }
}

const RESEND_EVERY: Duration = Duration::from_millis(500);

/// Fails when the guest has reconnected since `generation` was read, which
/// must be before the freeze was sent: the guest thaws on every reconnect.
pub(crate) fn ensure_stayed_frozen(jobs: &JobStore, generation: u64) -> Result<()> {
    anyhow::ensure!(
        jobs.control_generation() == generation,
        "the guest reconnected while its filesystem had to stay frozen; try again"
    );
    Ok(())
}

/// The caller holds quiescence through freeze, VM work and thaw. Each phase
/// has a fresh identity; a late acknowledgement cannot satisfy its successor.
pub(crate) async fn snapshot_transition(
    host: &crate::guest_control::Sender,
    jobs: &JobStore,
    bound: Duration,
    frozen: bool,
) -> Result<()> {
    let id = jobs.next_control_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (reply, received) = oneshot::channel();
    {
        let mut pending = jobs.snapshot_transition.lock().unwrap();
        anyhow::ensure!(pending.is_none(), "another snapshot transition is pending");
        *pending = Some(Waiter { id, frozen, reply });
    }
    let _waiting = Waiting { jobs, id };
    // The connection can drop between a write and the guest's read, or before
    // its reply. The guest's transition is idempotent and replies each time,
    // so the same request is sent again until one reply arrives.
    let resend = async {
        loop {
            if let Err(error) = host.send(HostToGuest::SnapshotTransition { id, frozen }).await {
                break error;
            }
            tokio::time::sleep(RESEND_EVERY).await;
        }
    };
    tokio::time::timeout(bound, async {
        tokio::select! {
            // A reply that is already in wins over a closed queue.
            biased;
            reply = received => reply
                .context("snapshot transition channel closed prematurely")?
                .map_err(anyhow::Error::msg),
            error = resend => Err(error).context("send snapshot transition"),
        }
    })
    .await
    .context("snapshot transition timed out")?
}

/// Copies run while the VM is running. Both successful and rejected copies
/// must wait for the guest to confirm thaw before returning to the service.
pub(crate) async fn with_quiescence<T, F, Fut>(
    host: &crate::guest_control::Sender,
    jobs: &Arc<JobStore>,
    bound: Duration,
    operation: F,
) -> Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let _sequence = jobs.quiescence.lock().await;
    let generation = jobs.control_generation();
    let result = match snapshot_transition(host, jobs, bound, true).await {
        Ok(()) => operation().await,
        Err(error) => Err(error),
    };
    let thaw = snapshot_transition(host, jobs, bound, false).await;
    // Read after the thaw reply: it arrives over the newest connection, so a
    // replacement during the copy has been counted by now.
    let result = result.and_then(|value| ensure_stayed_frozen(jobs, generation).map(|()| value));
    match (result, thaw) {
        (result, Ok(())) => result,
        (Ok(_), Err(thaw)) => Err(thaw.context("thaw guest filesystem after copy")),
        (Err(error), Err(thaw)) => Err(error.context(format!("guest thaw also failed: {thaw:#}"))),
    }
}
