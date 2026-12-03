//! SPMC (single producer, multiple consumer), latest value only, wait free, deferred collection of
//! old data.
//!
//! One (1) writer provides a singe value to multiple readers. Readers _can_ see different versions
//! of the datastructure simultaniously unless other synchronization is used.
//!
//! No atomic exchange, compare-and-swap, or atomic math is used: only loads, stores and
//! fences.
//!
//! - Reading is wait free. Each read section does a `Relaxed` load and two `Release` stores
//!   of the reader's own (uncontended) epoch, one `SeqCst` fence, and one load of the shared
//!   value pointer (`Acquire`, or on Arm a `Relaxed` load followed by a `compiler_fence`:
//!   all it needs is a consume load).
//! - Writing acquires an internal mutex to scan for old values to retire. Using
//!   `write_nosync()` (which does not collect old values) is wait free: one store of the value
//!   pointer, without looking at any reader. `try_sync()` then collects in batches.
//! - Creating additional readers acquires an internal mutex & clones some `Arc`s.
//! - Returning previously written values is deferred. When using `write()`, old
//!   values are automatically examined to determine if they may still be in use
//!   by a reader. If they are definitely not in use by a reader, the old values
//!   are returned.
#[cfg(loom)]
use loom::{
    sync::{atomic, Arc, Mutex},
    thread,
};
use std::{cell::UnsafeCell, fmt, marker::PhantomData, ops::Deref, panic};
#[cfg(not(loom))]
use std::{
    sync::{atomic, Arc, Mutex},
    thread,
};

pub mod cached;

/// The orderings and fences that the safety argument rests on, each in one named place.
///
/// The comments where these are used say why none of them can be weaker. That claim is
/// tested: a build with `--cfg local_rcu_mutant="<name>"` weakens exactly one of them, and
/// `mutants.sh` checks that a test then fails (under loom for the fences, under miri's data
/// race detector for the rest). A mutant that no test catches means a test is missing, or
/// that the ordering is stronger than it has to be.
///
/// One mutant leaves out a step rather than an ordering: `no_hold_nothing`, see
/// `Reader::hold_nothing()`.
///
/// Not here: the two `Release` stores to [`ReaderState::held`]. No test fails when they are
/// `Relaxed`, and the argument does not need them. A null there orders nothing the writer
/// relies on (it then treats the reader as a plain one), and for a pointer the `SeqCst` fence
/// earlier in the same `Reader::enter()` already orders every earlier read of the reader
/// before the writer's `Acquire` load of it. They cost nothing, and stay.
///
/// Without that cfg (it is never set in a normal build) these are plain constants, and the
/// code is the same as if the orderings were written out where they are used.
mod ord {
    use super::atomic::{self, Ordering};

    /// The ordering `strong`, or `Relaxed` in the mutant build named `mutant`.
    macro_rules! weaken {
        ($mutant:literal, $strong:ident) => {
            if cfg!(local_rcu_mutant = $mutant) {
                Ordering::Relaxed
            } else {
                Ordering::$strong
            }
        };
    }

    /// `Reader::enter()`: the store that sets the flag in the reader's epoch.
    pub(crate) const ENTER_STORE: Ordering = weaken!("enter_store_relaxed", Release);
    /// `Reader::leave()`: the store that advances the reader's epoch.
    pub(crate) const LEAVE_STORE: Ordering = weaken!("leave_store_relaxed", Release);
    /// `Reader::drop()`: the store of `DEAD`.
    pub(crate) const DROP_STORE: Ordering = weaken!("drop_store_relaxed", Release);
    /// `Writer::publish()`: the store of the value pointer.
    pub(crate) const PUBLISH_STORE: Ordering = weaken!("publish_store_relaxed", Release);
    /// `Writer::scan()`: the loads of the reader epochs.
    pub(crate) const SCAN_LOAD: Ordering = weaken!("scan_load_relaxed", Acquire);
    /// `Writer::try_sync_into()` with nothing new to track: the loads of the tracked reader
    /// epochs. (A call that scans collects from the epochs `SCAN_LOAD` loaded.)
    pub(crate) const COLLECT_LOAD: Ordering = weaken!("collect_load_relaxed", Acquire);
    /// `Writer::scan()`: the load of what a reader holds.
    pub(crate) const HELD_LOAD: Ordering = weaken!("held_load_relaxed", Acquire);

    /// `Reader::enter()`: the load of the value pointer.
    ///
    /// All this load has to order is the reader's use of the value after the writer's
    /// initialization of it: what C++ calls `memory_order_consume`. Rust has no such
    /// ordering, so this is one of three things (as `crossbeam_utils::atomic::AtomicConsume`):
    ///
    /// - On Arm, a `Relaxed` load. The processor orders a load through a pointer after the
    ///   load of the pointer by itself, and `Acquire` costs an `ldar` instead of an `ldr`
    ///   there. The language does not promise this: by its rules, reading the value after a
    ///   `Relaxed` load is a data race. The `compiler_fence` keeps the compiler from moving
    ///   anything across the load; that it does not break the dependency (by guessing the
    ///   pointer, say) is an assumption.
    /// - Under loom with `--cfg local_rcu_loom_consume`, `load_consume()`, which checks that
    ///   we get by with that: the load orders nothing but accesses to the value. Only the
    ///   loom fork at <https://github.com/codyps/loom> has that method, so it is not used
    ///   for `--cfg loom` alone: a crate that depends on this one and runs its own loom
    ///   tests builds us against the loom it gets from crates.io.
    /// - Elsewhere (under miri, which holds us to the language's rules, and under any other
    ///   loom), `Acquire`. On x86 it costs the same as `Relaxed`.
    ///
    /// The `active_load_relaxed` mutant is for the last case: miri has to notice.
    #[inline(always)]
    pub(crate) fn active_load<T>(active: &atomic::AtomicPtr<T>) -> *mut T {
        #[cfg(all(loom, local_rcu_loom_consume))]
        {
            if cfg!(local_rcu_mutant = "active_load_relaxed") {
                active.load(Ordering::Relaxed)
            } else {
                active.load_consume()
            }
        }
        #[cfg(all(
            not(loom),
            not(miri),
            any(target_arch = "arm", target_arch = "aarch64")
        ))]
        {
            let val = active.load(Ordering::Relaxed);
            atomic::compiler_fence(Ordering::SeqCst);
            val
        }
        #[cfg(any(
            all(loom, not(local_rcu_loom_consume)),
            all(
                not(loom),
                any(miri, not(any(target_arch = "arm", target_arch = "aarch64")))
            )
        ))]
        {
            active.load(weaken!("active_load_relaxed", Acquire))
        }
    }

    /// The fence in `Reader::enter()`, between the epoch store and the load of the value.
    #[inline(always)]
    pub(crate) fn reader_fence() {
        if !cfg!(local_rcu_mutant = "no_reader_fence") {
            atomic::fence(Ordering::SeqCst);
        }
    }

    /// The fence in `Writer::scan()`, between publishing and the epoch scan.
    #[inline(always)]
    pub(crate) fn writer_fence() {
        if !cfg!(local_rcu_mutant = "no_writer_fence") {
            atomic::fence(Ordering::SeqCst);
        }
    }
}

/// Create a new SPMC slot containing an initial value `init_val`
pub fn slot<T>(init_val: T) -> (Writer<T>, Reader<T>) {
    let w = Writer::new(Box::new(init_val));
    let r = w.reader();
    (w, r)
}

/// Aligns (and so pads) a value to the size of a cache line, so that it never shares one with
/// anything else.
///
/// Without this, two things that different threads write to (or one writes and another reads)
/// can end up next to each other in memory. Every write then takes the cache line away from
/// the other thread: "false sharing". It costs nothing in correctness and a lot in time.
///
/// The alignment follows `crossbeam_utils::CachePadded`: 128 bytes where the hardware fetches
/// cache lines in pairs (x86_64) or where lines of that size exist (aarch64, powerpc64), 64
/// elsewhere.
#[cfg_attr(
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "powerpc64",
    ),
    repr(align(128))
)]
#[cfg_attr(
    not(any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm64ec",
        target_arch = "powerpc64",
    )),
    repr(align(64))
)]
struct CachePadded<V>(V);

impl<V> Deref for CachePadded<V> {
    type Target = V;

    fn deref(&self) -> &V {
        &self.0
    }
}

/// What a reader tells the writer about itself.
struct ReaderState {
    /// The reader's epoch: counts its read sections, with `READER_FLAG` set while it is in
    /// one, or `DEAD`.
    epoch: atomic::AtomicUsize,

    /// The one value the reader's current read section holds, if the reader has said so.
    ///
    /// A reader in a read section may normally be using *any* value that was the latest at
    /// some point since it entered: the writer cannot tell which one its load returned, or
    /// whether it has loaded at all yet. So the writer keeps all of them. A reader that is
    /// going to stay in its section (a [`cached::CachedReader`]) stores the pointer it loaded
    /// here, and from then on the writer only keeps that value for it.
    ///
    /// Rules for the reader: non-null only while in a read section, only ever the pointer
    /// loaded in that section, and cleared before the section is left. See
    /// `Writer::scan()` for why the writer can rely on it.
    ///
    /// (`()` rather than `T`: the writer only compares it.)
    held: atomic::AtomicPtr<()>,
}

