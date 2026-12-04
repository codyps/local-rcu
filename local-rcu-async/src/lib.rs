//! Async change notification for [`local-rcu`], in the style of
//! [`tokio::sync::watch`].
//!
//! [`local-rcu`] stores a value that is cheap to read and never blocks the
//! writer, but has no way to wait for the value to change. This crate
//! packages the recipe from the `local-rcu` README (and its
//! `examples/watch.rs`): pair the slot with an event, and signal it after
//! every write.
//!
//! * [`Sender::send()`] publishes a new value and wakes every waiting
//!   [`Receiver`].
//! * [`Receiver::changed()`] completes once a value the receiver has not
//!   seen yet is published.
//! * [`Receiver::borrow()`] / [`Receiver::borrow_and_update()`] read the
//!   latest value (a wait-free `local-rcu` read).
//!
//! The crate is runtime-agnostic: it works on any executor (tokio, smol,
//! `block_on`, ...).
//!
//! # Example
//!
//! ```
//! # pollster::block_on(async {
//! let (mut tx, mut rx) = local_rcu_async::channel("hello");
//!
//! let reader = std::thread::spawn(move || {
//!     pollster::block_on(async move {
//!         let mut seen = Vec::new();
//!         // `changed()` fails once the sender is dropped and every value
//!         // has been seen
//!         while rx.changed().await.is_ok() {
//!             seen.push(*rx.borrow_and_update());
//!         }
//!         seen
//!     })
//! });
//!
//! tx.send("world");
//! drop(tx);
//!
//! // intermediate values may be skipped, the last one never is
//! assert_eq!(reader.join().unwrap().last(), Some(&"world"));
//! # });
//! ```
//!
//! # Differences from [`tokio::sync::watch`]
//!
//! * Reads never block the sender and the sender never blocks reads: there
//!   is no lock. A value a receiver is still borrowing is kept alive until
//!   the borrow ends (see `local-rcu` for how old values are collected).
//! * There is exactly one [`Sender`], and sending needs `&mut self`.
//! * Reading needs `&mut self` on the [`Receiver`] (clone it to read from
//!   several tasks).
//! * [`Sender::send()`] cannot fail: the value is stored even if there are
//!   no receivers, and a receiver created later by [`Sender::subscribe()`]
//!   reads it.
//! * There is no `send_modify()`: values are replaced, never modified in
//!   place (readers may be looking at the current one).
//! * [`Receiver::wait_for()`] returns `()` instead of a borrow of the
//!   matching value.
//! * A borrow may return a value *newer* than the one that
//!   [`changed()`](Receiver::changed) reported; in that case the next
//!   `changed()` completes immediately even though the value it reports was
//!   already read. Treat a wake-up as "read the latest value again", not as
//!   "exactly one new value".
//!
//! `benches/vs_watch.rs` measures this crate against `tokio::sync::watch`
//! and `postage::watch` (run it with `cargo bench -p local-rcu-async`).
//!
//! [`local-rcu`]: https://crates.io/crates/local-rcu
//! [`tokio::sync::watch`]: https://docs.rs/tokio/latest/tokio/sync/watch/index.html

#![warn(missing_docs)]

mod event;

use event::Event;
use local_rcu::{ReadGuard, Reader, Writer};
#[cfg(loom)]
use loom::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::fmt;
#[cfg(not(loom))]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// Set in [`Shared::state`] once the [`Sender`] is dropped.
const CLOSED: usize = 1;
/// Added to [`Shared::state`] for every value sent (the version is stored
/// above the [`CLOSED`] bit).
const VERSION_STEP: usize = 2;

struct Shared {
    /// `version << 1 | closed`
    ///
    /// The sender changes this *after* publishing a value and *before*
    /// notifying `changed`, so a receiver that loads a version and then
    /// reads the slot gets a value at least as new as that version.
    ///
    /// All accesses are `SeqCst`: a receiver registers a listener and then
    /// loads the state, while the sender stores the state and then looks
    /// for listeners. At least one of them has to see the other.
    state: AtomicUsize,
    /// How many [`Receiver::changed()`] calls are waiting (or about to
    /// wait) on `changed`.
    ///
    /// Lets the sender skip `changed` altogether while nobody waits, which
    /// leaves a `send()` that nobody waits for without a lock to take.
    ///
    /// A receiver raises this *before* it registers its listener and loads
    /// `state`; the sender changes `state` and *then* loads this. All of
    /// these are `SeqCst`, so either the sender sees the count raised (and
    /// notifies, as it would without the count), or the receiver's load of
    /// `state` comes after the sender's change and sees it. `tests/loom.rs`
    /// model checks this.
    waiters: AtomicUsize,
    /// Notified on every change to `state`, if `waiters` is not 0.
    changed: Event,
}

