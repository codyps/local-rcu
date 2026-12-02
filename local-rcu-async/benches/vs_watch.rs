//! Benchmark `local-rcu-async` against other "latest value + async change
//! notification" channels, using the same operations on each:
//!
//! * `tokio::sync::watch`: the API this crate imitates. The value sits
//!   behind a `RwLock`, and waiters are woken through a `Notify`.
//! * `postage::watch`: another runtime-agnostic watch channel. The value
//!   sits behind a `parking_lot::RwLock`. Its receiver is a stream of clones
//!   of the value, so "wait for a change" here is `recv()`, which also
//!   clones the value (a `u64` in this benchmark).
//! * `arc-swap + event-listener`: the recipe this crate packages, but with
//!   `arc_swap::ArcSwap` holding the value in place of `local-rcu`. It
//!   separates what the value store costs from what the notification costs.
//!
//! `local-rcu-async (send_box_into)` is this crate with the caller managing
//! the allocations of old values itself (see `Sender::send_box_into()`).
//! `Sender::send()` reuses them as well, so the two should be close.
//!
//! Run with `cargo bench -p local-rcu-async`.

use arc_swap::ArcSwap;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use event_listener::Event;
use std::future::Future;
use std::hint::black_box;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Waker};
use std::thread::JoinHandle;

/// The operations compared, for a channel of `u64`.
trait Watch {
    const NAME: &'static str;
    type Tx;
    type Rx: Send + 'static;

    fn channel(init: u64) -> (Self::Tx, Self::Rx);
    fn clone_rx(rx: &Self::Rx) -> Self::Rx;
    fn send(tx: &mut Self::Tx, val: u64);
    /// Read the latest value, without marking it as seen.
    fn borrow(rx: &mut Self::Rx) -> u64;
    /// Wait for an unseen value and mark it as seen.
    fn changed(rx: &mut Self::Rx) -> impl Future<Output = ()>;
}

struct LocalRcuAsync;

impl Watch for LocalRcuAsync {
    const NAME: &'static str = "local-rcu-async";
    type Tx = local_rcu_async::Sender<u64>;
    type Rx = local_rcu_async::Receiver<u64>;

    fn channel(init: u64) -> (Self::Tx, Self::Rx) {
        local_rcu_async::channel(init)
    }
    fn clone_rx(rx: &Self::Rx) -> Self::Rx {
        rx.clone()
    }
    fn send(tx: &mut Self::Tx, val: u64) {
        tx.send(val);
    }
    fn borrow(rx: &mut Self::Rx) -> u64 {
        *rx.borrow()
    }
    async fn changed(rx: &mut Self::Rx) {
        rx.changed().await.unwrap();
    }
}

/// `local-rcu-async`, with the caller reusing the allocations of the values
/// no receiver is reading anymore.
struct LocalRcuAsyncSendBox;

impl Watch for LocalRcuAsyncSendBox {
    const NAME: &'static str = "local-rcu-async (send_box_into)";
    type Tx = (local_rcu_async::Sender<u64>, Vec<Box<u64>>);
    type Rx = local_rcu_async::Receiver<u64>;

    fn channel(init: u64) -> (Self::Tx, Self::Rx) {
        let (tx, rx) = local_rcu_async::channel(init);
        ((tx, Vec::new()), rx)
    }
    fn clone_rx(rx: &Self::Rx) -> Self::Rx {
        rx.clone()
    }
    fn send((tx, spare): &mut Self::Tx, val: u64) {
        let b = match spare.pop() {
            Some(mut b) => {
                *b = val;
                b
            }
            None => Box::new(val),
        };
        tx.send_box_into(b, spare);
    }
    fn borrow(rx: &mut Self::Rx) -> u64 {
        *rx.borrow()
    }
    async fn changed(rx: &mut Self::Rx) {
        rx.changed().await.unwrap();
    }
}

struct TokioWatch;

impl Watch for TokioWatch {
    const NAME: &'static str = "tokio::sync::watch";
    type Tx = tokio::sync::watch::Sender<u64>;
    type Rx = tokio::sync::watch::Receiver<u64>;