/// A reader's [`ReaderState`], shared between the [`Reader`] and the writer's slab of epochs.
///
/// On a cache line of its own: the reader stores to it twice per read section. If it shared a
/// line with another reader's epoch (they are small allocations made one after the other, so
/// an allocator readily places them side by side), those readers would slow each other down
/// on every read without ever touching the same data.
type Epoch = Arc<CachePadded<ReaderState>>;

/// Epoch value stored by a reader that has been dropped.
///
/// Because epochs only ever advance by `+2` and are always even, this odd value can never be
/// produced by a live reader, so there is no risk of confusing a live reader with a dead one.
const DEAD: usize = usize::MAX;

/// Writer for a slot. Can also read the value, and create more readers
///
/// Only 1 of these per slot exists. If multiple writers are needed, wrap this
/// in a mutex. The writers then take turns, and readers are not affected by that lock:
///
/// ```
/// use std::sync::{Arc, Mutex};
/// use std::thread;
///
/// let (w, mut r) = local_rcu::slot(0u64);
/// let w = Arc::new(Mutex::new(w));
///
/// let threads: Vec<_> = (0..4)
///     .map(|_| {
///         let w = Arc::clone(&w);
///         thread::spawn(move || {
///             for _ in 0..100 {
///                 // holding the lock across the read and the write makes the increment atomic
///                 let mut w = w.lock().unwrap();
///                 let next = *w.read() + 1;
///                 w.write(Box::new(next));
///             }
///         })
///     })
///     .collect();
///
/// for t in threads {
///     t.join().unwrap();
/// }
///
/// assert_eq!(*r.read(), 400);
/// ```
pub struct Writer<T> {
    shared: Arc<Shared<T>>,
}

// If `T` is not Sync, we can't allow Writer (or Reader) to be sent to another thread, as `Writer`
// & `Reader` are essentially references.
unsafe impl<T: Send + Sync> Send for Writer<T> {}
unsafe impl<T: Send + Sync> Sync for Writer<T> {}

/// A reader (as an index into `Shared::epochs`) that may still be able to reach the values of a
/// [`Retired`] batch, with a snapshot of its epoch at the time the batch was scanned.
///
/// We track readers by slab index instead of cloning an `Arc` per tracked reader per scan:
/// - `Arc::clone`/`drop` are atomic RMWs on a cacheline the reader is actively writing (the epoch
///   and the refcount live in the same allocation), causing cacheline ping-pong between the writer
///   and readers. Tracking by index keeps the reader's cacheline RMW-free for the writer's entire
///   lifetime of the slot.
/// - It also avoids a per-write allocation when readers are busy reading.
type TrackedReader = (usize, usize);

/// The readers tracked for one [`Retired`] batch.
///
/// Usually a scan catches very few readers in a read section, and they are kept right here.
/// A `Vec` each meant an allocation for every value a reader held back. More than
/// [`TrackedReaders::INLINE`] readers do get a `Vec`: the one the scan filled, as it is.
enum TrackedReaders {
    /// The first `len` of `readers`.
    Few {
        len: u8,
        readers: [TrackedReader; TrackedReaders::INLINE],
    },
    Many(Vec<TrackedReader>),
}

impl TrackedReaders {
    const INLINE: usize = 2;

    /// The readers in `found`. A short list is copied and `found` goes back to `pool`
    /// (emptied, for the next scan); a long one is kept as it is.
    fn new(mut found: Vec<TrackedReader>, pool: &mut Vec<Vec<TrackedReader>>) -> Self {
        if found.len() > Self::INLINE {
            return TrackedReaders::Many(found);
        }
        let mut readers = [(0, 0); Self::INLINE];
        readers[..found.len()].copy_from_slice(&found);
        let len = found.len() as u8;
        found.clear();
        pool.push(found);
        TrackedReaders::Few { len, readers }
    }

    fn as_slice(&self) -> &[TrackedReader] {
        match self {
            TrackedReaders::Few { len, readers } => &readers[..usize::from(*len)],
            TrackedReaders::Many(readers) => readers,
        }
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    /// Keep the readers for which `keep` returns true.
    #[inline]
    fn retain(&mut self, mut keep: impl FnMut(&TrackedReader) -> bool) {
        match self {
            TrackedReaders::Few { len, readers } => {
                // The usual answer is "all of them": a batch that waits for a long time is
                // looked at again and again. Find that out with a plain read-only pass. (If a
                // reader does have to go, `keep` is asked about the ones before it a second
                // time below; it may answer differently, and either answer is fine then.)
                let n = usize::from(*len);
                if readers[..n].iter().all(&mut keep) {
                    return;
                }
                let mut kept = 0;
                for at in 0..n {
                    if keep(&readers[at]) {
                        readers[kept] = readers[at];
                        kept += 1;
                    }
                }
                *len = kept as u8;
            }
            TrackedReaders::Many(readers) => readers.retain(|reader| keep(reader)),
        }
    }

    /// Done with the list: its `Vec`, if it has one, goes back to `pool`.
    fn recycle(self, pool: &mut Vec<Vec<TrackedReader>>) {
        if let TrackedReaders::Many(mut readers) = self {
            readers.clear();
            pool.push(readers);
        }
    }
}

/// The values of one [`Retired`] batch. A single one, which is all `Writer::write()` ever
/// retires at a time, needs no allocation.
enum RetiredVals<T> {
    One(*mut T),
    Many(Vec<*mut T>),
}

impl<T> RetiredVals<T> {
    fn as_slice(&self) -> &[*mut T] {
        match self {
            RetiredVals::One(val) => std::slice::from_ref(val),
            RetiredVals::Many(vals) => vals,
        }
    }
}

/// Retired values that one scan of the reader epochs covers, with the readers that scan found
/// in a read section. See `Writer::track_retired()`.
///
/// `Writer::write()` scans after every value, so its batches hold one value each.
/// `Writer::write_nosync()` does not scan at all: everything it retired since the last scan
/// ends up in one batch, at the next `Writer::try_sync()` or `Writer::write()`.
///
/// The values are kept as raw pointers until they are collected. The `Box` is deliberately not
/// re-formed at retire time: creating a `Box` (or any `&mut`) from the pointer retags the
/// allocation as exclusively owned, which is undefined behavior while readers may still be
/// dereferencing the value through their `ReadGuard`s (a data race under Rust's aliasing model,
/// detected by miri). `Writer::collect_prevs()` re-forms the `Box`es only once all tracked
/// readers have been observed to leave the read section they were tracked in.
struct Retired<T> {
    vals: RetiredVals<T>,
    tracked: TrackedReaders,
}

/// State owned by the (single) writer. Kept in `Shared` (behind an `UnsafeCell`) so dropping it
/// doesn't require the writer to be alive (see `Shared::prevs`).
struct WriterState<T> {
    /// Values that have been replaced, but that no scan of the reader epochs has covered yet.
    /// Any reader may still be using them.
    unscanned: Vec<*mut T>,

    /// Batches of replaced values waiting for the readers tracked with them to move on.
    prevs: Vec<Retired<T>>,

    /// Pool of empty tracking vecs: each scan fills one, and a batch that tracks many readers
    /// keeps it until it is collected.
    pool: Vec<Vec<TrackedReader>>,

    /// Pool of empty value vecs, for the batches of more than one value.
    val_pool: Vec<Vec<*mut T>>,

    /// Scratch space for `Writer::track_retired()`, empty between calls: readers found in a
    /// read section that have said which value they hold (slab index, epoch, value).
    holders: Vec<(usize, usize, *mut T)>,

    /// Scratch space for `Writer::scan()`: the readers it found in a read section (slab index,
    /// epoch), by slab index. Only meaningful between a scan and the end of that call, which
    /// may hand the `Vec` itself to a new batch (see `Writer::track_retired()`).
    in_section: Vec<TrackedReader>,

    /// Scratch space for `Writer::scan()`, filled only when the slot has `CachedReader`s: the
    /// `ReaderState::held` of each reader in `in_section`, in the same order (stale otherwise).
    in_section_held: Vec<*mut ()>,

    /// Scratch space for `Writer::scan_collect_track()`, by slab index: the epoch the scan saw
    /// for each reader in `in_section`, and 0 everywhere else (0 has no `READER_FLAG`, so it
    /// is never a tracked epoch). Only the entries of `in_section` are ever set, and they are
    /// put back to 0 before that call returns, so keeping it costs nothing for idle readers.
    /// Its length is the highest slab index found in a section so far, plus one.
    scanned_epoch: Vec<usize>,