impl Shared {
    fn load(&self) -> State {
        State(self.state.load(Ordering::SeqCst))
    }

    /// Is there a value newer than version `seen`?
    ///
    /// Fails if there is none and the channel is closed.
    fn has_changed(&self, seen: usize) -> Result<bool, RecvError> {
        let state = self.load();
        if state.version() != seen {
            Ok(true)
        } else if state.is_closed() {
            Err(RecvError(()))
        } else {
            Ok(false)
        }
    }

    /// If there is a value newer than version `seen`, mark it as seen and
    /// return `true`.
    fn take_change(&self, seen: &mut usize) -> Result<bool, RecvError> {
        let changed = self.has_changed(*seen)?;
        if changed {
            *seen = self.load().version();
        }
        Ok(changed)
    }

    /// Change `state`, then wake the receivers waiting in
    /// [`Receiver::changed()`].
    fn change(&self, change: impl FnOnce(&AtomicUsize)) {
        // The `waiters_load_before_state` mutant build looks for waiters
        // first, to check that a test notices. (What mutants are for: see
        // `ord` in local-rcu, and mutants.sh.)
        let early = cfg!(local_rcu_mutant = "waiters_load_before_state");
        let load = || self.waiters.load(Ordering::SeqCst);

        let before = if early { load() } else { 0 };
        change(&self.state);
        // see `Shared::waiters`
        let waiters = if early { before } else { load() };
        if waiters != 0 {
            self.changed.notify();
        }
    }
}

/// Counts one waiting [`Receiver::changed()`] in [`Shared::waiters`] until
/// dropped, which covers a `changed()` future that is cancelled.
struct Waiting<'a>(&'a Shared);

impl<'a> Waiting<'a> {
    fn new(shared: &'a Shared) -> Self {
        shared.waiters.fetch_add(1, Ordering::SeqCst);
        Waiting(shared)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy)]
struct State(usize);

impl State {
    fn version(self) -> usize {
        self.0 & !CLOSED
    }

    fn is_closed(self) -> bool {
        self.0 & CLOSED != 0
    }
}

/// Create a channel holding `init`.
///
/// The returned [`Receiver`] considers `init` seen: its first
/// [`changed()`](Receiver::changed) waits for a [`Sender::send()`].
pub fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
    let (writer, reader) = local_rcu::slot(init);
    let shared = Arc::new(Shared {
        state: AtomicUsize::new(0),
        waiters: AtomicUsize::new(0),
        changed: Event::new(),
    });
    (
        Sender {
            writer,
            shared: shared.clone(),
            spare: Vec::new(),
        },
        Receiver {
            reader,
            shared,
            seen: 0,
        },
    )
}

/// The sending half: publishes values and wakes the [`Receiver`]s.
///
/// Dropping the sender closes the channel: receivers can still read the
/// last value, and [`Receiver::changed()`] fails once they have seen it.
pub struct Sender<T> {
    writer: Writer<T>,
    shared: Arc<Shared>,
    /// Old values that no receiver is reading anymore, kept by
    /// [`Sender::send()`] for their allocations. Between calls it holds at
    /// most [`SPARE_VALUES`] of them.
    spare: Vec<Box<T>>,
}

/// How many old values [`Sender::send()`] keeps to reuse their allocations.
const SPARE_VALUES: usize = 1;

