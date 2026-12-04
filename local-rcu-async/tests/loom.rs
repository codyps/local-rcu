//! Model checks that no wake-up is lost, neither by [`Sender::send()`] skipping the
//! notification while nobody waits (see `Shared::waiters` in src/lib.rs) nor by the list
//! of wakers (src/event.rs): a `changed()` that is never woken leaves its thread blocked
//! for good, which loom reports as a deadlock.
//!
//! Run with `../loom.sh` (these build to nothing without `--cfg loom`).
#![cfg(loom)]

use local_rcu_async::channel;
use loom::future::block_on;
use loom::thread;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

/// A `send()` racing with a `changed()` that is about to wait.
#[test]
fn loom_changed_is_woken_by_concurrent_send() {
    loom::model(|| {
        let (mut tx, mut rx) = channel(0);

        let receiver = thread::spawn(move || {
            block_on(rx.changed()).unwrap();
            assert_eq!(*rx.borrow(), 1);
        });

        tx.send(1);
        // the sender is kept until the receiver is done: dropping it notifies as well,
        // which would hide a wake-up lost by `send()`
        receiver.join().unwrap();
    });
}

/// Dropping the sender racing with a `changed()` that is about to wait.
#[test]
fn loom_changed_is_woken_by_concurrent_close() {
    loom::model(|| {
        let (tx, mut rx) = channel(0);

        let receiver = thread::spawn(move || {
            block_on(rx.changed()).unwrap_err();
            assert_eq!(*rx.borrow(), 0);
        });

        drop(tx);
        receiver.join().unwrap();
    });
}

/// A `changed()` that is cancelled stops counting as a waiter at some point during the
/// `send()`; the `changed()` after it must be woken all the same.
#[test]
fn loom_changed_is_woken_after_a_cancelled_one() {
    loom::model(|| {
        let (mut tx, mut rx) = channel(0);

        let receiver = thread::spawn(move || {
            {
                let mut cancelled = pin!(rx.changed());
                let mut cx = Context::from_waker(Waker::noop());
                if let Poll::Ready(changed) = cancelled.as_mut().poll(&mut cx) {
                    // already sent
                    changed.unwrap();
                    return;
                }
            }
            block_on(rx.changed()).unwrap();
            assert_eq!(*rx.borrow(), 1);
        });

        tx.send(1);
        receiver.join().unwrap();
    });
}

/// Two receivers about to wait: one `send()` wakes both.
#[test]
fn loom_send_wakes_every_receiver() {
    loom::model(|| {
        let (mut tx, rx) = channel(0);

        let receivers = [rx.clone(), rx].map(|mut rx| {
            thread::spawn(move || {
                block_on(rx.changed()).unwrap();
                assert_eq!(*rx.borrow(), 1);
            })
        });

        tx.send(1);
        for receiver in receivers {
            receiver.join().unwrap();
        }
    });
}