    /// Set when a `DEAD` epoch has been observed and the epoch slab needs a sweep to recycle
    /// dropped readers.
    saw_dead: bool,
}

impl<T> Drop for WriterState<T> {
    fn drop(&mut self) {
        // Free retired values that were never collected (eg the writer was dropped, or
        // `write_nosync()` was used without a later `try_sync()`).
        //
        // SAFETY: `WriterState` is dropped only when the containing `Shared` is, which requires
        // the `Arc` refcount held by every `Writer` and `Reader` to reach zero. Every
        // `ReadGuard` borrows its `Reader`, so no guard (and no `&T` into these values) can
        // exist by then, and the `Release`/`Acquire` ordering on the final `Arc` decrements
        // makes the readers' last accesses happen-before this drop.
        let batched = self.prevs.iter().flat_map(|batch| batch.vals.as_slice());
        for val in self.unscanned.iter().chain(batched) {
            drop(unsafe { Box::from_raw(*val) });
        }
    }
}

/// What the writer knows about the readers of a slot. Behind `Shared::epochs`.
struct Readers {
    /// The state of every reader, see `Shared::epochs`.
    slab: slab::Slab<Epoch>,

    /// How many [`cached::CachedReader`]s exist.
    ///
    /// Only they ever set [`ReaderState::held`]. While there are none, the writer does not
    /// look at `held` at all, so a slot that only has plain readers does none of the work
    /// that exists for cached ones. A plain count rather than an atomic: it is only touched
    /// with the lock held, which creating a reader and scanning both need anyway.
    cached: usize,
}

struct Shared<T> {
    /// Value that readers are expected to read at this time.
    ///
    /// Is really a `Box<T>`, we need `AtomicPtr` so we can load/store it.
    ///
    /// On a cache line of its own: every read loads it, and it only changes when a new value
    /// is published. Next to `epochs` it would also be invalidated in every reader each time
    /// the writer locks or unlocks that mutex.
    active: CachePadded<atomic::AtomicPtr<T>>,

    /// An array of epochs, one per reader.
    ///
    /// references to each reader's epoch exist:
    ///  - one here
    ///  - one in the `Reader` itself
    ///
    /// Readers do _not_ remove themselves when dropped. Instead, they mark their epoch `DEAD`
    /// (which requires no lock), and the writer recycles the slab entry once no `prevs` entry
    /// refers to it.
    ///
    /// This is locked when a new reader is created, and when a writer is writing a new value.
    /// Contention is limited as long as we don't create readers too often and/or don't write new
    /// values too often.
    epochs: Mutex<Readers>,

    /// Previous active values along with a vec of readers, each with a snapshot of the epoch at
    /// the time _after_ the previous active value was made inactive and the index of the
    /// reader's epoch counter so we can determine what epoch that reader is at now.
    // Conceptually, this is a field in `Writer`. We place it in `Shared` to avoid having Writer
    // dropping spin. Because `Shared` is in an `Arc`, by the time drop occurs all `Reader`s will
    // have released their `ReadGuard`s, and we can safely drop the `Vec`.
    //
    // Modifying the content of the `Box<T>` is not permitted until all readers have dropped their
    // references to the `Box<T>`. This is enforced by the `ReadGuard`'s lifetime & the epoch
    // count.
    prevs: UnsafeCell<WriterState<T>>,
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        // SAFETY: no other references to `self` can exist at this point, if we've gotten this far
        // all the refs to `self.active` have been dropped because the refcount on the inner Arc
        // has dropped.
        drop(unsafe { Box::from_raw(self.active.load(atomic::Ordering::Relaxed)) })
    }
}

impl<T> Writer<T> {
    /// SAFETY: callers must have exclusive access as the single writer (`&mut self` at the public
    /// API boundary) to mutate this.
    fn state(&self) -> &WriterState<T> {
        // SAFETY: only this `Writer` can access the writer state.
        unsafe { &*self.shared.prevs.get() }
    }

    /// SAFETY: callers must have exclusive access as the single writer (`&mut self` at the public
    /// API boundary) to mutate this.
    #[allow(clippy::mut_from_ref)] // single-writer `UnsafeCell` access; see SAFETY note
    fn state_mut(&self) -> &mut WriterState<T> {
        // SAFETY: only this `Writer` can access the writer state.
        unsafe { &mut *self.shared.prevs.get() }
    }

    /// Create a new `Writer` with an initial value
    ///
    /// The `Writer` can than be used to obtain one or more [`Reader`]s.
    pub fn new(init_val: Box<T>) -> Writer<T> {
        let shared = Arc::new(Shared {
            active: CachePadded(atomic::AtomicPtr::new(Box::into_raw(init_val))),
            epochs: Mutex::new(Readers {
                slab: slab::Slab::new(),
                cached: 0,
            }),
            prevs: UnsafeCell::new(WriterState {
                unscanned: Vec::new(),
                prevs: Vec::new(),
                val_pool: Vec::new(),
                holders: Vec::new(),
                in_section: Vec::new(),
                in_section_held: Vec::new(),
                scanned_epoch: Vec::new(),
                pool: Vec::new(),
                saw_dead: false,
            }),
        });

        Writer { shared }
    }

    /// Obtain a reader for the value stored by this writer
    pub fn reader(&self) -> Reader<T> {
        Reader::<T>::new(self.shared.clone())
    }

    /// Write a new value, returning any old values that are no longer in use
    ///
    /// You may get none of the old values back as readers may still exist. The next time you write
    /// (or call `try_sync()`), additional previous values are returned. Old values may be returned
    /// in any order.
    ///
    /// Whenever there is something to return, this allocates the `Vec` it comes in.
    /// [`Writer::write_sync_into()`] does not.
    pub fn write(&mut self, val: Box<T>) -> Vec<Box<T>> {
        let mut r = Vec::new();
        self.write_sync_into(val, &mut r);
        r
    }

    /// Write a new value, appending any old values that are no longer in use to `old`
    ///
    /// The same as [`Writer::write()`], except for where the old values go. A writer that
    /// keeps one `Vec` for them, and empties it between writes, writes without allocating
    /// anything but the values themselves. It can go further and reuse the `Box`es it gets
    /// back for the values it writes next:
    ///
    /// ```
    /// let (mut w, mut r) = local_rcu::slot(0u64);
    /// let mut old: Vec<Box<u64>> = Vec::new();
    ///
    /// for i in 1..=100 {
    ///     // an old value's allocation if there is one, a new one otherwise
    ///     let val = match old.pop() {
    ///         Some(mut b) => {
    ///             *b = i;
    ///             b
    ///         }
    ///         None => Box::new(i),
    ///     };
    ///     w.write_sync_into(val, &mut old);
    ///     assert_eq!(*r.read(), i);
    /// }
    /// ```
    pub fn write_sync_into(&mut self, val: Box<T>, old: &mut Vec<Box<T>>) {
        // Acquire the lock once for the whole operation: publishing, and the scan that both
        // collects old values and tracks the readers of the value we're replacing.
        let mut epochs = self.shared.epochs.lock().unwrap();

        // Publish first, then look at each reader's epoch once, for both jobs: collecting the
        // old values whose readers have moved on, and tracking the readers of the one we just
        // replaced. Each look takes the reader's cache line away from it, and the reader then
        // waits for it in the `SeqCst` fence of its next `Reader::read()`. Looking twice per
        // write (once to collect, once to track) made a reader beside a busy writer wait for
        // its epoch on nearly every read.
        self.publish(val);
        self.scan_collect_track(&epochs, old);
        Self::sweep_dead(self.state_mut(), &mut epochs.slab);
    }

    /// Read the current value in this writer.
    ///
    /// This uses a `Relaxed` load, no locking or stricter atomics are required.
    pub fn read(&self) -> &T {
        // Only we can update the value, so `Relaxed` is fine
        // SAFETY:
        // We're the only writer, and a `&mut self` is the only way to replace
        // this with a new value. As a result, the pointer can't become invalid
        // because we've bound its lifetime to `&self`.
        // There are no mutable references, because we only hand out read-only
        // refs to the readers.
        unsafe { &*self.shared.active.load(atomic::Ordering::Relaxed) }
    }

    /// Are there any old values waiting to be collected?
    ///
    /// These may or may not still have readers that are still using them. If the readers for a
    /// particular value have moved on, those old values will be returned by `try_sync()`.
    pub fn has_old_values(&self) -> bool {
        let state = self.state();
        !state.prevs.is_empty() || !state.unscanned.is_empty()
    }

    /// Check if we can release previous values and return them
    ///
    /// Does not acquire any locks except the epoch slab lock. Returns after a single scan.
    ///
    /// Values replaced by [`Writer::write_nosync()`] since the last scan are looked at here for
    /// the first time. Those that a reader may still be using come back from a later call, once
    /// every reader that was in a read section during this call has left it.
    ///
    /// If you want to wait for all readers to finish proactively, schedule work using a timer to
    /// call this periodically. This is generally not required unless you need to obtain old values
    /// for some special purpose.
    pub fn try_sync(&mut self) -> Vec<Box<T>> {
        let mut v = Vec::new();
        self.try_sync_into(&mut v);
        v
    }