impl<T> Sender<T> {
    /// Publish `val` and wake every receiver waiting in
    /// [`Receiver::changed()`].
    ///
    /// Never blocks and never waits for receivers.
    ///
    /// # When old values are dropped
    ///
    /// A value that was replaced is dropped once no receiver is borrowing
    /// it, by a later `send()` (or when the sender is dropped). The sender
    /// also keeps one such value around to store the next value in its
    /// allocation, and that one is dropped by the `send()` after. Use
    /// [`send_box_into()`](Sender::send_box_into) to get old values back as
    /// soon as they are free.
    pub fn send(&mut self, val: T) {
        let val = match self.spare.pop() {
            Some(mut spare) => {
                // (drops the old value)
                *spare = val;
                spare
            }
            None => Box::new(val),
        };
        self.writer.write_sync_into(val, &mut self.spare);
        // readers can release many values at once: don't hold on to them
        self.spare.truncate(SPARE_VALUES);
        self.notify();
    }

    /// Like [`send()`](Sender::send), but takes an already boxed value, and
    /// appends the old values that no receiver is reading anymore to `old`,
    /// so the caller can reuse their allocations (or drop them right away).
    ///
    /// Does not allocate, unless `old` has to grow. See
    /// [`local_rcu::Writer::write_sync_into()`].
    pub fn send_box_into(&mut self, val: Box<T>, old: &mut Vec<Box<T>>) {
        self.writer.write_sync_into(val, old);
        self.notify();
    }

    /// Tell the receivers that a value was published.
    fn notify(&self) {
        // after the write: everyone woken up reads the new value (or a
        // newer one)
        self.shared.change(|state| {
            state.fetch_add(VERSION_STEP, Ordering::SeqCst);
        });
    }

    /// Read the latest value sent.
    // named after `tokio::sync::watch::Sender::borrow()`
    #[allow(clippy::should_implement_trait)]
    pub fn borrow(&self) -> &T {
        self.writer.read()
    }

    /// Create a new receiver.
    ///
    /// It considers the current value seen: its first
    /// [`changed()`](Receiver::changed) waits for the next
    /// [`send()`](Sender::send).
    pub fn subscribe(&self) -> Receiver<T> {
        Receiver {
            reader: self.writer.reader(),
            seen: self.shared.load().version(),
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.shared.change(|state| {
            state.fetch_or(CLOSED, Ordering::SeqCst);
        });
    }
}

impl<T: fmt::Debug> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender")
            .field("value", self.borrow())
            .finish_non_exhaustive()
    }
}

/// The receiving half: reads the latest value and waits for changes.
///
/// Cloning gives a receiver for the same channel that has seen the same
/// values as the original. Each receiver tracks what it has seen by itself.
pub struct Receiver<T> {
    reader: Reader<T>,
    shared: Arc<Shared>,
    /// version of the last value marked as seen
    seen: usize,
}

