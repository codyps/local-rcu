use std::thread;

#[test]
fn send_100_from_1_to_1() {
    let n = 100usize;
    let (mut tx, mut rx) = local_rcu::slot(0usize);

    let tx = thread::Builder::new()
        .name("producer".to_owned())
        .spawn(move || {
            for i in 1..=n {
                tx.write(Box::new(i));
                std::thread::yield_now();
            }
        })
        .unwrap();

    let rx = thread::Builder::new()
        .name("consumer".to_owned())
        .spawn(move || {
            let mut prev = 0;
            loop {
                let i = *rx.read();
                if prev > i {
                    panic!("{} > {}", prev, i);
                }
                if i == n {
                    break;
                }
                prev = i;
            }
        })
        .unwrap();

    tx.join().unwrap();
    rx.join().unwrap();
}

#[test]
fn guard_map_and_try_map() {
    use local_rcu::{MappedReadGuard, ReadGuard};

    #[derive(Debug)]
    struct Inner {
        list: Vec<u64>,
    }

    let (mut w, mut r) = local_rcu::slot(Inner {
        list: vec![1, 2, 3],
    });

    // project to a field, then chain into the field's contents
    let g = r.read();
    let list = ReadGuard::map(g, |i| &i.list);
    assert_eq!(&*list, &[1, 2, 3]);
    let second = MappedReadGuard::map(list, |l| &l[1]);
    assert_eq!(*second, 2);
    drop(second);

    // try_map: success hands back a projection, failure hands back the
    // original guard (read section stays open in both cases)
    let g = r.read();
    assert_eq!(*ReadGuard::try_map(g, |i| i.list.get(2)).unwrap(), 3);

    let g = r.read();
    let g = ReadGuard::try_map(g, |i| i.list.get(9)).unwrap_err();
    assert_eq!(g.list, vec![1, 2, 3]);
    drop(g);

    // a mapped guard keeps the read section open: while it lives, the writer
    // publishes new versions but cannot collect the one being examined
    let g = r.read();
    let first = ReadGuard::map(g, |i| &i.list[0]);
    assert_eq!(*first, 1);

    let mut collected = w.write(Box::new(Inner {
        list: vec![9, 9, 9],
    }));
    assert!(collected.is_empty(), "old value is still in use");
    assert_eq!(*first, 1, "mapped guard still sees the old version");

    drop(first);
    collected.extend(w.try_sync());
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].list, vec![1, 2, 3]);
    assert_eq!(r.read().list, vec![9, 9, 9]);
}

#[test]
fn closing_slot() {
    use local_rcu::closing;

    let (mut w, mut r1) = closing::slot(0usize);

    assert!(!r1.is_closed());
    assert_eq!(*r1.read().unwrap(), 0);

    // Writer methods work through Deref/DerefMut
    w.write(Box::new(1));
    assert_eq!(*r1.read().unwrap(), 1);

    // additional readers (via clone and via the writer) observe the same slot
    // and the same close state
    let mut r2 = r1.clone();
    let mut r3 = w.reader();
    assert_eq!(*r2.read().unwrap(), 1);
    assert_eq!(*r3.read().unwrap(), 1);

    // an explicit close ends the slot
    w.close();
    assert!(r1.is_closed());
    assert!(r2.read().is_none());
    assert!(r3.read().is_none());
}