    /// Check if we can release previous values, appending those we can to `old`
    ///
    /// The same as [`Writer::try_sync()`], except for where the old values go: see
    /// [`Writer::write_sync_into()`].
    pub fn try_sync_into(&mut self, old: &mut Vec<Box<T>>) {
        let mut epochs = self.shared.epochs.lock().unwrap();
        self.try_sync_locked(&epochs, old);
        Self::sweep_dead(self.state_mut(), &mut epochs.slab);
    }

    /// What [`Writer::try_sync_into()`] does with the lock: collect the old values whose
    /// readers have moved on, and track the readers of values not looked at yet.
    ///
    /// Requires `epochs` to be locked.
    fn try_sync_locked(&self, epochs: &Readers, old: &mut Vec<Box<T>>) {
        if self.state().unscanned.is_empty() {
            // Nothing new to track, so no fence and no full scan: only the readers tracked
            // for the waiting batches are looked at.
            let slab = &epochs.slab;
            let state = self.state_mut();
            Self::collect_prevs(
                &mut state.prevs,
                &mut state.pool,
                &mut state.val_pool,
                |idx, prev| {
                    // Acquire pairs with the `Release` epoch stores in `ReadGuard::drop`,
                    // `Reader::read()` (entry) and `Reader::drop`. Without it, the reader's
                    // loads from the old value are not ordered before the free, which would be
                    // a data race on the freed memory (allowed by the memory model on weakly
                    // ordered targets; not expressible by loom's interleaving model, so loom
                    // can't catch this).
                    slab.get(idx)
                        .is_some_and(|e| e.epoch.load(ord::COLLECT_LOAD) == prev)
                },
                old,
            );
        } else {
            self.scan_collect_track(epochs, old);
        }
    }

    /// Track the readers of the values retired since the last scan, and collect the waiting
    /// batches whose readers have moved on, with one look at each reader's epoch for both.
    ///
    /// Requires `epochs` to be locked, and `unscanned` not to be empty (or the fence and the
    /// scan are for nothing).
    fn scan_collect_track(&self, readers: &Readers, out: &mut Vec<Box<T>>) {
        self.scan(readers);
        let WriterState {
            prevs,
            pool,
            val_pool,
            in_section,
            scanned_epoch,
            ..
        } = self.state_mut();
        // An epoch from the scan is as good for collecting as one loaded just for that: it is
        // an `Acquire` load of the same epoch, and only later than one `collect_prevs()` could
        // have made before the scan. A tracked reader is tracked with an epoch in a read
        // section, so it is still in that section exactly when the scan found it in a section
        // with that same epoch. One whose epoch changed has left the section it was tracked
        // in, and (tracked after an earlier fence) cannot load any of the batch's values
        // again. That `publish()` already ran makes no difference: the batches waiting here
        // hold none of the values it retired.
        if in_section.is_empty() {
            // The usual case: no reader is in a read section, so every tracked reader has
            // moved on.
            Self::collect_prevs(prevs, pool, val_pool, |_, _| false, out);
        } else if !prevs.is_empty() {
            // A batch can wait through many writes (a guard held for a long time), and each
            // write asks about every reader tracked for every waiting batch: answer from a
            // table by slab index, as cheap as looking at the epoch itself.
            if let Some(&(last, _)) = in_section.last() {
                if scanned_epoch.len() <= last {
                    scanned_epoch.resize(last + 1, 0);
                }
            }
            for &(idx, v) in in_section.iter() {
                scanned_epoch[idx] = v;
            }
            Self::collect_prevs(
                prevs,
                pool,
                val_pool,
                |idx, prev| scanned_epoch.get(idx).is_some_and(|&v| v == prev),
                out,
            );
            for &(idx, _) in in_section.iter() {
                scanned_epoch[idx] = 0;
            }
        }
        self.track_retired(readers, out);
    }

    /// Scan `prevs` for batches whose readers have all moved on, collect their values into `out`.
    ///
    /// `still_in(idx, epoch)` says whether the reader at slab index `idx` is still in the read
    /// section with `epoch`, from an `Acquire` load of its epoch (see the callers).
    ///
    /// Takes the fields of `WriterState` it uses rather than all of it, so that `still_in` can
    /// borrow the others.
    ///
    /// Requires `epochs` to be locked.
    fn collect_prevs(
        prevs: &mut Vec<Retired<T>>,
        pool: &mut Vec<Vec<TrackedReader>>,
        val_pool: &mut Vec<Vec<*mut T>>,
        still_in: impl Fn(usize, usize) -> bool,
        out: &mut Vec<Box<T>>,
    ) {
        // We need to move the values out of `prevs` and into `out`. `extract_if` would work.
        // `retain_mut` doesn't unless we play some unsafe games with pointers in `prev`.
        //
        // FIXME: switch to `extract_if` once it's stable.

        let mut i = 0;
        while i < prevs.len() {
            let tracked = &mut prevs[i].tracked;
            // a reader is still in the section it was tracked in while its epoch is unchanged
            tracked.retain(|(idx, prev)| still_in(*idx, *prev));

            if tracked.is_empty() {
                let Retired { vals, tracked } = prevs.remove(i);
                // SAFETY: every reader that could have been dereferencing one of `vals` was
                // tracked by `track_retired()`, and `tracked` being empty means each has been
                // observed to leave the read section it was tracked in: the `Acquire` load behind
                // `still_in` pairs with the `Release` epoch stores in `ReadGuard::drop` and
                // `Reader::read()`, so their last access to the values happens-before this
                // point. Such a reader can never load these values again: `scan()` saw
                // it in its tracked section *after* the writer's `SeqCst` fence, so every later
                // section of that reader loads a value that replaced them (see "Re-entry" in
                // `scan()`). No guard referencing the values can exist or be created.
                // Re-forming (and later dropping) the `Box`es here is therefore race-free;
                // doing it any earlier (eg at retire time in `publish()`) would be UB (see
                // `Retired`).
                match vals {
                    RetiredVals::One(val) => out.push(unsafe { Box::from_raw(val) }),
                    RetiredVals::Many(mut vals) => {
                        out.extend(vals.drain(..).map(|val| unsafe { Box::from_raw(val) }));
                        val_pool.push(vals);
                    }
                }
                // recycle the allocation, if the batch had one
                tracked.recycle(pool);
            } else {
                i += 1;
            }
        }
    }

    /// Recycle epoch slab entries belonging to dropped readers.
    ///
    /// Requires `epochs` to be locked.
    fn sweep_dead(state: &mut WriterState<T>, epochs: &mut slab::Slab<Epoch>) {
        if !state.saw_dead {
            return;
        }
        state.saw_dead = false;

        // Indices still referenced by any prevs entry must not be recycled (a `prevs` entry
        // re-checks the epoch later).
        let referenced: Vec<usize> = {
            let mut r: Vec<usize> = state
                .prevs
                .iter()
                .flat_map(|batch| batch.tracked.as_slice().iter().map(|(i, _)| *i))
                .collect();
            r.sort_unstable();
            r.dedup();
            r
        };

        let mut to_remove = Vec::new();
        for (idx, e) in epochs.iter() {
            // Acquire pairs with the `Release` store in `Reader::drop`: the reader's last access
            // to the epoch (and its `Arc`) happens-before we drop the `Arc` in the slab.
            if e.epoch.load(atomic::Ordering::Acquire) == DEAD {
                if referenced.binary_search(&idx).is_ok() {
                    // A `prevs` entry still refers to this slot. Sweep again next time, so the
                    // slot is reclaimed once that entry is collected, even if `try_sync()` is
                    // all that runs from now on.
                    state.saw_dead = true;
                } else {
                    to_remove.push(idx);
                }
            }
        }
        for idx in to_remove {
            epochs.remove(idx);
        }
    }

    /// `try_sync()` repeatedly until all old values are collected
    ///
    /// This spins, and in general should be avoided.
    pub fn sync(&mut self) -> Vec<Box<T>> {
        let mut r = Vec::new();

        while self.has_old_values() {
            let v = self.try_sync();
            if v.is_empty() {
                // TODO: consider if there's a better way to choose how to yield
                thread::yield_now();
            } else {
                r.extend(v);
            }
        }

        r
    }

