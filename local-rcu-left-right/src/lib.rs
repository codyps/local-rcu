//! `left-right` style double-buffering on top of [`local-rcu`].
//!
//! The [`local-rcu`] README describes how to get `left-right` behavior by
//! taking the previously published value back from the writer (waiting for
//! readers to vacate it) and bringing it up to date before publishing it
//! again. This crate packages that recipe behind an API that follows the
//! [`left-right`] crate:
//!
//! * [`WriteHandle::append()`] records an operation in the operation log. It
//!   never waits for readers.
//! * [`WriteHandle::publish()`] takes back the copy readers used before the
//!   previous publish (blocking until they have vacated it, as `left-right`'s
//!   `publish()` does), applies the log to it, and publishes it.
//!   [`WriteHandle::try_publish()`] does the same only if it need not wait.
//! * [`ReadHandle::enter()`] takes a wait-free read of the published copy,
//!   returning `None` once the writer is dropped (like `left-right`'s
//!   `enter()`).
//!
//! For comparison, [`WriteHandle::publish_relaxed()`] drops the left-right
//! blocking discipline: it publishes a clone of the working copy and does not
//! wait for readers when used consistently (native `local-rcu` behavior:
//! memory is bounded by what in-flight readers pin, at the cost of a
//! `T: Clone` per publish).
//!
//! # Differences from the [`left-right`] crate
//!
//! * [`ReadHandle::enter()`] takes `&mut self` (a `local-rcu` read does), so
//!   a handle gives out one guard at a time and [`WriteHandle`] does not
//!   deref to a read handle; use [`WriteHandle::read()`] instead.
//! * There is no `aliasing` module, no `Absorb::drop_first` /
//!   `Absorb::drop_second`, and no `WriteHandle::take()`: values that must be
//!   in both copies have to be `Clone`, or shared some other way.
//! * Dropping the writer is signaled to readers (`enter()` returning `None`),
//!   as in `left-right`, but it does not publish pending operations and does
//!   not wait for readers: the backing data stays alive until readers drop
//!   it. As with any closure, a reader may observe closure before observing
//!   the final published operations.
//! * There are no raw pointer accessors (`raw_handle()`,
//!   `raw_write_handle()`).
//! * This crate is **not published**; it mainly exists to benchmark the
//!   recipe against `left-right` itself (see `benches/vs_left_right.rs`).
//!
//! # Example
//!
//! ```
//! use local_rcu_left_right::Absorb;
//!
//! struct AddOp(i64);
//!
//! impl Absorb<AddOp> for i64 {
//!     fn absorb_first(&mut self, op: &mut AddOp, _other: &Self) {
//!         *self = self.wrapping_add(op.0);
//!     }
//!
//!     fn sync_with(&mut self, first: &Self) {
//!         *self = *first;
//!     }
//! }
//!
//! let (mut w, mut r) = local_rcu_left_right::new::<i64, AddOp>();
//! assert_eq!(*r.enter().unwrap(), 0);
//! w.append(AddOp(1));
//! // not published yet:
//! assert_eq!(*r.enter().unwrap(), 0);
//! w.publish();
//! assert_eq!(*r.enter().unwrap(), 1);
//! drop(w);
//! // the writer is gone: no more values will be published
//! assert!(r.enter().is_none());
//! ```
//!
//! [`left-right`]: https://crates.io/crates/left-right
//! [`local-rcu`]: local_rcu

use local_rcu::closing::{ClosingReader, ClosingWriter};
use local_rcu::ReadGuard;
use std::collections::VecDeque;
use std::fmt;

/// Apply operations to the two copies of the data structure.
///
/// Every logged operation is applied exactly twice: first to the copy that is
/// about to be published ([`absorb_first`](Absorb::absorb_first)), and one
/// publish later to the copy readers have just vacated
/// ([`absorb_second`](Absorb::absorb_second)). Both applications must have
/// the same effect: operations must be deterministic, or the two copies will
/// diverge.
///
/// This is `left_right::Absorb` without `drop_first` and `drop_second`.
pub trait Absorb<O> {
    /// Apply `op` to the first of the two copies.
    ///
    /// `other` is the other copy of the data (the one readers currently
    /// see), which has seen all operations up to the previous
    /// [`WriteHandle::publish`]: it is one publish behind.
    ///
    /// The operation is still owned by the operation log: values moved out
    /// of `op` here will not be available to
    /// [`absorb_second`](Absorb::absorb_second).
    fn absorb_first(&mut self, op: &mut O, other: &Self);

