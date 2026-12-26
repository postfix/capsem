use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const SHORT: Duration = Duration::from_millis(50);
const LONG: Duration = Duration::from_secs(30);

#[tokio::test]
async fn a_hung_folder_delays_only_its_own_requests_and_piles_up_no_threads() {
    let (release, released) = mpsc::channel::<()>();
    let (started, has_started) = mpsc::channel::<()>();
    let (finished, has_finished) = mpsc::channel::<()>();
    // Run from a thread of its own, so an inline implementation fails the
    // assertions below instead of hanging the test.
    let watchdog = std::thread::spawn({
        let release = release.clone();
        move || {
            if has_finished.recv_timeout(Duration::from_secs(10)).is_err() {
                release.send(()).unwrap();
            }
        }
    });
    let hung = run_detached("/hung-folder", SHORT, move || {
        started.send(()).unwrap();
        released.recv().unwrap();
    })
    .await;
    assert_eq!(hung, None, "a folder that does not answer must time out");
    has_started.recv().unwrap();

    let second_ran = Arc::new(AtomicBool::new(false));
    let ran = Arc::clone(&second_ran);
    let second = run_detached("/hung-folder", SHORT, move || ran.store(true, Ordering::SeqCst)).await;
    assert_eq!(second, None);
    assert!(!second_ran.load(Ordering::SeqCst), "one thread per folder at a time");

    assert_eq!(run_detached("/other-folder", LONG, || 7).await, Some(7));

    release.send(()).unwrap();
    assert_eq!(run_detached("/hung-folder", LONG, || 8).await, Some(8));
    finished.send(()).unwrap();
    watchdog.join().unwrap();
}

#[tokio::test]
async fn work_that_panics_yields_no_answer_and_frees_the_folder() {
    assert_eq!(run_detached::<u8>("/panicking", LONG, || panic!("boom")).await, None);
    assert_eq!(run_detached("/panicking", LONG, || 1).await, Some(1));
}

mod reservations {
    use super::super::reservations::{Folder, Holding, Identity, Refusal, Reservations};
    use std::sync::{Arc, Barrier};

    /// A folder whose identity and parents are given as inode numbers.
    fn folder(ino: u64, parents: &[u64], writable: bool) -> Folder {
        let identity = |ino| Identity { dev: 1, ino };
        Folder {
            identity: identity(ino),
            parents: parents.iter().copied().map(identity).collect(),
            writable,
        }
    }

    fn parent(writable: bool) -> Folder {
        folder(10, &[1], writable)
    }

    fn child(writable: bool) -> Folder {
        folder(20, &[10, 1], writable)
    }

    #[test]
    fn a_writable_folder_may_not_hold_another_vms_folder_in_either_start_order() {
        let table = Arc::new(Reservations::default());
        let first = table.reserve("a", vec![parent(true)]).unwrap();
        assert_eq!(table.reserve("b", vec![child(false)]).err(), Some(Refusal::Overlap(0)));
        drop(first);
        let first = table.reserve("b", vec![child(false)]).unwrap();
        assert_eq!(
            table.reserve("a", vec![folder(30, &[1], false), parent(true)]).err(),
            Some(Refusal::Overlap(1))
        );
        assert_eq!(table.holding("a"), Holding::Free, "all folders are reserved or none");
        drop(first);
        table.reserve("a", vec![parent(true)]).unwrap();
    }

    #[test]
    fn the_same_folder_and_a_read_only_parent_are_shared() {
        let table = Arc::new(Reservations::default());
        let _a = table.reserve("a", vec![parent(true)]).unwrap();
        let _b = table.reserve("b", vec![parent(true)]).unwrap();
        let table = Arc::new(Reservations::default());
        let _reader = table.reserve("a", vec![parent(false)]).unwrap();
        let _writer = table.reserve("b", vec![child(true)]).unwrap();
    }

    #[test]
    fn of_two_starts_at_the_same_time_only_one_side_of_an_overlap_wins() {
        for _ in 0..200 {
            let table = Arc::new(Reservations::default());
            let barrier = Barrier::new(2);
            let outcomes = std::thread::scope(|scope| {
                [("a", parent(true)), ("b", child(true))]
                    .map(|(vm, wanted)| {
                        let (table, barrier) = (&table, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            table.reserve(vm, vec![wanted])
                        })
                    })
                    .map(|start| start.join().unwrap())
            });
            assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        }
    }

    #[test]
    fn a_reservation_follows_its_start_until_the_exit_is_known() {
        let table = Arc::new(Reservations::default());
        let mut held = table.reserve("a", vec![parent(true)]).unwrap();
        assert_eq!(table.holding("a"), Holding::Starting);
        assert_eq!(
            table.reserve("a", vec![folder(30, &[1], false)]).err(),
            Some(Refusal::SameVm)
        );
        held.hand_over();
        held.registered();
        assert_eq!(table.holding("a"), Holding::Stopping);
        held.release();
        assert_eq!(table.holding("a"), Holding::Free);
    }

    #[test]
    fn a_handed_over_reservation_that_is_dropped_stays_until_the_service_restarts() {
        let table = Arc::new(Reservations::default());
        let mut held = table.reserve("a", vec![parent(true)]).unwrap();
        held.hand_over();
        drop(held);
        assert_eq!(table.holding("a"), Holding::Stuck);
        assert_eq!(table.reserve("b", vec![child(false)]).err(), Some(Refusal::Stuck(0)));
    }
}

mod sources;

mod service;

mod vms;

mod changed;

mod transfers;
