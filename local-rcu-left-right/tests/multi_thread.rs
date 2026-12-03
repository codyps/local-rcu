//! Multi-threaded consistency checks: readers must always observe the full
//! effect of published batches, never a partially applied one.

use local_rcu_left_right::Absorb;
use std::thread;

#[derive(Clone)]
struct Push(u64);

impl Absorb<Push> for Vec<u64> {
    fn absorb_first(&mut self, op: &mut Push, _: &Self) {
        self.push(op.0);
    }

    fn sync_with(&mut self, first: &Self) {
        self.clone_from(first);
    }
}

const BATCHES: u64 = 100;
const OPS_PER_BATCH: u64 = 10;
const TOTAL: u64 = BATCHES * OPS_PER_BATCH;
const READERS: usize = 4;

#[test]
fn readers_see_consistent_prefixes() {
    let (mut w, r) = local_rcu_left_right::new::<Vec<u64>, Push>();

    thread::scope(|s| {
        for _ in 0..READERS {
            let mut r = r.clone();
            s.spawn(move || {
                let mut last_len = 0usize;
                // enter() also yields None once the writer drops; the writer
                // here outlives the loop, so that only happens on success
                while let Some(g) = r.enter() {
                    assert!(
                        g.len() >= last_len,
                        "log went backwards ({} < {})",
                        g.len(),
                        last_len
                    );
                    for (i, v) in g.iter().enumerate() {
                        assert_eq!(*v, i as u64 + 1, "torn read");
                    }
                    last_len = g.len();
                    if last_len == TOTAL as usize {
                        break;
                    }
                }
                assert_eq!(last_len, TOTAL as usize);
            });
        }

        for b in 0..BATCHES {
            for i in 0..OPS_PER_BATCH {
                w.append(Push(b * OPS_PER_BATCH + i + 1));
            }
            w.publish();
        }
    });

    assert_eq!(w.read().len(), TOTAL as usize);
}

#[test]
fn many_publishes_without_appends() {
    // publishing with an empty log must not corrupt state
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    w.append(Push(1));
    w.publish();
    w.publish();
    w.publish();
    assert_eq!(&**r.enter().unwrap(), &[1]);
    w.append(Push(2));
    w.publish();
    assert_eq!(&**r.enter().unwrap(), &[1, 2]);
}

#[test]
fn relaxed_publish_never_takes_the_working_copy_back() {
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    w.append(Push(1));
    w.publish_relaxed();
    assert_eq!(&**r.enter().unwrap(), &[1]);
    w.append(Push(2));
    w.publish_relaxed();
    assert_eq!(&**r.enter().unwrap(), &[1, 2]);
    // the working copy keeps accumulating without any rebasing
    w.append(Push(3));
    w.publish_relaxed();
    assert_eq!(&**r.enter().unwrap(), &[1, 2, 3]);
    assert_eq!(w.read().len(), 3);
}

#[test]
fn writer_drop_signals_readers() {
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    let mut r2 = r.clone();

    w.append(Push(1));
    w.publish();
    assert!(!r.is_closed());
    assert_eq!(&**r.enter().unwrap(), &[1]);

    // dropping the writer (or ending the scope owning it) closes the slot
    drop(w);
    assert!(r.is_closed());
    assert!(r.enter().is_none());
    assert!(r2.enter().is_none(), "cloned readers see closure too");
}

#[test]
fn append_does_not_wait_for_readers() {
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    let mut r2 = r.clone();

    w.append(Push(1)).publish();
    // a reader stays in the copy that is published now...
    let g = r.enter().unwrap();
    assert_eq!(&**g, &[1]);
    w.append(Push(2)).publish();
    // ...which is the one the writer needs back for the next publish.
    // Appending must not wait for it (there is nobody to release it).
    w.append(Push(3));
    w.extend([Push(4), Push(5)]);
    assert!(w.has_pending_operations());
    assert!(!w.try_publish(), "the reader is still in the other copy");
    assert_eq!(&**r2.enter().unwrap(), &[1, 2]);
    assert_eq!(&**g, &[1]);

    drop(g);
    assert!(w.try_publish());
    assert!(!w.has_pending_operations());
    assert_eq!(&**r2.enter().unwrap(), &[1, 2, 3, 4, 5]);
    assert_eq!(&**r.enter().unwrap(), &[1, 2, 3, 4, 5]);
}