    /// Wait for all old values, then write the value `make` builds, with the lock taken once
    ///
    /// The same as [`Writer::sync()`] followed by [`Writer::write_sync_into()`], with the
    /// value to write made in between by `make`. `make` is given the current value and
    /// `old`, which by then holds every value this writer has replaced (after whatever was
    /// in it before the call): no reader can be using any of them. So a value in `old` can
    /// be updated in place and written again, which is how a writer that keeps two copies
    /// of its data and alternates between them (as the `left-right` crate does) works:
    ///
    /// ```
    /// let (mut w, mut r) = local_rcu::slot(vec![0u32]);
    /// let mut old: Vec<Box<Vec<u32>>> = Vec::new();
    ///
    /// for i in 1..=10 {
    ///     w.sync_then_write(&mut old, |current, old| {
    ///         // the copy readers saw before `current`, if it has come back already
    ///         let mut next = old.pop().unwrap_or_default();
    ///         (*next).clone_from(current);
    ///         next.push(i);
    ///         next
    ///     });
    ///     assert_eq!(r.read().len(), i as usize + 1);
    /// }
    /// ```
    ///
    /// After the write, the value it replaced is appended to `old` if no reader is using it.
    ///
    /// Like `sync()`, this waits (yielding the thread) for as long as a reader stays in a
    /// read section that started before the previous write: a reader that never leaves
    /// blocks it forever. [`Writer::try_sync_then_write()`] does not wait.
    ///
    /// `make` runs with the slot's internal lock held, so that old values are looked for and
    /// the new one is published without unlocking in between. Creating a reader for this
    /// slot (cloning one, for example) takes that lock: doing so inside `make` deadlocks.
    /// Reading through an existing reader is fine. If `make` panics, nothing is written and
    /// the writer stays usable.
    pub fn sync_then_write<F>(&mut self, old: &mut Vec<Box<T>>, make: F)
    where
        F: FnOnce(&T, &mut Vec<Box<T>>) -> Box<T>,
    {
        let written = self.sync_then_write_inner(old, make, true);
        debug_assert!(written);
    }

    /// [`Writer::sync_then_write()`], unless that would have to wait
    ///
    /// Looks once for old values. If all of them have come back, calls `make` and writes
    /// the value it returns, as `sync_then_write()` does, and returns `true`. If a reader
    /// may still be using one, returns `false`: `make` is not called and nothing is
    /// written. The old values that did come back are appended to `old` either way.
    pub fn try_sync_then_write<F>(&mut self, old: &mut Vec<Box<T>>, make: F) -> bool
    where
        F: FnOnce(&T, &mut Vec<Box<T>>) -> Box<T>,
    {
        self.sync_then_write_inner(old, make, false)
    }

    fn sync_then_write_inner<F>(&mut self, old: &mut Vec<Box<T>>, make: F, wait: bool) -> bool
    where
        F: FnOnce(&T, &mut Vec<Box<T>>) -> Box<T>,
    {
        let mut epochs = self.shared.epochs.lock().unwrap();
        loop {
            self.try_sync_locked(&epochs, old);
            if !self.has_old_values() {
                break;
            }
            if !wait {
                Self::sweep_dead(self.state_mut(), &mut epochs.slab);
                return false;
            }
            // Not with the lock held: a reader may need it (to make another reader) before
            // it leaves the read section we are waiting for.
            drop(epochs);
            thread::yield_now();
            epochs = self.shared.epochs.lock().unwrap();
        }

        // A panic in `make` must not unwind through the lock guard: that would poison the
        // lock, and with it the slot (every later write, and every new reader, would panic).
        // Nothing has been changed yet, so there is nothing else to undo.
        let made = panic::catch_unwind(panic::AssertUnwindSafe(|| make(self.read(), old)));
        let val = match made {
            Ok(val) => val,
            Err(payload) => {
                drop(epochs);
                panic::resume_unwind(payload)
            }
        };

        // every old value is back, so this scan only tracks the readers of the one replaced
        self.publish(val);
        self.scan_collect_track(&epochs, old);
        Self::sweep_dead(self.state_mut(), &mut epochs.slab);
        true
    }

    /// Write a new value, without checking if any old values are no longer in use
    ///
    /// This is wait free: one store of the value pointer, with no lock, no fence, and without
    /// looking at any reader. A writer that publishes very often disturbs its readers much less
    /// this way than with [`Writer::write()`], which reads every reader's epoch each time.
    ///
    /// The values replaced this way pile up until [`Writer::try_sync()`] (or `write()`) is
    /// called, so calling one of them now and then is required to avoid leaking old values.
    /// Everything replaced since the previous such call is then tracked as one batch: it is
    /// returned once every reader that was in a read section during that call has left it. A
    /// single reader that stays in a read section therefore holds back the whole batch, even
    /// values that were replaced while nobody was reading.
    ///
    /// In general, `Writer::write()` is a better choice.
    pub fn write_nosync(&mut self, val: Box<T>) {
        self.publish(val);
    }

    /// Publish a new value. The value it replaces is retired, but not tracked yet: that needs
    /// `track_retired()`.
    fn publish(&self, val: Box<T>) {
        // We're the only writer, so `Relaxed` is fine. We avoid a `swap`
        // because that provides extra garuntees we don't need.
        let prev = self.shared.active.load(atomic::Ordering::Relaxed);

        // Half of a Release-Acquire pair, see `Reader::read()` for the `Acquire` half. `Release`
        // ensures that `val` is fully initialized before it is exposed to other threads.
        //
        // This store (and the reader's load) does not need to be `SeqCst`. Keeping readers off
        // `prev` is the job of the fence pair in `scan()` and `Reader::read()`. Until
        // that fence, a reader entering a read section may still load `prev` (or an even older
        // value that has not been scanned for either), which is fine: none of them is freed
        // before `scan()` has looked for such readers.
        self.shared
            .active
            .store(Box::into_raw(val), ord::PUBLISH_STORE);

        // Note: `prev` stays a raw pointer here (see `Retired`): readers may still hold guards
        // dereferencing it.
        self.state_mut().unscanned.push(prev);
    }

    /// `track_retired()` for a slot that has [`cached::CachedReader`]s: readers in
    /// a read section that have said which single value they hold are only tracked for that
    /// value, which gets a batch of its own. The other readers in a read section go to
    /// `remaining_readers`, as in the plain scan.
    ///
    /// Out of line: a slot with only plain readers never gets here.
    #[cold]
    #[inline(never)]
    fn track_holders(state: &mut WriterState<T>, remaining_readers: &mut Vec<TrackedReader>) {
        // in a read section, and have said which single value they hold
        let mut holders = std::mem::take(&mut state.holders);

        // `held` as `scan()` loaded it, right after the epoch: see there for what it means
        for (&(idx, v), &held) in state.in_section.iter().zip(&state.in_section_held) {
            if held.is_null() {
                remaining_readers.push((idx, v));
            } else {
                holders.push((idx, v, held.cast::<T>()));
            }
        }

        // A holder only matters for the value it holds, and only if that value is one of those
        // retired here. Each such value gets a batch of its own, waiting for its holders and
        // for the readers that may hold anything.
        while let Some((_, _, held)) = holders.last().copied() {
            let Some(at) = state.unscanned.iter().position(|val| *val == held) else {
                // holds something that is not being retired (usually: the current value)
                holders.pop();
                continue;
            };
            let vals = RetiredVals::One(state.unscanned.swap_remove(at));
            let mut tracked = state.pool.pop().unwrap_or_default();
            tracked.extend_from_slice(remaining_readers);
            holders.retain(|(idx, v, h)| {
                if *h == held {
                    tracked.push((*idx, *v));
                }
                *h != held
            });
            let tracked = TrackedReaders::new(tracked, &mut state.pool);
            state.prevs.push(Retired { vals, tracked });
        }
        // hand the (empty) scratch space back
        state.holders = holders;
    }