    /// Apply `op` to the second of the two copies.
    ///
    /// `other` is the other copy of the data (the one readers currently
    /// see), which has seen all operations up to the
    /// [`WriteHandle::publish`] that exposed `op`: it is one publish ahead.
    ///
    /// Defaults to calling [`absorb_first`](Absorb::absorb_first).
    fn absorb_second(&mut self, mut op: O, other: &Self) {
        Self::absorb_first(self, &mut op, other)
    }

    /// Make `self` exactly match `first`.
    ///
    /// Operations appended before the first [`WriteHandle::publish`] are not
    /// logged: they are applied directly to the first copy, using
    /// [`absorb_second`](Absorb::absorb_second). The second copy is brought
    /// up to date by one call to `sync_with` (during the second publish)
    /// rather than by replaying them.
    fn sync_with(&mut self, first: &Self);
}

/// Construct a write and read handle pair from an empty data structure,
/// mirroring `left_right::new_from_empty()`.
///
/// The second copy is a clone of the first.
pub fn new_from_empty<T, O>(t: T) -> (WriteHandle<T, O>, ReadHandle<T>)
where
    T: Absorb<O> + Clone,
{
    WriteHandle::with_copies(t.clone(), t)
}

/// Construct a write and read handle pair over `T::default()`, mirroring
/// `left_right::new()`.
///
/// Two instances made by `T::default()` must behave exactly the same. If
/// they do not, use [`new_from_empty`].
pub fn new<T, O>() -> (WriteHandle<T, O>, ReadHandle<T>)
where
    T: Absorb<O> + Default,
{
    WriteHandle::with_copies(T::default(), T::default())
}

/// A clonable handle for reading the published value (like
/// `left_right::ReadHandle`).
pub struct ReadHandle<T> {
    reader: ClosingReader<T>,
}

impl<T> Clone for ReadHandle<T> {
    fn clone(&self) -> Self {
        ReadHandle {
            reader: self.reader.clone(),
        }
    }
}

impl<T> fmt::Debug for ReadHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadHandle")
            .field("was_dropped", &self.was_dropped())
            .finish_non_exhaustive()
    }
}

impl<T> ReadHandle<T> {
    /// Wait-free read of the currently published value, or `None` if the
    /// writer has been dropped (like `left_right::ReadHandle::enter`).
    pub fn enter(&mut self) -> Option<ReadGuard<'_, T>> {
        self.reader.read()
    }

    /// Has the writer been dropped?
    pub fn is_closed(&self) -> bool {
        self.reader.is_closed()
    }

    /// Has the writer been dropped? (`left_right::ReadHandle::was_dropped`;
    /// the same as [`is_closed`](Self::is_closed).)
    pub fn was_dropped(&self) -> bool {
        self.is_closed()
    }

    /// Create a [`ReadHandleFactory`], which can be shared between threads
    /// to make read handles.
    pub fn factory(&self) -> ReadHandleFactory<T> {
        ReadHandleFactory {
            reader: self.reader.clone(),
        }
    }
}

/// Makes [`ReadHandle`]s (like `left_right::ReadHandleFactory`).
///
/// Unlike a `ReadHandle`, which needs `&mut self` to read, a factory is
/// useful behind a shared reference: each thread makes its own handle.
pub struct ReadHandleFactory<T> {
    reader: ClosingReader<T>,
}

impl<T> Clone for ReadHandleFactory<T> {
    fn clone(&self) -> Self {
        ReadHandleFactory {
            reader: self.reader.clone(),
        }
    }
}

impl<T> fmt::Debug for ReadHandleFactory<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadHandleFactory").finish_non_exhaustive()
    }
}

impl<T> ReadHandleFactory<T> {
    /// Make a new [`ReadHandle`].
    pub fn handle(&self) -> ReadHandle<T> {
        ReadHandle {
            reader: self.reader.clone(),
        }
    }
}

/// The operation log, and how far each copy is through it.
struct Log<O> {
    /// The published copy has not seen the operations from `swap_index` on;
    /// the non-published copy has seen none of them.
    oplog: VecDeque<O>,
    swap_index: usize,
    /// No publish has happened yet: operations are applied directly to the
    /// non-published copy (which no reader has ever seen) and are not logged.
    first: bool,
    /// The second copy has not been synced with the first yet.
    second: bool,
}

impl<O> Log<O> {
    /// Bring the non-published copy `alt` up to date with the log. `other`
    /// is the published copy.
    fn apply<T: Absorb<O>>(&mut self, alt: &mut T, other: &T) {
        if self.first {
            // operations were applied directly, there is nothing logged
            return;
        }

        if self.second {
            alt.sync_with(other);
            self.second = false;
        }

        // the published copy has seen these, and this copy is the last one
        // that needs them
        for op in self.oplog.drain(..self.swap_index) {
            alt.absorb_second(op, other);
        }
        // the published copy needs these later: they stay in the log
        for op in self.oplog.iter_mut() {
            alt.absorb_first(op, other);
        }
        self.swap_index = self.oplog.len();
    }
}

