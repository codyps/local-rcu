//! Wakes the receivers waiting in `Receiver::changed()`.
//!
//! A list of wakers behind a mutex. The sender only gets here while a receiver waits (see
//! `Shared::waiters`), so there is nothing to gain from a list that can be notified
//! without locking, and this one loom can check along with the rest (`tests/loom.rs`).

#[cfg(loom)]
use loom::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};
use slab::Slab;
use std::future::Future;
use std::pin::Pin;
#[cfg(not(loom))]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex, MutexGuard,
};
use std::task::{Context, Poll, Waker};

pub(crate) struct Event {
    /// How many times [`Event::notify()`] was called. Only changed with `wakers` locked.
    notified: AtomicUsize,
    /// The wakers of the listeners that wait for the next [`Event::notify()`], which
    /// takes all of them.
    wakers: Mutex<Slab<Waker>>,
}

impl Event {
    pub(crate) fn new() -> Self {
        Event {
            notified: AtomicUsize::new(0),
            wakers: Mutex::new(Slab::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Slab<Waker>> {
        // nothing runs with the lock held that leaves the list in a state to be afraid of
        self.wakers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A future that completes once [`Event::notify()`] is called, counting from now: a
    /// call that starts after this returns is not missed, even if the listener is only
    /// polled later.
    pub(crate) fn listen(&self) -> Listener<'_> {
        Listener {
            event: self,
            notified: self.notified.load(Ordering::SeqCst),
            key: None,
        }
    }

    /// Complete every [`Listener`] created so far.
    pub(crate) fn notify(&self) {
        // The `event_count_unlocked` mutant build counts after releasing the lock, to
        // check that a test notices. (What mutants are for: see `ord` in local-rcu, and
        // mutants.sh.)
        let count_late = cfg!(local_rcu_mutant = "event_count_unlocked");
        let count = |now: bool| {
            if now {
                self.notified.fetch_add(1, Ordering::SeqCst);
            }
        };

        let wakers = {
            let mut list = self.lock();
            count(!count_late);
            // (an empty list stays where it is, with its allocation)
            (!list.is_empty()).then(|| std::mem::take(&mut *list))
        };
        count(count_late);
        let Some(mut wakers) = wakers else { return };
        // Not with the lock held: a waker is free to poll its task right away, and that
        // task to listen again.
        for waker in wakers.drain() {
            waker.wake();
        }
        // hand the allocation back for the next round of listeners
        let mut list = self.lock();
        if list.capacity() == 0 {
            *list = wakers;
        }
    }
}

/// See [`Event::listen()`].
pub(crate) struct Listener<'a> {
    event: &'a Event,
    /// `Event::notified` when this was created
    notified: usize,
    /// Where the waker is in `Event::wakers`, if `Event::notified` is still `notified`
    /// (the `notify()` that changes it takes the waker out).
    key: Option<usize>,
}

impl Listener<'_> {
    fn is_notified(&self) -> bool {
        self.event.notified.load(Ordering::SeqCst) != self.notified
    }
}

impl Future for Listener<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // The `event_check_unlocked` mutant build looks before taking the lock, to check
        // that a test notices. (What mutants are for: see `ord` in local-rcu, and
        // mutants.sh.)
        let before = cfg!(local_rcu_mutant = "event_check_unlocked").then(|| self.is_notified());
        let mut list = self.event.lock();
        // with the lock held: `notify()` either changed this already, or finds the waker
        if before.unwrap_or_else(|| self.is_notified()) {
            return Poll::Ready(());
        }
        // dropped once the lock is released: dropping a waker runs code that is not ours
        let _replaced;
        match self.key {
            Some(key) => {
                let waker = &mut list[key];
                if !waker.will_wake(cx.waker()) {
                    _replaced = std::mem::replace(waker, cx.waker().clone());
                }
            }
            None => self.key = Some(list.insert(cx.waker().clone())),
        }
        drop(list);
        Poll::Pending
    }
}

impl Drop for Listener<'_> {
    fn drop(&mut self) {
        let Some(key) = self.key else { return };
        let mut list = self.event.lock();
        if self.is_notified() {
            return;
        }
        let waker = list.remove(key);
        drop(list);
        drop(waker);
    }
}

// (not under loom: its types only work inside a model, see `tests/loom.rs`)
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::Wake;

    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counter() -> (Arc<Count>, Waker) {
        let count = Arc::new(Count::default());
        (count.clone(), count.into())
    }

    fn woken(count: &Count) -> usize {
        count.0.load(Ordering::SeqCst)
    }

    fn waiting(event: &Event) -> usize {
        event.lock().len()
    }

    #[test]
    fn notify_completes_listeners_created_before_it() {
        let event = Event::new();
        let (count, waker) = counter();
        let mut cx = Context::from_waker(&waker);

        let mut polled = pin!(event.listen());
        assert!(polled.as_mut().poll(&mut cx).is_pending());
        // (not polled before the notification)
        let mut unpolled = pin!(event.listen());
        assert_eq!(waiting(&event), 1);

        event.notify();
        assert_eq!(woken(&count), 1);
        assert_eq!(waiting(&event), 0);
        let mut after = pin!(event.listen());

        assert!(polled.as_mut().poll(&mut cx).is_ready());
        assert!(unpolled.as_mut().poll(&mut cx).is_ready());
        assert!(after.as_mut().poll(&mut cx).is_pending());
        assert_eq!(woken(&count), 1);

        event.notify();
        assert_eq!(woken(&count), 2);
        assert!(after.as_mut().poll(&mut cx).is_ready());
    }

    #[test]
    fn notify_without_listeners() {
        let event = Event::new();
        event.notify();
        assert_eq!(waiting(&event), 0);
    }

    #[test]
    fn dropped_listener_is_not_woken() {
        let event = Event::new();
        let (count, waker) = counter();
        let mut cx = Context::from_waker(&waker);

        {
            let mut kept = pin!(event.listen());
            assert!(kept.as_mut().poll(&mut cx).is_pending());
            {
                let mut dropped = pin!(event.listen());
                assert!(dropped.as_mut().poll(&mut cx).is_pending());
                assert_eq!(waiting(&event), 2);
            }
            assert_eq!(waiting(&event), 1);

            event.notify();
            assert_eq!(woken(&count), 1);
            // dropped after the notification took its waker: nothing left to remove
        }
        assert_eq!(waiting(&event), 0);
    }

    #[test]
    fn polled_again_wakes_the_latest_waker_once() {
        let event = Event::new();
        let (first, first_waker) = counter();
        let (second, second_waker) = counter();

        let mut listener = pin!(event.listen());
        let mut cx = Context::from_waker(&first_waker);
        assert!(listener.as_mut().poll(&mut cx).is_pending());
        // the same waker again: kept
        assert!(listener.as_mut().poll(&mut cx).is_pending());
        // the task moved: its new waker replaces the old one
        let mut cx = Context::from_waker(&second_waker);
        assert!(listener.as_mut().poll(&mut cx).is_pending());
        assert_eq!(waiting(&event), 1);

        event.notify();
        assert_eq!((woken(&first), woken(&second)), (0, 1));
    }

    #[test]
    fn the_list_keeps_its_allocation() {
        let event = Event::new();
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut listener = pin!(event.listen());
            assert!(listener.as_mut().poll(&mut cx).is_pending());
            event.notify();
        }
        let capacity = event.lock().capacity();
        assert_ne!(capacity, 0);

        // also when there is nobody to wake
        event.notify();
        assert_eq!(event.lock().capacity(), capacity);
    }
}
