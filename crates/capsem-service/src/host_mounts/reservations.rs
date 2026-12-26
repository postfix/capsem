//! Which folders VMs hold, from before a start until the process has exited.
//!
//! Nothing here touches the file system: a folder is its identity and that of
//! its parents, read before the lock is taken, so a slow folder delays no
//! other VM.

use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// A file system object, whatever path names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
}

/// A mounted folder as the overlap rule sees it.
#[derive(Clone, Debug)]
pub(crate) struct Folder {
    pub(crate) identity: Identity,
    /// Every parent up to `/`.
    pub(crate) parents: Vec<Identity>,
    pub(crate) writable: bool,
}

impl Folder {
    pub(crate) fn is_inside(&self, other: &Folder) -> bool {
        self.parents.contains(&other.identity)
    }

    /// One side could change, or swap, what the other has mounted. The same
    /// folder twice is allowed: a guest cannot rename the root of a share.
    fn clashes_with(&self, other: &Folder) -> bool {
        (self.writable && other.is_inside(self)) || (other.writable && self.is_inside(other))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Its start is still in progress.
    Starting,
    /// Its process is with the reaper, which releases it when it has exited.
    Registered,
    /// The wait for the process failed: held until the service restarts.
    Stuck,
}

struct Reservation {
    id: Uuid,
    vm_id: String,
    phase: Phase,
    folder: Folder,
}

/// What an earlier reservation of the same VM is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Holding {
    Free,
    Starting,
    Stopping,
    Stuck,
}

/// Why folders were not reserved. The index is that of the refused folder.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    SameVm,
    Overlap(usize),
    Stuck(usize),
}

#[derive(Default)]
pub(crate) struct Reservations(Mutex<Vec<Reservation>>);

impl Reservations {
    pub(crate) fn holding(&self, vm_id: &str) -> Holding {
        let held = self.0.lock().unwrap();
        let mut holding = Holding::Free;
        for reservation in held.iter().filter(|reservation| reservation.vm_id == vm_id) {
            match reservation.phase {
                Phase::Stuck => return Holding::Stuck,
                Phase::Starting => holding = Holding::Starting,
                Phase::Registered => holding = Holding::Stopping,
            }
        }
        drop(held);
        holding
    }

    /// Check and reserve under one lock, which covers VMs that start at the
    /// same time. All folders are reserved or none is.
    pub(crate) fn reserve(self: &Arc<Self>, vm_id: &str, folders: Vec<Folder>) -> Result<Held, Refusal> {
        let mut held = self.0.lock().unwrap();
        if held.iter().any(|reservation| reservation.vm_id == vm_id) {
            return Err(Refusal::SameVm);
        }
        for (index, folder) in folders.iter().enumerate() {
            let mut clashes = held
                .iter()
                .filter(|other| folder.clashes_with(&other.folder))
                .peekable();
            if clashes.peek().is_some() {
                return Err(if clashes.all(|other| other.phase == Phase::Stuck) {
                    Refusal::Stuck(index)
                } else {
                    Refusal::Overlap(index)
                });
            }
        }
        let ids = folders
            .into_iter()
            .map(|folder| {
                let id = capsem_crypto::uuid_v4();
                held.push(Reservation {
                    id,
                    vm_id: vm_id.to_owned(),
                    phase: Phase::Starting,
                    folder,
                });
                id
            })
            .collect();
        drop(held);
        Ok(Held {
            table: Arc::clone(self),
            ids,
            handed_over: false,
        })
    }

    fn set_phase(&self, ids: &[Uuid], phase: Phase) {
        let mut held = self.0.lock().unwrap();
        for reservation in held.iter_mut().filter(|reservation| ids.contains(&reservation.id)) {
            reservation.phase = phase;
        }
    }

    fn remove(&self, ids: &[Uuid]) {
        self.0
            .lock()
            .unwrap()
            .retain(|reservation| !ids.contains(&reservation.id));
    }
}

/// The reservations of one start. Dropping them releases them until they are
/// handed to the owner of the child process; after that only [`Held::release`]
/// does, and a drop means the wait for the child never succeeded.
pub(crate) struct Held {
    table: Arc<Reservations>,
    ids: Vec<Uuid>,
    handed_over: bool,
}

impl Held {
    /// The reservations of a start without mounts.
    pub(crate) fn none(table: &Arc<Reservations>) -> Self {
        Self {
            table: Arc::clone(table),
            ids: Vec::new(),
            handed_over: false,
        }
    }

    pub(crate) fn hand_over(&mut self) {
        self.handed_over = true;
    }

    /// The reaper is waiting for the process, so it is no longer starting.
    pub(crate) fn registered(&self) {
        self.table.set_phase(&self.ids, Phase::Registered);
    }

    pub(crate) fn release(self) {
        self.table.remove(&self.ids);
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.handed_over {
            // After a release there is nothing left to mark.
            self.table.set_phase(&self.ids, Phase::Stuck);
        } else {
            self.table.remove(&self.ids);
        }
    }
}