/// The (single) writer handle (like `left_right::WriteHandle`).
///
/// Dropping it signals to readers that no further values will be published
/// (as dropping a `left_right::WriteHandle` does). Operations that were
/// appended but not published are discarded.
pub struct WriteHandle<T, O> {
    writer: ClosingWriter<T>,
    /// The non-published copy. `None` while the copy readers used before the
    /// last publish has not been handed back by `writer` yet.
    alternate: Option<Box<T>>,
    /// Which of the values `writer` still holds is the non-published copy:
    /// its address, while `alternate` is `None`.
    ///
    /// `writer` can hold other old values as well: every
    /// [`publish_relaxed`](Self::publish_relaxed) leaves the snapshot it
    /// replaced there, for as long as a reader uses it. Those are stale and
    /// are dropped when they come back, in any number and at any time, so
    /// the copy cannot be told apart by counting what comes back.
    ///
    /// (An address rather than a pointer: it is only compared, and the
    /// handle stays `Send`. No other value handed back can have it, as the
    /// copy is not freed while `writer` holds it. Zero-sized values all
    /// have the same address, and are all the same value.)
    lent: Option<usize>,
    log: Log<O>,
    /// Where `writer` puts the values it hands back. Kept (empty) between
    /// calls so that taking a copy back does not allocate.
    returned: Vec<Box<T>>,
}

/// The address `WriteHandle::lent` identifies a value by.
fn addr_of<T>(val: &T) -> usize {
    std::ptr::from_ref(val).addr()
}

/// Take the non-published copy out of `returned`, if the writer has handed
/// it back. What else is in `returned` stays there.
fn take_lent<T>(lent: &mut Option<usize>, returned: &mut Vec<Box<T>>) -> Option<Box<T>> {
    let wanted = (*lent)?;
    let at = returned.iter().position(|val| addr_of(&**val) == wanted)?;
    *lent = None;
    Some(returned.swap_remove(at))
}

impl<T, O> fmt::Debug for WriteHandle<T, O>
where
    O: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteHandle")
            .field("oplog", &self.log.oplog)
            .field("swap_index", &self.log.swap_index)
            .field("first", &self.log.first)
            .field("second", &self.log.second)
            .finish_non_exhaustive()
    }
}

