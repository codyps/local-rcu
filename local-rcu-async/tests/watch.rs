use local_rcu_async::{channel, RecvError};
use pollster::block_on;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;

fn poll_once<F: Future>(f: F) -> Poll<F::Output> {
    pin!(f).poll(&mut Context::from_waker(Waker::noop()))
}

#[test]
fn initial_value_is_seen() {
    let (tx, mut rx) = channel(1);
    assert_eq!(*rx.borrow(), 1);
    assert_eq!(*tx.borrow(), 1);
    assert_eq!(rx.has_changed(), Ok(false));
    assert!(poll_once(rx.changed()).is_pending());
}

#[test]
fn send_wakes_changed() {
    let (mut tx, mut rx) = channel(1);
    tx.send(2);
    assert_eq!(rx.has_changed(), Ok(true));
    assert_eq!(block_on(rx.changed()), Ok(()));
    assert_eq!(*rx.borrow(), 2);
    // reported once
    assert_eq!(rx.has_changed(), Ok(false));
    assert!(poll_once(rx.changed()).is_pending());
}

#[test]
fn pending_changed_completes_after_send() {
    let (mut tx, mut rx) = channel(1);
    let mut fut = pin!(rx.changed());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    tx.send(2);
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
}

#[test]
fn borrow_and_update_marks_seen_and_borrow_does_not() {
    let (mut tx, mut rx) = channel(1);
    tx.send(2);
    assert_eq!(*rx.borrow(), 2);
    assert_eq!(rx.has_changed(), Ok(true));
    assert_eq!(*rx.borrow_and_update(), 2);
    assert_eq!(rx.has_changed(), Ok(false));

    tx.send(3);
    rx.mark_unchanged();
    assert_eq!(rx.has_changed(), Ok(false));
    assert_eq!(*rx.borrow(), 3);
}

#[test]
fn cancelled_changed_loses_nothing() {
    let (mut tx, mut rx) = channel(1);
    assert!(poll_once(rx.changed()).is_pending());
    tx.send(2);
    assert_eq!(block_on(rx.changed()), Ok(()));
}

#[test]
fn close_is_reported_after_the_last_value() {
    let (mut tx, mut rx) = channel(1);
    tx.send(2);
    drop(tx);
    assert!(rx.is_closed());
    // the unseen value comes first
    assert_eq!(rx.has_changed(), Ok(true));
    assert_eq!(block_on(rx.changed()), Ok(()));
    assert_eq!(*rx.borrow(), 2);
    assert!(rx.has_changed().is_err());
    assert!(block_on(rx.changed()).is_err());
    // the last value stays readable
    assert_eq!(*rx.borrow_and_update(), 2);
}

#[test]
fn drop_wakes_pending_changed() {
    let (tx, mut rx) = channel(1);
    let mut fut = pin!(rx.changed());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    drop(tx);
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
}

#[test]
fn subscribe_and_clone_track_seen_separately() {
    let (mut tx, mut rx) = channel(1);
    tx.send(2);
    // a clone has seen what the original has seen
    let mut cloned = rx.clone();
    assert_eq!(cloned.has_changed(), Ok(true));
    // a new subscription starts at the current value
    let mut sub = tx.subscribe();
    assert_eq!(sub.has_changed(), Ok(false));
    assert_eq!(*sub.borrow(), 2);

    assert_eq!(block_on(rx.changed()), Ok(()));
    assert_eq!(cloned.has_changed(), Ok(true));

    tx.send(3);
    for r in [&mut rx, &mut cloned, &mut sub] {
        assert_eq!(block_on(r.changed()), Ok(()));
        assert_eq!(*r.borrow(), 3);
    }
}

#[test]
fn send_without_receivers_is_kept() {
    let (mut tx, rx) = channel(1);
    drop(rx);
    tx.send(2);
    assert_eq!(*tx.subscribe().borrow(), 2);
}