#[test]
fn closing_reader_terminates_when_writer_drops() {
    use local_rcu::closing;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const READERS: usize = 4;
    const N: usize = 100;

    let (w, r) = closing::slot(0usize);
    let finished = Arc::new(AtomicUsize::new(0));

    let mut readers = Vec::new();
    for _ in 0..READERS {
        let mut r = r.clone();
        let finished = Arc::clone(&finished);
        readers.push(thread::spawn(move || {
            let mut prev = 0;
            // the classic termination pattern: loop until the writer is gone
            while let Some(g) = r.read() {
                assert!(*g >= prev, "value went backwards");
                prev = *g;
            }
            // a reader may observe closure before it observes the writer's
            // final write (the flag does not order against the value), so the
            // last value may be missed: only monotonicity and termination
            // are guaranteed
            assert!(prev <= N);
            finished.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let writer = thread::spawn(move || {
        let mut w = w;
        for i in 1..=N {
            w.write(Box::new(i));
            std::thread::yield_now();
        }
        drop(w);
    });

    writer.join().unwrap();
    for t in readers {
        t.join().unwrap();
    }
    assert_eq!(finished.load(Ordering::SeqCst), READERS);
}

#[test]
fn send_100_from_1_to_m() {
    let n = 1000usize;
    let m = 10usize;
    let (mut tx, rx) = local_rcu::slot(0usize);

    let mut rx_t = Vec::with_capacity(m);
    for i in 0..m {
        let mut rx = rx.clone();
        rx_t.push(
            thread::Builder::new()
                .name(format!("consumer {i} of {m}"))
                .spawn(move || {
                    let mut prev = 0;
                    loop {
                        let i = *rx.read();
                        if prev > i {
                            panic!("{} > {}", prev, i);
                        }
                        if i == n {
                            break;
                        }
                        prev = i;
                    }
                })
                .unwrap(),
        );
    }

    let tx = thread::Builder::new()
        .name("producer".to_owned())
        .spawn(move || {
            for i in 1..=n {
                tx.write(Box::new(i));
                std::thread::yield_now();
            }
        })
        .unwrap();

    tx.join().unwrap();
    for rx in rx_t {
        rx.join().unwrap();
    }
}

/// A reader that leaves a tracked read section and immediately re-enters must never load the
/// value the writer frees as a result. The writer overwrites every value handed back to it with
/// a poison marker; a reader seeing the marker (or, under miri, any data race / use-after-free
/// on the value) means a value was returned while a read section could still reach it.
#[test]
fn reentry_never_observes_collected_value() {
    const POISON: usize = usize::MAX;
    let writes = if cfg!(miri) { 200 } else { 20_000 };
    let n_readers = 2;

    let (mut w, r) = local_rcu::slot(0usize);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let readers: Vec<_> = (0..n_readers)
        .map(|_| {
            let mut r = r.clone();
            let done = done.clone();
            thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    // short sections, back to back, so re-entry races with collection
                    let g = r.read();
                    let a = *g;
                    let b = *g;
                    assert_ne!(a, POISON, "read a collected value");
                    assert_eq!(a, b, "value changed during a read section");
                }
            })
        })
        .collect();
    drop(r);

    for i in 1..=writes {
        for mut old in w.write(Box::new(i)) {
            *old = POISON;
        }
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for t in readers {
        t.join().unwrap();
    }
    for mut old in w.sync() {
        *old = POISON;
    }
}

/// The same as `reentry_never_observes_collected_value`, but the values come back from
/// `try_sync()` calls that have nothing new to track: those only look at the readers tracked for
/// the waiting values, with no fence first. A reader seen in a later read section than the one
/// it was tracked in lets its value go, and only the epoch stores of that reader (the one that
/// left the tracked section, and the one that entered the next) order its reads of the value
/// before the writer overwrites it. `write()` looks at the readers after its fence, which under
/// miri orders them by itself, so this has to go through `try_sync()` to show a missing order.
#[test]
fn try_sync_never_frees_a_value_in_use() {
    const POISON: usize = usize::MAX;
    let writes = if cfg!(miri) { 100 } else { 10_000 };
    let n_readers = 2;

    let (mut w, r) = local_rcu::slot(0usize);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let readers: Vec<_> = (0..n_readers)
        .map(|_| {
            let mut r = r.clone();
            let done = done.clone();
            thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    // short sections, back to back, so re-entry races with collection
                    let g = r.read();
                    let a = *g;
                    let b = *g;
                    assert_ne!(a, POISON, "read a collected value");
                    assert_eq!(a, b, "value changed during a read section");
                }
            })
        })
        .collect();
    drop(r);

    for i in 1..=writes {
        for mut old in w.write(Box::new(i)) {
            *old = POISON;
        }
        // nothing new to track: these only look at the readers tracked for waiting values
        for _ in 0..3 {
            for mut old in w.try_sync() {
                *old = POISON;
            }
        }
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for t in readers {
        t.join().unwrap();
    }
    for mut old in w.sync() {
        *old = POISON;
    }
}