#[test]
fn flush_publishes_only_pending_operations() {
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    w.append(Push(1));
    // as in left-right: not logged before the first publish
    assert!(!w.has_pending_operations());
    w.publish();
    w.flush();
    assert_eq!(&**r.enter().unwrap(), &[1]);

    w.append(Push(2));
    assert!(w.has_pending_operations());
    w.flush();
    assert!(!w.has_pending_operations());
    assert_eq!(&**r.enter().unwrap(), &[1, 2]);
}

#[test]
fn new_from_empty_starts_from_the_given_value() {
    let (mut w, mut r) = local_rcu_left_right::new_from_empty::<Vec<u64>, Push>(vec![7]);
    assert_eq!(&**r.enter().unwrap(), &[7]);
    w.append(Push(8)).publish();
    w.append(Push(9)).publish();
    w.append(Push(10)).publish();
    assert_eq!(&**r.enter().unwrap(), &[7, 8, 9, 10]);
}

#[test]
fn factory_makes_handles_on_other_threads() {
    let (mut w, r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    let factory = r.factory();
    w.append(Push(1)).publish();

    thread::scope(|s| {
        for _ in 0..2 {
            // shared by reference: the factory is `Sync`
            s.spawn(|| {
                let mut r = factory.handle();
                assert_eq!(&**r.enter().unwrap(), &[1]);
            });
        }
    });

    drop(w);
    let mut late = factory.clone().handle();
    assert!(late.was_dropped());
    assert!(late.enter().is_none());
}

#[test]
fn mixing_relaxed_and_blocking_publishes() {
    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    w.append(Push(1)).publish_relaxed();
    w.append(Push(2)).publish();
    w.append(Push(3)).publish();
    w.append(Push(4)).publish_relaxed();
    w.append(Push(5)).publish();
    w.append(Push(6)).publish();
    w.append(Push(7)).publish();
    assert_eq!(&**r.enter().unwrap(), &[1, 2, 3, 4, 5, 6, 7]);
}

/// A snapshot that `publish_relaxed()` replaced while a reader used it comes
/// back to the writer later, during a `publish()`. It is stale, and must not
/// be taken for the non-published copy (which a reader may still be using).
#[test]
fn stale_relaxed_snapshot_is_not_taken_for_the_other_copy() {
    let (mut w, r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    let mut r1 = r.clone();
    let mut r2 = r.clone();
    w.append(Push(1)).publish();

    // pins the published copy across a relaxed publish
    let pinned = r1.enter().unwrap();
    w.append(Push(2)).publish_relaxed();
    drop(pinned);

    // comes back here, while a reader keeps the snapshot that this replaces
    let pinned = r2.enter().unwrap();
    assert_eq!(&**pinned, &[1, 2]);
    w.append(Push(3)).publish();
    drop(pinned);

    w.append(Push(4)).publish();
    assert_eq!(&**r1.enter().unwrap(), &[1, 2, 3, 4]);
    w.append(Push(5)).publish();
    assert_eq!(&**r1.enter().unwrap(), &[1, 2, 3, 4, 5]);
}

/// Several stale snapshots, and the non-published copy, coming back from the
/// writer at once.
#[test]
fn many_stale_relaxed_snapshots_come_back_at_once() {
    let (mut w, r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    let mut r1 = r.clone();
    let mut r2 = r.clone();
    w.append(Push(1)).publish();

    // every relaxed publish in here leaves the snapshot it replaces with the
    // writer
    let pinned = r1.enter().unwrap();
    w.append(Push(2)).publish_relaxed();
    w.append(Push(3)).publish_relaxed();
    w.append(Push(4)).publish_relaxed();
    assert_eq!(&**pinned, &[1]);
    assert!(!w.append(Push(5)).try_publish(), "old values are in use");
    drop(pinned);

    assert!(w.try_publish());
    assert_eq!(&**r2.enter().unwrap(), &[1, 2, 3, 4, 5]);
    w.append(Push(6)).publish();
    w.append(Push(7)).publish_relaxed();
    w.append(Push(8)).publish();
    assert_eq!(&**r2.enter().unwrap(), &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn handles_are_debug() {
    #[derive(Debug)]
    struct Op;
    impl Absorb<Op> for u8 {
        fn absorb_first(&mut self, _: &mut Op, _: &Self) {}
        fn sync_with(&mut self, _: &Self) {}
    }
    let (mut w, r) = local_rcu_left_right::new::<u8, Op>();
    w.publish().append(Op);
    assert!(format!("{w:?}").contains("oplog: [Op]"));
    assert!(format!("{r:?}").starts_with("ReadHandle"));
    assert!(format!("{:?}", r.factory()).starts_with("ReadHandleFactory"));
}

/// Both crates must make the same `Absorb` calls, in the same order, with
/// the same `self` and `other`.
#[test]
fn absorb_calls_match_left_right() {
    use std::cell::RefCell;

    thread_local! {
        static CALLS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    fn record(call: String) {
        CALLS.with(|c| c.borrow_mut().push(call));
    }
    fn take_calls() -> Vec<String> {
        CALLS.with(|c| std::mem::take(&mut *c.borrow_mut()))
    }

    #[derive(Default, Clone, Debug, PartialEq)]
    struct Ours(Vec<u64>);
    #[derive(Default, Clone, Debug, PartialEq)]
    struct Theirs(Vec<u64>);

    impl Absorb<u64> for Ours {
        fn absorb_first(&mut self, op: &mut u64, other: &Self) {
            record(format!("first {op} {:?} {:?}", self.0, other.0));
            self.0.push(*op);
        }
        fn absorb_second(&mut self, op: u64, other: &Self) {
            record(format!("second {op} {:?} {:?}", self.0, other.0));
            self.0.push(op);
        }
        fn sync_with(&mut self, first: &Self) {
            record(format!("sync {:?} {:?}", self.0, first.0));
            self.0.clone_from(&first.0);
        }
    }
    impl left_right::Absorb<u64> for Theirs {
        fn absorb_first(&mut self, op: &mut u64, other: &Self) {
            record(format!("first {op} {:?} {:?}", self.0, other.0));
            self.0.push(*op);
        }
        fn absorb_second(&mut self, op: u64, other: &Self) {
            record(format!("second {op} {:?} {:?}", self.0, other.0));
            self.0.push(op);
        }
        fn sync_with(&mut self, first: &Self) {
            record(format!("sync {:?} {:?}", self.0, first.0));
            self.0.clone_from(&first.0);
        }
    }

    // the same script for both (the handle types differ, hence the macro)
    macro_rules! script {
        ($w:ident) => {{
            $w.append(1).append(2);
            $w.publish();
            $w.append(3);
            $w.publish();
            $w.extend([4, 5]);
            $w.publish();
            $w.publish();
            $w.append(6);
            $w.flush();
            $w.flush();
            take_calls()
        }};
    }

    let (mut lw, lr) = left_right::new::<Theirs, u64>();
    let theirs = script!(lw);
    let (mut w, mut r) = local_rcu_left_right::new::<Ours, u64>();
    let ours = script!(w);

    assert_eq!(ours, theirs);
    // not vacuous: direct application, then one sync, then the log
    assert_eq!(ours[0], "second 1 [] []");
    assert_eq!(ours.iter().filter(|c| c.starts_with("sync")).count(), 1);
    assert!(ours.contains(&"first 3 [1, 2] [1, 2]".to_string()));
    assert_eq!(r.enter().unwrap().0, lr.enter().unwrap().0);
    assert_eq!(r.enter().unwrap().0, [1, 2, 3, 4, 5, 6]);
}

#[test]
fn api_parity_with_left_right() {
    // the same sequence driven through the real left-right, for comparison
    use left_right::Absorb as LrAbsorb;

    #[derive(Clone)]
    struct LrPush(u64);
    impl LrAbsorb<LrPush> for Vec<u64> {
        fn absorb_first(&mut self, op: &mut LrPush, _: &Self) {
            self.push(op.0);
        }
        fn absorb_second(&mut self, op: LrPush, _: &Self) {
            self.push(op.0);
        }
        fn drop_first(self: Box<Self>) {}
        fn sync_with(&mut self, first: &Self) {
            *self = first.clone();
        }
    }

    let (mut lw, lr) = left_right::new::<Vec<u64>, LrPush>();
    lw.append(LrPush(1));
    lw.publish();
    lw.append(LrPush(2));
    lw.publish();

    let (mut w, mut r) = local_rcu_left_right::new::<Vec<u64>, Push>();
    w.append(Push(1));
    w.publish();
    w.append(Push(2));
    w.publish();

    assert_eq!(&**r.enter().unwrap(), &*lr.enter().unwrap());
}