impl<T> Receiver<T> {
    /// Read the latest value, without marking it as seen.
    ///
    /// Wait-free; the sender is never blocked by the returned guard, but
    /// the value it points to is kept alive until the guard is dropped.
    pub fn borrow(&mut self) -> ReadGuard<'_, T> {
        self.reader.read()
    }

    /// Read the latest value and mark it as seen: the next
    /// [`changed()`](Receiver::changed) waits for a newer one.
    ///
    /// If a value is sent while this is running, the guard may already
    /// refer to it while it is not yet marked as seen; the next `changed()`
    /// then completes immediately.
    pub fn borrow_and_update(&mut self) -> ReadGuard<'_, T> {
        // version first: the value read is at least as new as the version
        self.seen = self.shared.load().version();
        self.reader.read()
    }

    /// Mark the latest value as seen without reading it.
    pub fn mark_unchanged(&mut self) {
        self.seen = self.shared.load().version();
    }

    /// Has a value been sent that this receiver has not seen?
    ///
    /// Fails if the [`Sender`] was dropped and this receiver has seen the
    /// last value.
    pub fn has_changed(&self) -> Result<bool, RecvError> {
        self.shared.has_changed(self.seen)
    }

    /// Has the [`Sender`] been dropped?
    ///
    /// The last value can still be read.
    pub fn is_closed(&self) -> bool {
        self.shared.load().is_closed()
    }

    /// Wait for a value this receiver has not seen, and mark it as seen.
    ///
    /// Completes immediately if such a value was already sent. Use
    /// [`borrow()`](Receiver::borrow) afterwards to read it. Values are
    /// not queued: if several were sent, only the latest can be read.
    ///
    /// Fails once the [`Sender`] is dropped and this receiver has seen the
    /// last value. A value sent just before the sender was dropped is still
    /// reported first.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: if the future is dropped before it completes, no change
    /// is marked as seen, and the next call reports it.
    pub async fn changed(&mut self) -> Result<(), RecvError> {
        let shared = &*self.shared;
        if shared.take_change(&mut self.seen)? {
            return Ok(());
        }
        // Two mutant builds do a step of what follows too late, to check that
        // a test notices: `waiter_counted_late` and `listen_after_check`.
        // (What mutants are for: see `ord` in local-rcu, and mutants.sh.)
        let count_late = cfg!(local_rcu_mutant = "waiter_counted_late");
        let listen_late = cfg!(local_rcu_mutant = "listen_after_check");

        // Tell the sender that someone waits, or it does not notify at all
        // (see `Shared::waiters`). Counted until this returns or the future
        // is dropped.
        let _waiting = (!count_late).then(|| Waiting::new(shared));
        loop {
            // Register interest _before_ checking again: a notification
            // sent before the listener exists would be lost.
            let listener = (!listen_late).then(|| shared.changed.listen());
            if shared.take_change(&mut self.seen)? {
                return Ok(());
            }
            // (another guard, next to the one above: only one of the two is
            // ever `Some`)
            let _waiting_late = count_late.then(|| Waiting::new(shared));
            let listener = listener.unwrap_or_else(|| shared.changed.listen());
            listener.await;
            // Usually woken for a change: look before listening again,
            // which costs much more than this check.
            if shared.take_change(&mut self.seen)? {
                return Ok(());
            }
        }
    }

    /// Wait for a value for which `f` returns `true`, starting with the
    /// current one (seen or not). Every value checked is marked as seen.
    ///
    /// The value may be replaced as soon as this returns: a later
    /// [`borrow()`](Receiver::borrow) can return a newer value that `f`
    /// would reject. To use the matching value, copy what is needed out of
    /// it from within `f`.
    ///
    /// Fails if the [`Sender`] is dropped and `f` rejected the last value.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe in the same way as [`changed()`](Receiver::changed), but
    /// values `f` rejected before the cancellation stay marked as seen.
    pub async fn wait_for(&mut self, mut f: impl FnMut(&T) -> bool) -> Result<(), RecvError> {
        loop {
            if f(&self.borrow_and_update()) {
                return Ok(());
            }
            self.changed().await?;
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Receiver {
            reader: self.reader.clone(),
            shared: self.shared.clone(),
            seen: self.seen,
        }
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("seen", &(self.seen / VERSION_STEP))
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

/// The [`Sender`] was dropped, and the receiver has seen the last value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecvError(());

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("channel closed")
    }
}

impl std::error::Error for RecvError {}

// (not under loom: its atomics only work inside a model, see `tests/loom.rs`)
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    fn waiters<T>(rx: &Receiver<T>) -> usize {
        rx.shared.waiters.load(Ordering::SeqCst)
    }

    #[test]
    fn waiters_are_counted_only_while_pending() {
        let mut cx = Context::from_waker(Waker::noop());
        let (mut tx, mut rx) = channel(0);
        let mut rx2 = rx.clone();
        let probe = rx.clone();
        assert_eq!(waiters(&probe), 0);

        {
            let mut a = pin!(rx.changed());
            assert!(a.as_mut().poll(&mut cx).is_pending());
            assert_eq!(waiters(&probe), 1);
            {
                let mut b = pin!(rx2.changed());
                assert!(b.as_mut().poll(&mut cx).is_pending());
                assert_eq!(waiters(&probe), 2);
                // cancelled: no longer counted
            }
            assert_eq!(waiters(&probe), 1);

            tx.send(1);
            // still counted until the future is done with
            assert_eq!(a.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        }
        assert_eq!(waiters(&probe), 0);

        // a change that is already there is reported without waiting
        tx.send(2);
        assert_eq!(pin!(rx.changed()).poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(waiters(&probe), 0);

        // the closed channel as well, whether found right away or after waiting
        {
            let mut a = pin!(rx.changed());
            assert!(a.as_mut().poll(&mut cx).is_pending());
            drop(tx);
            assert!(matches!(a.as_mut().poll(&mut cx), Poll::Ready(Err(_))));
        }
        assert_eq!(waiters(&probe), 0);
    }
}