    /// The writer's fence, then one `Acquire` load of every reader's epoch. The readers found
    /// in a read section go to `WriterState::in_section`.
    ///
    /// `track_retired()` decides from these which readers to track for the values retired
    /// before the fence, and `collect_prevs()` which batches to free.
    ///
    /// Requires `epochs` to be locked.
    fn scan(&self, readers: &Readers) {
        // This fence (and its counterpart in `Reader::read()`) cannot be relaxed to `Acquire`
        // and/or `Release`: reader and writer form the store-buffering (SB) litmus pattern:
        //
        //   reader: store epoch (entry); ... ; load active
        //   writer: store active;            ... ; load epochs
        //
        // With only Acquire/Release ordering, both sides may miss the other's store (each store
        // can sit in the local store buffer while the other's load executes), which would let the
        // writer conclude "no readers" and free a value the reader is about to dereference.
        // Participating in the SeqCst total order on both sides rules that out: whichever
        // side's SeqCst operation comes first in the total order forces the other side's load to
        // observe the preceding store.
        //
        // The rule behind this (C++11 [atomics.order]): if a store is sequenced before SC fence
        // X, SC fence Y is sequenced before a load of the same location, and X precedes Y in the
        // SC order, then the load sees that store or a later one. For any read section, let F_R
        // be the fence in its `Reader::read()`:
        //
        // - In flight: if F_R precedes this fence, the epoch loads below see the section's entry
        //   flag (or a later epoch). Any section that might load a retired value is therefore
        //   tracked.
        // - Re-entry: if this fence precedes F_R, the section's load of `active` sees the last
        //   store `publish()` made before this fence (or a later one), so it cannot load any
        //   of the values retired before this fence. Once the scan has seen a reader in a given
        //   section, all of that reader's later sections fall in this case. That is why
        //   `collect_prevs()` may free the batch as soon as the tracked epochs change.
        //
        // One fence serves every value in `unscanned`, however many `publish()` calls retired
        // them: the stores that replaced them are all sequenced before it, and all the argument
        // needs is that a section in the "Re-entry" case loads something newer than each.
        ord::writer_fence();

        let state = self.state_mut();
        state.in_section.clear();
        // Only a `CachedReader` ever sets `held` (and the count cannot change under us:
        // creating one needs the lock we hold), so without any the scan does not look at it,
        // and `in_section_held` is left as it is: nothing reads it then.
        let with_held = readers.cached != 0;
        if with_held {
            state.in_section_held.clear();
        }
        // `slab.iter()` goes by slab index, so `in_section` is sorted by it
        for (idx, reader) in readers.slab.iter() {
            // This must be `Acquire`, not `Relaxed`. A reader that `track_retired()` does *not*
            // track (idle, or dead) can have the values freed straight away, and so can a
            // batch whose tracked reader `collect_prevs()` sees in a later epoch: the reader's
            // earlier accesses to them must happen-before that free. The acquire provides this
            // by pairing with the `Release` epoch stores in `ReadGuard::drop`, `Reader::read()`
            // (entry) and `Reader::drop`. The fence above makes sure a reader that might still
            // load one of the values shows up here as in-section and gets tracked (see "In
            // flight").
            let v = reader.epoch.load(ord::SCAN_LOAD);
            if v == DEAD {
                state.saw_dead = true;
            } else if v & READER_FLAG != 0 {
                state.in_section.push((idx, v));
                if with_held {
                    // Loaded here, right after the epoch, rather than in a later pass over
                    // `in_section`: the reader's cache line has just come over for the epoch,
                    // and a second visit would most likely have to take it back from the
                    // reader again, slowing the reader as much as the writer.
                    //
                    // The reader is (or just was) in the read section with epoch `v`. Has it
                    // said which value that section holds?
                    //
                    // Whatever this load returns was stored during section `v` or a later one,
                    // never an earlier one: the reader clears `held` before it leaves a
                    // section, which is before the store of `v` that our `Acquire` load of the
                    // epoch synchronized with. So:
                    //
                    // - null: section `v` has not said (or the reader has since left it, or
                    //   is between sections). Assume it may hold anything, as for a plain
                    //   reader.
                    // - `p`, stored in section `v`: that section holds `p` and, by the rules
                    //   on `ReaderState::held`, never anything else. It needs none of the
                    //   other values.
                    // - `p`, stored in a later section: section `v` is over, so it needs
                    //   nothing. The later section started after our fence (we saw the reader
                    //   in `v` after it), so it is in the "Re-entry" case and cannot have
                    //   loaded a value retired before the fence: `p` is none of those, and
                    //   the reader is not tracked.
                    //
                    // In the last two cases, tracking the reader for `p` alone (with epoch
                    // `v`) is exactly right, or (third case) more than is needed.
                    //
                    // `Acquire` matters in the third case. The values section `v` used can be
                    // freed straight away then, so its reads must happen-before this point,
                    // and the epoch load above does not provide that: it saw the *entry* of
                    // `v`. Seeing a pointer stored in a later section does, as the reader left
                    // `v` before it stored it.
                    state.in_section_held.push(reader.held.load(ord::HELD_LOAD));
                }
            }
        }
    }

    /// Find the readers that may still be using the values retired before the last `scan()`,
    /// from the readers it found in a read section (`WriterState::in_section`), and track them
    /// as one batch.
    /// If there are none, the values go straight to `out`.
    ///
    /// Requires `epochs` to be locked.
    fn track_retired(&self, readers: &Readers, out: &mut Vec<Box<T>>) {
        let state = self.state_mut();
        if state.unscanned.is_empty() {
            return;
        }

        // collect the readers that may still be reading the retired values, so we can free them
        // later: those in a read section, which may be using any of the values.
        //
        // Only a `CachedReader` says which value it holds. Without any, nobody has, and the
        // scan is the plain one: no look at `held`, nothing to sort out afterwards. (The count
        // cannot change under us: creating a `CachedReader` needs the lock we hold.) Then the
        // scan's list is the one to track, as it is: it moves to the batch, and the next scan
        // fills a list from the pool.
        let mut remaining_readers = if readers.cached == 0 {
            let empty = state.pool.pop().unwrap_or_default();
            std::mem::replace(&mut state.in_section, empty)
        } else {
            let mut remaining_readers = state.pool.pop().unwrap_or_default();
            Self::track_holders(state, &mut remaining_readers);
            remaining_readers
        };

        if state.unscanned.is_empty() {
            // every value went into a batch of its own above
            remaining_readers.clear();
            state.pool.push(remaining_readers);
        } else if remaining_readers.is_empty() {
            // SAFETY: after the fence, no reader was in a read section that could be using
            // these values: the only readers in a section had said which value they hold, and
            // it is none of these. So (see "In flight" in `scan()`) no section that could have
            // loaded these values is still running, and (see "Re-entry") none can load them
            // from now on. The `Acquire` loads in `scan()` order the readers' earlier accesses
            // before this point.
            out.extend(
                state
                    .unscanned
                    .drain(..)
                    .map(|val| unsafe { Box::from_raw(val) }),
            );
            state.pool.push(remaining_readers);
        } else {
            let vals = if state.unscanned.len() == 1 {
                // the usual case, `write()`: no `Vec` for it, and `unscanned` keeps its own
                RetiredVals::One(state.unscanned.pop().expect("one value"))
            } else {
                let empty = state.val_pool.pop().unwrap_or_default();
                RetiredVals::Many(std::mem::replace(&mut state.unscanned, empty))
            };
            let tracked = TrackedReaders::new(remaining_readers, &mut state.pool);
            state.prevs.push(Retired { vals, tracked });
        }
    }
}

/// Something which can read the value, use `[Writer::reader]` to get one, or clone an existing `Reader`
pub struct Reader<T> {
    shared: Arc<Shared<T>>,
    epoch: Epoch,
    // pointer used so we get !Send/!Sync without the `unsafe impl`s below.
    _marker: PhantomData<*const T>,
}

// SAFETY: if `T` is not `Sync` (ie: if it is a RefCell or has other non-thread safe mutability),
// we can't send it between threads because we can't ensure that the reader won't mutate it.
unsafe impl<T: Send + Sync> Send for Reader<T> {}
unsafe impl<T: Send + Sync> Sync for Reader<T> {}

impl<T> Clone for Reader<T> {
    fn clone(&self) -> Reader<T> {
        Reader::<T>::new(self.shared.clone())
    }
}

impl<T> Reader<T> {
    fn new(shared: Arc<Shared<T>>) -> Reader<T> {
        let epoch = Arc::new(CachePadded(ReaderState {
            epoch: atomic::AtomicUsize::new(0),
            held: atomic::AtomicPtr::new(std::ptr::null_mut()),
        }));
        // note: the slab entry is not tied to this Reader's lifetime; it is removed by the writer
        // after we mark ourselves DEAD and no prevs entry refers to us.
        shared.epochs.lock().unwrap().slab.insert(epoch.clone());

        Reader {
            shared,
            epoch,
            _marker: PhantomData,
        }
    }

    /// Read the value
    ///
    /// To avoid leaking values, the return value of this function must be
    /// dropped.
    ///
    /// This function is conceptually an `srcu_read_lock()` and a
    /// `srcu_dereference()`. The `drop` of the return value (`ReadGuard`) is
    /// conceptually a `srcu_read_unlock()`.
    pub fn read(&mut self) -> ReadGuard<'_, T> {
        let data = self.enter();