    fn channel(init: u64) -> (Self::Tx, Self::Rx) {
        tokio::sync::watch::channel(init)
    }
    fn clone_rx(rx: &Self::Rx) -> Self::Rx {
        rx.clone()
    }
    fn send(tx: &mut Self::Tx, val: u64) {
        // (does not fail: every benchmark keeps a receiver alive)
        tx.send(val).unwrap();
    }
    fn borrow(rx: &mut Self::Rx) -> u64 {
        *rx.borrow()
    }
    async fn changed(rx: &mut Self::Rx) {
        rx.changed().await.unwrap();
    }
}

struct PostageWatch;

impl PostageWatch {
    /// A new `postage` receiver reports the current value as unseen; take
    /// it, so the receiver starts out like those of the other channels.
    fn seen(mut rx: postage::watch::Receiver<u64>) -> postage::watch::Receiver<u64> {
        use postage::stream::Stream;
        rx.try_recv().unwrap();
        rx
    }
}

impl Watch for PostageWatch {
    const NAME: &'static str = "postage::watch";
    type Tx = postage::watch::Sender<u64>;
    type Rx = postage::watch::Receiver<u64>;

    fn channel(init: u64) -> (Self::Tx, Self::Rx) {
        let (tx, rx) = postage::watch::channel_with(init);
        (tx, Self::seen(rx))
    }
    fn clone_rx(rx: &Self::Rx) -> Self::Rx {
        Self::seen(rx.clone())
    }
    fn send(tx: &mut Self::Tx, val: u64) {
        use postage::sink::Sink;
        // (does not fail: every benchmark keeps a receiver alive)
        tx.try_send(val).unwrap();
    }
    fn borrow(rx: &mut Self::Rx) -> u64 {
        *rx.borrow()
    }
    async fn changed(rx: &mut Self::Rx) {
        use postage::stream::Stream;
        rx.recv().await.unwrap();
    }
}

/// The recipe `local-rcu-async` packages (value store + version counter +
/// `event-listener`), on top of `arc-swap`.
struct ArcSwapEvent;

struct ArcSwapShared {
    val: ArcSwap<u64>,
    version: AtomicUsize,
    changed: Event,
}

struct ArcSwapRx {
    shared: Arc<ArcSwapShared>,
    seen: usize,
}

impl ArcSwapRx {
    fn take_change(&mut self) -> bool {
        let version = self.shared.version.load(Ordering::SeqCst);
        let changed = version != self.seen;
        self.seen = version;
        changed
    }
}

impl Watch for ArcSwapEvent {
    const NAME: &'static str = "arc-swap + event-listener";
    type Tx = Arc<ArcSwapShared>;
    type Rx = ArcSwapRx;

    fn channel(init: u64) -> (Self::Tx, Self::Rx) {
        let shared = Arc::new(ArcSwapShared {
            val: ArcSwap::from_pointee(init),
            version: AtomicUsize::new(0),
            changed: Event::new(),
        });
        (shared.clone(), ArcSwapRx { shared, seen: 0 })
    }
    fn clone_rx(rx: &Self::Rx) -> Self::Rx {
        ArcSwapRx {
            shared: rx.shared.clone(),
            seen: rx.seen,
        }
    }
    fn send(tx: &mut Self::Tx, val: u64) {
        tx.val.store(Arc::new(val));
        tx.version.fetch_add(1, Ordering::SeqCst);
        tx.changed.notify(usize::MAX);
    }
    fn borrow(rx: &mut Self::Rx) -> u64 {
        **rx.shared.val.load()
    }
    async fn changed(rx: &mut Self::Rx) {
        loop {
            if rx.take_change() {
                return;
            }
            let listener = rx.shared.changed.listen();
            if rx.take_change() {
                return;
            }
            listener.await;
        }
    }
}

/// Receivers on other threads that read the value in a loop until dropped.
struct ReaderLoad {
    stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl ReaderLoad {
    fn spawn<W: Watch>(n: usize, rx: &W::Rx) -> ReaderLoad {
        let stop = Arc::new(AtomicBool::new(false));
        let handles = (0..n)
            .map(|_| {
                let mut rx = W::clone_rx(rx);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        black_box(W::borrow(&mut rx));
                    }
                })
            })
            .collect();
        ReaderLoad { stop, handles }
    }
}