#[test]
fn send_box_into_returns_old_values() {
    let (mut tx, mut rx) = channel(1);
    let mut old = Vec::new();
    tx.send_box_into(Box::new(2), &mut old);
    assert_eq!(old, [Box::new(1)]);
    assert_eq!(*rx.borrow(), 2);
    tx.send_box_into(Box::new(3), &mut old);
    assert_eq!(old, [Box::new(1), Box::new(2)]);
    assert_eq!(block_on(rx.changed()), Ok(()));
}

/// `send()` keeps one old value for its allocation, and no more than that.
#[test]
fn send_keeps_at_most_one_old_value() {
    use std::sync::Arc;

    let vals: Vec<Arc<()>> = (0..6).map(|_| Arc::new(())).collect();
    let alive = |vals: &[Arc<()>]| vals.iter().filter(|v| Arc::strong_count(v) > 1).count();

    let (mut tx, mut rx) = channel(vals[0].clone());
    for (i, v) in vals.iter().enumerate().skip(1) {
        tx.send(v.clone());
        // the latest value is the one receivers read
        assert!(Arc::ptr_eq(&rx.borrow(), v));
        // the current value, and one old one
        assert_eq!(alive(&vals), 2, "after send {i}");
    }

    // a receiver borrowing across sends holds its value back, and when it
    // lets go the sender still only keeps one
    let mut held = rx.clone();
    let guard = held.borrow();
    for v in &vals[..3] {
        tx.send(v.clone());
    }
    drop(guard);
    tx.send(vals[3].clone());
    tx.send(vals[4].clone());
    assert_eq!(alive(&vals), 2);

    drop((tx, rx, held));
    assert_eq!(alive(&vals), 0);
}

#[test]
fn wait_for_checks_the_current_value_first() {
    let (mut tx, mut rx) = channel(5);
    assert_eq!(block_on(rx.wait_for(|v| *v == 5)), Ok(()));
    assert!(poll_once(rx.wait_for(|v| *v == 6)).is_pending());
    tx.send(6);
    assert_eq!(block_on(rx.wait_for(|v| *v == 6)), Ok(()));
    // the last value is checked even if the channel is closed
    tx.send(7);
    drop(tx);
    assert_eq!(block_on(rx.wait_for(|v| *v == 7)), Ok(()));
    assert!(block_on(rx.wait_for(|v| *v == 8)).is_err());
}

#[test]
fn error_is_an_error() {
    let (tx, mut rx) = channel(());
    drop(tx);
    let e: Box<dyn std::error::Error> = Box::new(block_on(rx.changed()).unwrap_err());
    assert_eq!(e.to_string(), "channel closed");
    let _: RecvError = *e.downcast().unwrap();
}

#[test]
fn debug() {
    let (tx, rx) = channel(1);
    assert!(format!("{tx:?}").contains("value: 1"));
    assert!(format!("{rx:?}").contains("closed: false"));
}

/// Every receiver sees values in order, never misses the last one, and
/// terminates when the sender drops.
#[test]
fn threads_see_the_last_value() {
    const WRITES: u64 = if cfg!(miri) { 50 } else { 10_000 };
    const READERS: usize = 4;

    let (mut tx, rx) = channel(0u64);
    thread::scope(|s| {
        for _ in 0..READERS {
            let mut rx = rx.clone();
            s.spawn(move || {
                block_on(async move {
                    let mut last = 0;
                    while rx.changed().await.is_ok() {
                        let v = *rx.borrow_and_update();
                        assert!(v >= last, "went backwards: {last} -> {v}");
                        last = v;
                    }
                    assert_eq!(last, WRITES);
                })
            });
        }
        drop(rx);

        for i in 1..=WRITES {
            tx.send(i);
        }
        drop(tx);
    });
}

#[test]
fn wait_for_across_threads() {
    const WRITES: u64 = if cfg!(miri) { 50 } else { 10_000 };

    let (mut tx, mut rx) = channel(0u64);
    thread::scope(|s| {
        s.spawn(move || {
            let mut matched = 0;
            block_on(rx.wait_for(|v| {
                matched = *v;
                *v >= WRITES / 2
            }))
            .unwrap();
            assert!(matched >= WRITES / 2);
        });
        for i in 1..=WRITES {
            tx.send(i);
        }
    });
}