        ReadGuard {
            reader: self,
            // SAFETY: we've told the writer (via the epoch) that we're reading
            // a value (by setting the low bit of the epoch), so it won't delete
            // the value until we update our epoch. We only update our epoch
            // when this `ReadGuard` is dropped. No `&mut`s are handed out to
            // the data while it's in the `active` slot.
            data: unsafe { &*data },
        }
    }

    /// Enter a read section and load the current value.
    ///
    /// The returned pointer stays valid until [`Reader::leave()`] is called. Callers must have
    /// exclusive use of this reader (`&mut` at the public API boundary) and must not already be
    /// in a read section.
    fn enter(&self) -> *const T {
        // `Relaxed` is enough: only this reader stores to its epoch, so it always sees its own
        // latest value.
        //
        // Note: we split this `add` up because we don't need the consistency `add` provides (we're
        // the only writer).
        let v = self.epoch.epoch.load(atomic::Ordering::Relaxed);
        assert!(v & READER_FLAG == 0);

        // NOTE: if a `ReadGuard` is leaked (eg `mem::forget`), the flag stays set and the
        // `assert!` above panics on the next `read()`; the epoch is never corrupted.
        //
        // This store must be `Release`, not `Relaxed`. The writer may free a value after
        // reading this epoch (it shows we left a tracked section, or were idle when a value
        // was retired), so our accesses in *earlier* sections must happen-before that free.
        // The `Release` in `ReadGuard::drop` does not cover this case: since C++20, a later
        // plain store from the same thread does not extend a release sequence, so a writer
        // that reads this value would not synchronize with that earlier store. (Accesses in
        // *this* section are covered by the store in `ReadGuard::drop`.)
        self.epoch.epoch.store(v | READER_FLAG, ord::ENTER_STORE);

        // Ensure the `epoch` store is visible in other threads before we read
        // `active` (so we don't free-and-reuse a value we're about to dereference).
        //
        // This is the reader half of the store-buffering (SB) pattern with the writer (see
        // `Writer::scan()`); it cannot be weakened:
        // - `Acquire`/`Release` (or an Acq/Rel fence) is insufficient: with only those, both
        //   sides may miss the other's store, which lets the writer free a value the reader is
        //   about to dereference (loom fails).
        // - A `SeqCst` store or `SeqCst` RMW (`fetch_or`) instead of the fence fails under
        //   loom, which treats `SeqCst` accesses roughly as `AcqRel`. The fence pair is
        //   something both loom and the C++ fence rules (see `Writer::scan()`) can check.
        ord::reader_fence();

        // Pairs with the `Release` store in `Writer::publish()`, so we see every write the
        // writer made to the data reachable through `data`.
        //
        // The guarantee that this load never returns a value that has been (or may be) freed
        // while we hold the guard comes from the fence above, not from this load's ordering.
        // See "In flight" and "Re-entry" in `Writer::scan()`.
        //
        // So the only thing this load orders is our use of the value after its
        // initialization, and a consume load is enough: see `ord::active_load()`.
        ord::active_load(&self.shared.active)
    }

    /// Tell the writer that the read section we are in holds `val` and nothing else, so that it
    /// stops keeping every other value for us. See [`ReaderState::held`].
    ///
    /// `val` must be the pointer [`Reader::enter()`] returned for the current read section, and
    /// the caller must not use any other value until it has left the section. It must call
    /// [`Reader::hold_nothing()`] before [`Reader::leave()`], and must have registered with
    /// [`Reader::count_cached()`]: the writer does not look for held values otherwise.
    fn hold_only(&self, val: *const T) {
        // `Release` pairs with the writer's `Acquire` load in `Writer::scan()`: a
        // writer that sees this pointer also sees that it was stored in this section.
        self.epoch
            .held
            .store(val.cast_mut().cast(), atomic::Ordering::Release);
    }

    /// Take back [`Reader::hold_only()`]. Has to happen before the read section is left: a
    /// writer that sees a later epoch must not find what an earlier section held (see
    /// `Writer::scan()`).
    fn hold_nothing(&self) {
        // The `no_hold_nothing` mutant build leaves this store out right here, to check that
        // a test notices. (What mutants are for: see the docs of `ord`, and mutants.sh.)
        if cfg!(local_rcu_mutant = "no_hold_nothing") {
            return;
        }
        self.epoch
            .held
            .store(std::ptr::null_mut(), atomic::Ordering::Release);
    }

    /// Tell the writer that one more (`by` = 1) or one fewer (`by` = -1) reader of this slot
    /// may call [`Reader::hold_only()`]. See [`Readers::cached`].
    fn count_cached(&self, by: isize) {
        // A poisoned lock only means some thread panicked while holding it; the count is a
        // plain number and stays meaningful. Not panicking matters: this runs in a `Drop`.
        let mut readers = self
            .shared
            .epochs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        readers.cached = readers.cached.wrapping_add_signed(by);
    }

    /// Leave the read section started by [`Reader::enter()`]. The pointer it returned must not
    /// be used afterwards.
    fn leave(&self) {
        // NOTE: this split operation is ok because we are the only writer (others read this value).
        // This is split into 2 operations so that better code can be generated (ie: omitting CAS
        // on archs without atomic add opcodes).
        let v = self.epoch.epoch.load(atomic::Ordering::Relaxed);
        assert!(v & READER_FLAG != 0);
        // `Release` pairs with the writer's `Acquire` epoch loads in `Writer::scan()`
        // and `Writer::try_sync_into()`, so this section's reads of the value happen-before any
        // free of it.
        //
        // `wrapping_add`: on 32-bit targets the epoch wraps after about 2^30 read sections, and
        // that must not panic when overflow checks are on. Wrapping is harmless. The writer
        // only compares epochs for equality, so an epoch that wraps back onto a snapshot just
        // keeps the tracked value alive until the epoch changes again, and the odd `DEAD`
        // value is still never reached.
        self.epoch
            .epoch
            .store(v.wrapping_add(READER_FLAG), ord::LEAVE_STORE);
        // NOTE: adding a fence(SeqCst) here speeds up loom significantly,
        // implying not having it opens up many more execution variants. This
        // implies:
        // - omitting the fence may be useful for perf
        // - omitting the fence opens up lots of ways for our code to be wrong.
    }
}

impl<T> Drop for Reader<T> {
    fn drop(&mut self) {
        // Mark our epoch as dead. The writer recycles the slab entry later, once no prevs entry
        // refers to it (see `Writer::sweep_dead()`).
        //
        // `Release` pairs with the writer's `Acquire` load, ensuring our accesses to the epoch
        // (and any old values we may still be tracked against) happen before the epoch memory is
        // reclaimed along with the `Arc`.
        //
        // Note: we don't need the lock for this: a dead-marked epoch is simply never tracked
        // again, and the slab entry keeps the epoch alive until the writer recycles it.
        self.epoch.epoch.store(DEAD, ord::DROP_STORE);
    }
}

/// Allows access to the underlying value
///
/// If this is leaked, the value it points to will also leak.
///
/// This represents a particular version of the value.
pub struct ReadGuard<'a, T> {
    reader: &'a mut Reader<T>,
    data: &'a T,
}

impl<'a, T> Deref for ReadGuard<'a, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T: fmt::Debug> fmt::Debug for ReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// Bit in a reader's epoch indicating it is currently in a read section.
///
/// We use bit 1 (value `2`) rather than bit 0 so that all naturally produced epochs are even,
/// which makes the odd [`DEAD`] sentinel unreachable by counting, structurally preventing a live
/// reader's epoch from ever being confused with a dropped reader's.
const READER_FLAG: usize = 2;

impl<'a, T> Drop for ReadGuard<'a, T> {
    fn drop(&mut self) {
        self.reader.leave();
    }
}

impl<'a, T> ReadGuard<'a, T> {
    /// Project the guard onto a part of the guarded value, keeping the read
    /// section (and thus the observed version of the value) alive.
    ///
    /// This is an associated function (like `RefCell`'s `Ref::map`) so that
    /// it is not shadowed by methods of the guarded type reachable through
    /// `Deref`.
    ///
    /// Useful to return a reference to a part of the value from a function,
    /// which is not possible with the plain guard (the guard would be
    /// dropped at the end of the function):
    ///
    /// ```
    /// use local_rcu::{MappedReadGuard, ReadGuard};
    ///
    /// struct Config {
    ///     name: String,
    /// }
    ///
    /// fn name<'a>(r: &'a mut local_rcu::Reader<Config>) -> MappedReadGuard<'a, Config, str> {
    ///     let g = r.read();
    ///     ReadGuard::map(g, |c| &c.name[..])
    /// }
    ///
    /// let (_w, mut r) = local_rcu::slot(Config { name: "local-rcu".to_owned() });
    /// assert_eq!(&*name(&mut r), "local-rcu");
    /// ```
    pub fn map<U: ?Sized, F>(orig: ReadGuard<'a, T>, f: F) -> MappedReadGuard<'a, T, U>
    where
        F: FnOnce(&T) -> &U,
    {
        MappedReadGuard {
            data: f(orig.data),
            _guard: orig,
        }
    }

    /// Like [`ReadGuard::map`], but with a fallible projection: returns the
    /// original guard unchanged when the closure returns `None` (so a miss
    /// does not end the read section).
    ///
    /// ```
    /// use std::collections::HashMap;
    ///
    /// let (_w, mut r) = local_rcu::slot(HashMap::from([("risk", 7u32)]));
    ///
    /// let g = r.read();
    /// let v = local_rcu::ReadGuard::try_map(g, |m| m.get("risk")).unwrap();
    /// assert_eq!(*v, 7);
    /// drop(v);
    ///
    /// let g = r.read();
    /// // a miss hands the un-projected guard back:
    /// let g = local_rcu::ReadGuard::try_map(g, |m| m.get("missing")).unwrap_err();
    /// assert_eq!(g.len(), 1);
    /// ```
    pub fn try_map<U: ?Sized, F>(
        orig: ReadGuard<'a, T>,
        f: F,
    ) -> Result<MappedReadGuard<'a, T, U>, ReadGuard<'a, T>>
    where
        F: FnOnce(&T) -> Option<&U>,
    {
        match f(orig.data) {
            Some(data) => Ok(MappedReadGuard { data, _guard: orig }),
            None => Err(orig),
        }
    }
}

/// A [`ReadGuard`] projected onto a part of the guarded value.
///
/// Created by [`ReadGuard::map`], [`ReadGuard::try_map`],
/// [`MappedReadGuard::map`], or [`MappedReadGuard::try_map`]. Dropping it
/// ends the read section, exactly like dropping the guard it was created
/// from: the projection borrows from the guarded value, so it cannot outlive
/// the guard keeping the read section open (which this type owns).
///
/// If this is leaked, the value it points to will also leak (as with
/// [`ReadGuard`]).
pub struct MappedReadGuard<'a, T, U: ?Sized> {
    /// Keeps the read section open (and with it, the observed version).
    _guard: ReadGuard<'a, T>,
    data: &'a U,
}