impl Drop for ReaderLoad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for h in self.handles.drain(..) {
            h.join().unwrap();
        }
    }
}

/// How many other threads read in a loop while the measurement runs.
const READER_LOADS: [usize; 2] = [0, 4];

/// `borrow()`: read the latest value, with the sender idle.
fn bench_borrow<W: Watch>(c: &mut Criterion) {
    let mut group = c.benchmark_group("borrow");
    for readers in READER_LOADS {
        group.bench_function(
            BenchmarkId::new(W::NAME, format!("{readers} other readers")),
            |b| {
                let (_tx, mut rx) = W::channel(0);
                let _load = ReaderLoad::spawn::<W>(readers, &rx);
                b.iter(|| black_box(W::borrow(&mut rx)));
            },
        );
    }
    group.finish();
}

/// `send()` with nobody waiting in `changed()`: the cost of publishing a
/// value while receivers read.
fn bench_send<W: Watch>(c: &mut Criterion) {
    let mut group = c.benchmark_group("send (no waiters)");
    for readers in READER_LOADS {
        group.bench_function(
            BenchmarkId::new(W::NAME, format!("{readers} readers")),
            |b| {
                let (mut tx, rx) = W::channel(0);
                let _load = ReaderLoad::spawn::<W>(readers, &rx);
                let mut i = 0u64;
                b.iter(|| {
                    i += 1;
                    W::send(&mut tx, black_box(i));
                });
            },
        );
    }
    group.finish();
}

/// One update as a receiver sees it, on a single thread: `send()`, then a
/// `changed()` that completes at once, then `borrow()`.
fn bench_send_changed<W: Watch>(c: &mut Criterion) {
    let mut group = c.benchmark_group("send + changed + borrow");
    group.bench_function(W::NAME, |b| {
        let (mut tx, mut rx) = W::channel(0);
        let mut i = 0u64;
        b.iter(|| {
            i += 1;
            W::send(&mut tx, i);
            pollster::block_on(W::changed(&mut rx));
            assert_eq!(W::borrow(&mut rx), i);
        });
    });
    group.finish();
}

const WAITERS: usize = 16;

/// Wake waiting receivers: `WAITERS` receivers are parked in `changed()`,
/// then one `send()` makes all of them complete.
///
/// Everything runs on one thread with a waker that does nothing, so this
/// measures the bookkeeping of registering and notifying waiters, not the
/// executor or thread wake-ups (which are the same for every channel).
fn bench_wake_waiters<W: Watch>(c: &mut Criterion) {
    let mut group = c.benchmark_group(format!("register + wake {WAITERS} waiters"));
    group.bench_function(W::NAME, |b| {
        let (mut tx, rx) = W::channel(0);
        let mut rxs: Vec<W::Rx> = (0..WAITERS).map(|_| W::clone_rx(&rx)).collect();
        let mut cx = Context::from_waker(Waker::noop());
        let mut i = 0u64;
        b.iter(|| {
            let mut waiting: Vec<Pin<Box<_>>> = rxs
                .iter_mut()
                .map(|rx| Box::pin(W::changed(rx)))
                .collect();
            for w in &mut waiting {
                assert!(w.as_mut().poll(&mut cx).is_pending());
            }
            i += 1;
            W::send(&mut tx, i);
            for w in &mut waiting {
                assert!(w.as_mut().poll(&mut cx).is_ready());
            }
        });
    });
    group.finish();
}

fn bench_all<W: Watch>(c: &mut Criterion) {
    bench_borrow::<W>(c);
    bench_send::<W>(c);
    bench_send_changed::<W>(c);
    bench_wake_waiters::<W>(c);
}

criterion_group!(
    benches,
    bench_all::<LocalRcuAsync>,
    bench_all::<LocalRcuAsyncSendBox>,
    bench_all::<TokioWatch>,
    bench_all::<PostageWatch>,
    bench_all::<ArcSwapEvent>,
);
criterion_main!(benches);