/// A reader that has been dropped is not waited for: the writer may hand back a value as soon
/// as it sees that the reader is gone, even one the reader read a moment ago. The reader's
/// reads have to be ordered before that, which is all its final epoch store is there for. The
/// writer overwrites every value handed back to it, so under miri a missing order shows up as
/// a data race with the reader's read.
#[test]
fn reader_drop_orders_reads_before_collection() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const POISON: usize = usize::MAX;
    let rounds = if cfg!(miri) { 20 } else { 2_000 };

    let (mut w, r) = local_rcu::slot(0usize);
    let gone = std::sync::Arc::new(AtomicUsize::new(0));
    let mut next = 1;

    for round in 1..=rounds {
        let mut r = r.clone();
        let gone_w = gone.clone();
        let t = thread::spawn(move || {
            let v = *r.read();
            assert_ne!(v, POISON, "read a collected value");
            drop(r);
            // `Relaxed` here and where it is loaded: this must not order anything itself, or
            // it would hide what the test is looking for
            gone_w.store(round, Ordering::Relaxed);
        });

        // Keep writing while the reader comes and goes, and once more after it is gone: the
        // values it may have read are handed back before the thread is joined (which would
        // order everything it did before us).
        loop {
            let reader_gone = gone.load(Ordering::Relaxed) == round;
            for mut old in w.write(Box::new(next)) {
                *old = POISON;
            }
            next += 1;
            if reader_gone {
                break;
            }
        }
        t.join().unwrap();
    }
}

/// A value waits only for the readers tracked for it. Once they have left their read sections
/// it comes back at the next write, even if a different reader is in a read section by then:
/// what the writer remembers of one scan must not leak into the next.
#[test]
fn value_returns_while_another_reader_is_in_a_section() {
    let (mut w, mut a) = local_rcu::slot(0usize);
    let mut b = a.clone();

    let ga = a.read();
    assert_eq!(*ga, 0);
    // `a` is in a read section through both writes: 0 and 1 wait for it
    assert!(w.write(Box::new(1)).is_empty());
    assert!(w.write(Box::new(2)).is_empty());
    drop(ga);

    // only `b` is in a read section now, and it was tracked for neither value
    let gb = b.read();
    assert_eq!(*gb, 2);
    let mut old: Vec<usize> = w.write(Box::new(3)).into_iter().map(|v| *v).collect();
    old.sort_unstable();
    assert_eq!(old, [0, 1]);
    drop(gb);

    // nobody is in a read section: 2 comes back, and so does the value this write replaces
    let mut old: Vec<usize> = w.write(Box::new(4)).into_iter().map(|v| *v).collect();
    old.sort_unstable();
    assert_eq!(old, [2, 3]);
}

/// `sync_then_write()` hands old values to `make`, which changes them in place and writes
/// them again. A reader that could still see one while it is being changed would observe a
/// half-updated value (and, under miri, a data race).
#[test]
fn sync_then_write_reuses_only_vacated_values() {
    use std::thread;

    const READERS: usize = 2;
    let last: u64 = if cfg!(miri) { 20 } else { 2000 };

    let (mut w, r) = local_rcu::slot([0u64; 8]);

    thread::scope(|s| {
        for _ in 0..READERS {
            let mut r = r.clone();
            s.spawn(move || loop {
                let g = r.read();
                let first = g[0];
                assert!(g.iter().all(|e| *e == first), "half-updated value");
                if first == last {
                    break;
                }
            });
        }

        let mut old: Vec<Box<[u64; 8]>> = Vec::new();
        for i in 1..=last {
            w.sync_then_write(&mut old, |current, old| {
                assert_eq!(current[0], i - 1);
                // two copies are enough: the one readers saw before `current` is back
                assert!(old.len() <= 1);
                let mut next = old.pop().unwrap_or_else(|| Box::new(*current));
                for e in next.iter_mut() {
                    *e = i;
                }
                next
            });
        }
    });
}