impl<'a, T, U: ?Sized> MappedReadGuard<'a, T, U> {
    /// Project the guard onto a further part of the referenced data.
    ///
    /// Like [`ReadGuard::map`], this is an associated function so it is not
    /// shadowed by methods of the referenced type reachable through `Deref`.
    pub fn map<U2: ?Sized, F>(orig: MappedReadGuard<'a, T, U>, f: F) -> MappedReadGuard<'a, T, U2>
    where
        F: FnOnce(&U) -> &U2,
    {
        MappedReadGuard {
            data: f(orig.data),
            _guard: orig._guard,
        }
    }

    /// Like [`MappedReadGuard::map`], but with a fallible projection:
    /// returns the original guard unchanged when the closure returns `None`.
    pub fn try_map<U2: ?Sized, F>(
        orig: MappedReadGuard<'a, T, U>,
        f: F,
    ) -> Result<MappedReadGuard<'a, T, U2>, MappedReadGuard<'a, T, U>>
    where
        F: FnOnce(&U) -> Option<&U2>,
    {
        match f(orig.data) {
            Some(data) => Ok(MappedReadGuard {
                data,
                _guard: orig._guard,
            }),
            None => Err(orig),
        }
    }
}

impl<'a, T, U: ?Sized> Deref for MappedReadGuard<'a, T, U> {
    type Target = U;
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T, U: ?Sized + fmt::Debug> fmt::Debug for MappedReadGuard<'_, T, U> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// An opt-in API where the writer can signal that no further values will be
/// published, detectable by readers (like `left-right`'s `enter() -> None` or
/// a channel closing).
///
/// This is a thin wrapper around the ordinary [`slot()`] / [`Writer`] /
/// [`Reader`] API: nothing about the core types changes, and readers that do
/// not use [`ClosingReader`] pay nothing. The only cost of opting in is one
/// atomic load of an otherwise uncontended flag per read, and one atomic
/// store when the writer is dropped.
///
/// ```
/// let (mut w, mut r) = local_rcu::closing::slot(0usize);
///
/// assert_eq!(*r.read().unwrap(), 0);
/// w.write(Box::new(1));
/// assert_eq!(*r.read().unwrap(), 1);
///
/// drop(w);
/// // no more values will ever be published:
/// assert!(r.read().is_none());
/// assert!(r.is_closed());
/// ```
///
/// # Semantics
///
/// - [`ClosingWriter::close()`] (or dropping the writer) sets the flag;
///   afterwards every [`ClosingReader::read()`] returns `None`.
/// - The flag is only a signal: the last published value remains valid
///   (and owned) until readers drop it, but [`ClosingReader`] does not give
///   access to it after closure. Use the plain [`Reader`] API instead if
///   readers should keep reading the last value forever.
/// - A read returning `Some` may still be in flight when the writer drops:
///   the guard stays valid, and the *next* read returns `None`.
/// - There is no guarantee that a reader observes the most recently written
///   value before it observes closure: a value published immediately before
///   the writer drops may be missed. If delivering the final value matters,
///   keep the writer alive until readers have acknowledged it (this API has
///   no per-reader version tracking, unlike `tokio::sync::watch`).
pub mod closing {
    use super::{ReadGuard, Reader, Writer};
    use std::ops::{Deref, DerefMut};
    use std::sync::{atomic, Arc};

    /// The "no more values will be published" flag shared between a
    /// [`ClosingWriter`] and all its [`ClosingReader`]s.
    struct CloseState(atomic::AtomicBool);

    impl CloseState {
        fn close(&self) {
            // `Release` so that everything the writer did (including its
            // final writes) is visible to a reader that observes the close.
            self.0.store(true, atomic::Ordering::Release);
        }

        fn is_closed(&self) -> bool {
            self.0.load(atomic::Ordering::Acquire)
        }
    }

    /// Like [`slot()`](crate::slot), but the writer's drop is observable by
    /// its readers.
    pub fn slot<T>(init_val: T) -> (ClosingWriter<T>, ClosingReader<T>) {
        let (w, r) = super::slot(init_val);
        let state = Arc::new(CloseState(atomic::AtomicBool::new(false)));

        (
            ClosingWriter {
                inner: w,
                state: state.clone(),
            },
            ClosingReader { inner: r, state },
        )
    }

    /// A [`Writer`] whose drop (or an explicit
    /// [`close()`](ClosingWriter::close)) signals readers that no further
    /// values will be published.
    ///
    /// All [`Writer`] methods are available through `Deref`/`DerefMut`.
    pub struct ClosingWriter<T> {
        inner: Writer<T>,
        state: Arc<CloseState>,
    }

    impl<T> ClosingWriter<T> {
        /// Create another reader that observes closure.
        ///
        /// (Shadows [`Writer::reader()`], which would produce a plain
        /// [`Reader`] without closure detection.)
        pub fn reader(&self) -> ClosingReader<T> {
            ClosingReader {
                inner: self.inner.reader(),
                state: self.state.clone(),
            }
        }

        /// Consume the writer, signaling readers that no further values
        /// will be published.
        ///
        /// Equivalent to dropping the writer; provided for explicitly
        /// ending a slot at a chosen point.
        pub fn close(self) {
            // `Drop` sets the flag.
        }
    }

    impl<T> Drop for ClosingWriter<T> {
        fn drop(&mut self) {
            self.state.close();
        }
    }

    impl<T> Deref for ClosingWriter<T> {
        type Target = Writer<T>;
        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    impl<T> DerefMut for ClosingWriter<T> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.inner
        }
    }

    /// A [`Reader`] that can tell when its [`ClosingWriter`] has been
    /// dropped or closed.
    ///
    /// Cloning produces another reader observing the same slot and the same
    /// close state.
    pub struct ClosingReader<T> {
        inner: Reader<T>,
        state: Arc<CloseState>,
    }

    impl<T> Clone for ClosingReader<T> {
        fn clone(&self) -> Self {
            ClosingReader {
                inner: self.inner.clone(),
                state: self.state.clone(),
            }
        }
    }

    impl<T> ClosingReader<T> {
        /// Like [`Reader::read()`], but returns `None` once the writer has
        /// been dropped or closed.
        ///
        /// The returned guard is the ordinary [`ReadGuard`] (and supports
        /// [`ReadGuard::map`](crate::ReadGuard::map) etc).
        pub fn read(&mut self) -> Option<ReadGuard<'_, T>> {
            if self.state.is_closed() {
                None
            } else {
                Some(self.inner.read())
            }
        }

        /// Has the writer been dropped or closed?
        pub fn is_closed(&self) -> bool {
            self.state.is_closed()
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tracked_readers_tests {
    use super::TrackedReaders;

    #[test]
    fn few_readers_are_kept_inline() {
        let mut pool = Vec::new();
        let mut found = Vec::with_capacity(8);
        found.extend([(1, 10), (2, 20)]);
        let mut t = TrackedReaders::new(found, &mut pool);
        assert!(matches!(t, TrackedReaders::Few { .. }));
        assert_eq!(t.as_slice(), [(1, 10), (2, 20)]);
        // the scan's vec is free for the next scan, with its capacity
        assert_eq!(pool.len(), 1);
        assert!(pool[0].is_empty() && pool[0].capacity() == 8);

        t.retain(|(idx, _)| *idx != 1);
        assert_eq!(t.as_slice(), [(2, 20)]);
        t.retain(|_| false);
        assert!(t.is_empty());
        t.recycle(&mut pool);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn many_readers_keep_the_vec() {
        let mut pool = Vec::new();
        let found = vec![(1, 10), (2, 20), (3, 30)];
        let mut t = TrackedReaders::new(found, &mut pool);
        assert!(matches!(t, TrackedReaders::Many(_)));
        assert!(pool.is_empty());

        t.retain(|(idx, _)| *idx == 3);
        assert_eq!(t.as_slice(), [(3, 30)]);
        t.retain(|_| false);
        assert!(t.is_empty());
        t.recycle(&mut pool);
        assert_eq!(pool.len(), 1);
        assert!(pool[0].is_empty() && pool[0].capacity() >= 3);
    }

    #[test]
    fn no_readers() {
        let mut pool = Vec::new();
        let t = TrackedReaders::new(Vec::new(), &mut pool);
        assert!(t.is_empty());
    }
}