impl<T, O> WriteHandle<T, O>
where
    T: Absorb<O>,
{
    fn with_copies(published: T, alternate: T) -> (WriteHandle<T, O>, ReadHandle<T>) {
        let (writer, reader) = local_rcu::closing::slot(published);
        (
            WriteHandle {
                writer,
                alternate: Some(Box::new(alternate)),
                lent: None,
                log: Log {
                    oplog: VecDeque::new(),
                    swap_index: 0,
                    first: true,
                    second: true,
                },
                returned: Vec::new(),
            },
            ReadHandle { reader },
        )
    }

    /// Take the non-published copy back from the writer (waiting for readers
    /// to vacate it), bring it up to date and publish it. Without `wait`,
    /// does nothing and returns `false` if readers are still in that copy.
    fn swap(&mut self, wait: bool) -> bool {
        let WriteHandle {
            writer,
            alternate,
            lent,
            log,
            returned,
        } = self;

        // One call (and one lock of the slot) for all of it. It waits for
        // every old value the writer holds: the non-published copy, unless
        // it is in hand, and any snapshot `publish_relaxed()` left behind.
        let make = |other: &T, returned: &mut Vec<Box<T>>| {
            if alternate.is_none() {
                // (all old values are back, so it is among them)
                *alternate = take_lent(lent, returned);
            }
            // (in place: if an `Absorb` method panics, the copy is not lost)
            log.apply(
                alternate
                    .as_deref_mut()
                    .expect("the non-published copy is in hand"),
                other,
            );
            log.first = false;
            // `other` is replaced now, and is the non-published copy from
            // here on
            *lent = Some(addr_of(other));
            alternate.take().expect("the non-published copy is in hand")
        };
        let published = if wait {
            writer.sync_then_write(returned, make);
            true
        } else {
            writer.try_sync_then_write(returned, make)
        };

        // If no reader was in the copy that got replaced, it is back
        // already. (And when nothing was published, so is the copy we were
        // waiting for, if a concurrent reader left it just now.)
        self.reclaim();
        published
    }

    /// Sort out what the writer handed back: keep the non-published copy,
    /// if it is there, and drop the stale snapshots (see `lent`).
    fn reclaim(&mut self) {
        if self.alternate.is_none() {
            self.alternate = take_lent(&mut self.lent, &mut self.returned);
        }
        self.returned.clear();
    }

    /// Publish all appended operations to readers.
    ///
    /// Blocks until readers have vacated the copy that was published before
    /// the previous publish (so that the log can be applied to it), as
    /// `left_right::WriteHandle::publish` does.
    pub fn publish(&mut self) -> &mut Self {
        self.swap(true);
        self
    }

    /// Publish only if that does not require waiting for readers.
    ///
    /// Checks once whether readers have vacated the copy that was published
    /// before the previous publish. If they have, publishes and returns
    /// `true`. Otherwise does nothing and returns `false`.
    pub fn try_publish(&mut self) -> bool {
        self.swap(false)
    }

    /// Publish if there are operations readers have not seen.
    ///
    /// As in `left-right`, operations appended before the first publish do
    /// not count as pending (see
    /// [`has_pending_operations`](Self::has_pending_operations)).
    pub fn flush(&mut self) {
        if self.has_pending_operations() {
            self.publish();
        }
    }

    /// Are there logged operations that readers have not seen?
    ///
    /// Operations appended before the first publish are not logged, so (as
    /// in `left-right`) this is `false` until an operation is appended after
    /// the first publish.
    pub fn has_pending_operations(&self) -> bool {
        self.log.swap_index < self.log.oplog.len()
    }

    /// Append an operation to the log. It is not visible to readers until
    /// [`publish`](Self::publish).
    ///
    /// This never waits for readers.
    pub fn append(&mut self, op: O) -> &mut Self {
        self.extend(std::iter::once(op));
        self
    }

    /// Publish without taking the working copy back from readers.
    ///
    /// Instead of swapping the two copies (which requires readers to vacate
    /// one of them, as [`publish`](Self::publish) and `left-right` do), this
    /// publishes a clone of the working copy and keeps the working copy. Old
    /// snapshots that readers still examine are simply retained by the
    /// writer (as in plain `local-rcu`): memory is bounded by the values
    /// in-flight readers pin, rather than by blocking the writer.
    ///
    /// In consistent relaxed use the working copy is always in hand, so this
    /// never blocks. After a [`publish`](Self::publish) handed the working
    /// copy to readers, this takes it back first and may block once: prefer
    /// using one publish flavor consistently.
    ///
    /// Note: the clone is of the working copy, and logged operations are
    /// dropped after their first application
    /// ([`absorb_first`](Absorb::absorb_first)). If the two absorb phases
    /// differ in your implementation (as in an aliasing scheme), do not use
    /// this method.
    ///
    /// The trade: a `T: Clone` per publish, and, for large `T`, the clone
    /// cost is proportional to the size of the value.
    pub fn publish_relaxed(&mut self) -> &mut Self
    where
        T: Clone,
    {
        // (`Writer::sync()` would do, but it allocates the `Vec`s it returns
        // the copy in.)
        while self.alternate.is_none() {
            self.writer.try_sync_into(&mut self.returned);
            self.reclaim();
            if self.alternate.is_none() {
                std::thread::yield_now();
            }
        }
        let alt = self
            .alternate
            .as_deref_mut()
            .expect("the non-published copy is in hand");
        self.log.apply(alt, self.writer.read());

        let snapshot = alt.clone();
        // Writing never blocks: it hands back only values that no reader
        // uses anymore, which we drop (the working copy is canonical).
        self.writer
            .write_sync_into(Box::new(snapshot), &mut self.returned);
        self.returned.clear();

        // The published snapshot and the working copy both have every
        // operation: nothing is left to apply to either.
        self.log.oplog.clear();
        self.log.swap_index = 0;
        self.log.first = false;
        self.log.second = false;
        self
    }

    /// Read the currently published value from the writer side (no lock, no
    /// epoch bookkeeping: only the writer replaces the value).
    pub fn read(&self) -> &T {
        self.writer.read()
    }
}

impl<T, O> Extend<O> for WriteHandle<T, O>
where
    T: Absorb<O>,
{
    /// Append several operations to the log. They are not visible to
    /// readers until [`publish`](WriteHandle::publish).
    fn extend<I>(&mut self, ops: I)
    where
        I: IntoIterator<Item = O>,
    {
        if self.log.first {
            // No reader has ever seen the non-published copy: apply directly
            // (and for the last time, hence `absorb_second`) instead of
            // logging. The other copy catches up through `sync_with`.
            let alt = self
                .alternate
                .as_deref_mut()
                .expect("the non-published copy is in hand before the first publish");
            let other = self.writer.read();
            for op in ops {
                alt.absorb_second(op, other);
            }
        } else {
            self.log.oplog.extend(ops);
        }
    }
}
