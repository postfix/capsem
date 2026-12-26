//! File system calls on a folder that may hang.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, Semaphore};

/// The folders that have a thread or a request waiting for one.
static SLOTS: LazyLock<Mutex<HashMap<String, Weak<Semaphore>>>> = LazyLock::new(Default::default);

/// Run `work`, which touches the folder at `path`, on its own thread and wait
/// for its result until `limit`. A Tokio blocking task would not do: the
/// runtime waits for those when it ends, so one hung folder would keep the
/// service from stopping. One thread per folder exists at a time, so repeated
/// requests for a hung folder pile up no threads and block no other folder.
/// `None` means there is no answer in time.
pub(crate) async fn run_detached<T: Send + 'static>(
    path: &str,
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let slot = slot(path);
    let answer = async move {
        let permit = slot.acquire_owned().await.ok()?;
        let (send, receive) = oneshot::channel();
        std::thread::Builder::new()
            .name("capsem-mount-check".into())
            .spawn(move || {
                let result = work();
                drop(permit);
                let _ = send.send(result);
            })
            .ok()?;
        receive.await.ok()
    };
    tokio::time::timeout(limit, answer).await.ok().flatten()
}

fn slot(path: &str) -> Arc<Semaphore> {
    let mut slots = SLOTS.lock().unwrap();
    slots.retain(|_, slot| slot.strong_count() > 0);
    if let Some(slot) = slots.get(path).and_then(Weak::upgrade) {
        return slot;
    }
    let slot = Arc::new(Semaphore::new(1));
    slots.insert(path.to_owned(), Arc::downgrade(&slot));
    slot
}
