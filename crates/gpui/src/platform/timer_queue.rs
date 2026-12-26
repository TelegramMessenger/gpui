use std::{
    cmp::Ordering,
    collections::BTreeMap,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

use crate::RunnableVariant;

/// Thread-safe timer queue ordered by earliest deadline, with FIFO tie-breaking and per-timer cancellation.
///
/// Overflowed deadlines (`None`) stay pending behind every finite deadline until canceled or closed.
#[doc(hidden)]
#[derive(Default)]
pub struct TimerQueue {
    state: Mutex<TimerQueueState>,
    condvar: Condvar,
}

#[derive(Default)]
struct TimerQueueState {
    pending: BTreeMap<TimerKey, RunnableVariant>,
    sequence: u64,
    closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimerKey {
    // Overflowed deadlines (`None`) stay pending behind every finite deadline.
    deadline: Option<Instant>,
    sequence: u64,
}

impl PartialOrd for TimerKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.deadline, other.deadline) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
        .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

struct CancelTimer {
    queue: Weak<TimerQueue>,
    key: TimerKey,
}

impl Drop for CancelTimer {
    fn drop(&mut self) {
        if let Some(queue) = self.queue.upgrade() {
            queue.cancel(self.key);
        }
    }
}

impl TimerQueue {
    /// Creates an empty, open timer queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Schedules `runnable` to fire after `duration`, keeping overflowed deadlines pending.
    pub fn schedule_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.schedule_at(Instant::now().checked_add(duration), runnable);
    }

    /// Schedules `runnable` to fire after `duration`, returning a handle that removes it if dropped
    /// before it fires.
    pub fn schedule_after_cancellable(
        self: &Arc<Self>,
        duration: Duration,
        runnable: RunnableVariant,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        self.schedule_at_cancellable(Instant::now().checked_add(duration), runnable)
    }

    /// Schedules `runnable` for `deadline`, or indefinitely when `deadline` is `None`.
    pub fn schedule_at(&self, deadline: Option<Instant>, runnable: RunnableVariant) {
        let _ = self.insert(deadline, runnable);
    }

    /// Schedules `runnable` for `deadline`, returning a handle that removes it if dropped before
    /// it fires.
    pub fn schedule_at_cancellable(
        self: &Arc<Self>,
        deadline: Option<Instant>,
        runnable: RunnableVariant,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        let key = self.insert(deadline, runnable)?;
        let guard = CancelTimer {
            queue: Arc::downgrade(self),
            key,
        };
        Some(Box::new(move || drop(guard)))
    }

    fn insert(&self, deadline: Option<Instant>, runnable: RunnableVariant) -> Option<TimerKey> {
        let (key, wake) = {
            let mut state = self.state.lock();
            if state.closed {
                // Canceling the runnable would panic an awaiter during shutdown.
                std::mem::forget(runnable);
                return None;
            }
            let sequence = state.sequence;
            state.sequence = state.sequence.wrapping_add(1);
            let key = TimerKey { deadline, sequence };
            state.pending.insert(key, runnable);
            let wake = deadline.is_some()
                && state
                    .pending
                    .first_key_value()
                    .is_some_and(|(first, _)| *first == key);
            (key, wake)
        };
        if wake {
            self.condvar.notify_one();
        }
        Some(key)
    }

    fn cancel(&self, key: TimerKey) -> bool {
        let (removed, wake) = {
            let mut state = self.state.lock();
            let was_earliest = key.deadline.is_some()
                && state
                    .pending
                    .first_key_value()
                    .is_some_and(|(first, _)| *first == key);
            let removed = state.pending.remove(&key);
            let next_deadline = state
                .pending
                .first_key_value()
                .and_then(|(first, _)| first.deadline);
            let wake = was_earliest && removed.is_some() && next_deadline != key.deadline;
            (removed, wake)
        };
        if wake {
            self.condvar.notify_one();
        }
        let canceled = removed.is_some();
        drop(removed);
        canceled
    }

    /// Waits for the next due timer, runs `on_pop_locked` under the queue lock, and returns it.
    pub fn wait_next(&self, on_pop_locked: impl FnOnce()) -> Option<RunnableVariant> {
        let mut state = self.state.lock();
        loop {
            if state.closed {
                return None;
            }
            let Some((&key, _)) = state.pending.first_key_value() else {
                self.condvar.wait(&mut state);
                continue;
            };
            let Some(deadline) = key.deadline else {
                self.condvar.wait(&mut state);
                continue;
            };
            if deadline > Instant::now() {
                self.condvar.wait_until(&mut state, deadline);
                continue;
            }
            let (_, runnable) = state.pending.pop_first().expect("peeked timer entry");
            on_pop_locked();
            return Some(runnable);
        }
    }

    /// Closes the queue, wakes waiters, and drops pending timers outside the queue lock.
    pub fn close(&self) {
        let pending = {
            let mut state = self.state.lock();
            state.closed = true;
            std::mem::take(&mut state.pending)
        };
        self.condvar.notify_all();
        drop(pending);
    }

    /// Drops pending timers outside the queue lock, returning how many were canceled.
    pub fn cancel_pending(&self) -> usize {
        let pending = {
            let mut state = self.state.lock();
            std::mem::take(&mut state.pending)
        };
        let canceled = pending.len();
        if canceled > 0 {
            self.condvar.notify_all();
        }
        drop(pending);
        canceled
    }

    /// Returns whether the earliest pending timer has reached its deadline.
    pub fn has_due(&self) -> bool {
        let state = self.state.lock();
        state
            .pending
            .first_key_value()
            .and_then(|(key, _)| key.deadline)
            .is_some_and(|deadline| deadline <= Instant::now())
    }

    /// Returns the number of pending timers currently queued.
    pub fn len(&self) -> usize {
        self.state.lock().pending.len()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering as AtomicOrdering},
            mpsc,
        },
        thread,
    };

    use super::*;
    use crate::RunnableMeta;

    fn runnable(action: impl FnOnce() + Send + 'static) -> RunnableVariant {
        let (runnable, task) = gpui_scheduler::RunnableBuilder::new()
            .metadata(RunnableMeta::new_with_callers_location())
            .spawn(move |_| async move { action() }, |_| {});
        task.detach();
        runnable
    }

    struct OnDrop(Option<Box<dyn FnOnce() + Send>>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(callback) = self.0.take() {
                callback();
            }
        }
    }

    fn runnable_on_drop(on_drop: impl FnOnce() + Send + 'static) -> RunnableVariant {
        let guard = OnDrop(Some(Box::new(on_drop)));
        runnable(move || {
            let _guard = guard;
        })
    }

    #[test]
    fn fires_in_deadline_order_with_fifo_tie_breaking_and_overflow_last() {
        let queue = TimerQueue::new();
        assert_eq!(queue.len(), 0);
        assert!(!queue.has_due());

        let (tx, rx) = mpsc::channel();
        let emit = |id: usize| {
            let tx = tx.clone();
            runnable(move || tx.send(id).unwrap())
        };

        let earlier = Instant::now();
        while Instant::now() <= earlier {
            thread::yield_now();
        }
        let later = Instant::now();

        queue.schedule_after(Duration::MAX, emit(99));
        queue.schedule_at(None, emit(98));
        assert!(!queue.has_due());
        assert_eq!(queue.len(), 2);

        queue.schedule_at(Some(later + Duration::from_secs(60)), emit(4));
        queue.schedule_at(Some(later), emit(2));
        queue.schedule_at(Some(later), emit(3));
        queue.schedule_at(Some(earlier), emit(1));
        assert!(queue.has_due());
        assert_eq!(queue.len(), 6);

        let mut popped_order = Vec::new();
        for _ in 0..3 {
            let mut lock_held = false;
            let runnable = queue
                .wait_next(|| {
                    lock_held = queue.state.try_lock().is_none();
                })
                .expect("due timer should pop");
            assert!(
                lock_held,
                "on_pop_locked must run while holding the queue lock"
            );
            assert!(queue.state.try_lock().is_some());
            runnable.run();
            popped_order.push(rx.try_recv().unwrap());
        }

        assert_eq!(popped_order, vec![1, 2, 3]);
        assert!(!queue.has_due());
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn wait_next_wakes_for_earlier_deadline_and_stops_on_close() {
        let queue = Arc::new(TimerQueue::default());
        queue.schedule_after(Duration::MAX, runnable(|| {}));
        queue.schedule_after(Duration::from_secs(60), runnable(|| {}));

        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let pop_after_close = Arc::new(AtomicBool::new(false));
        let worker = thread::spawn({
            let queue = queue.clone();
            let pop_after_close = pop_after_close.clone();
            move || {
                ready_tx.send(()).unwrap();
                let mut count = 0usize;
                while let Some(runnable) = queue.wait_next(|| {
                    count += 1;
                    if count > 2 {
                        pop_after_close.store(true, AtomicOrdering::SeqCst);
                    }
                }) {
                    runnable.run();
                }
                done_tx.send(count).unwrap();
            }
        });

        let timeout = Duration::from_secs(5);
        ready_rx.recv_timeout(timeout).unwrap();

        let (fired_tx, fired_rx) = mpsc::channel();
        for id in [10usize, 20usize] {
            let fired_tx = fired_tx.clone();
            queue.schedule_after(Duration::ZERO, runnable(move || fired_tx.send(id).unwrap()));
            assert_eq!(fired_rx.recv_timeout(timeout).unwrap(), id);
        }

        queue.close();
        assert_eq!(done_rx.recv_timeout(timeout).unwrap(), 2);
        worker.join().unwrap();
        assert!(!pop_after_close.load(AtomicOrdering::SeqCst));
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn cancel_pending_drops_outside_lock_and_keeps_queue_open() {
        let queue = Arc::new(TimerQueue::new());
        let reentered = Arc::new(AtomicBool::new(false));

        queue.schedule_after(Duration::MAX, runnable(|| {}));
        queue.schedule_after(
            Duration::from_secs(60),
            runnable_on_drop({
                let queue = queue.clone();
                let reentered = reentered.clone();
                move || {
                    assert!(
                        queue.state.try_lock().is_some(),
                        "pending timers must drop outside the queue lock"
                    );
                    assert_eq!(queue.len(), 0);
                    assert!(!queue.has_due());
                    reentered.store(true, AtomicOrdering::SeqCst);
                }
            }),
        );

        assert_eq!(queue.cancel_pending(), 2);
        assert!(reentered.load(AtomicOrdering::SeqCst));
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.cancel_pending(), 0);

        let ran = Arc::new(AtomicBool::new(false));
        queue.schedule_after(
            Duration::ZERO,
            runnable({
                let ran = ran.clone();
                move || ran.store(true, AtomicOrdering::SeqCst)
            }),
        );
        queue
            .wait_next(|| {})
            .expect("queue should stay open after cancel_pending")
            .run();
        assert!(ran.load(AtomicOrdering::SeqCst));
    }

    #[test]
    fn close_drops_pending_outside_lock_and_forgets_post_close_timers() {
        let queue = Arc::new(TimerQueue::new());
        let dropped_pending = Arc::new(AtomicBool::new(false));

        queue.schedule_after(
            Duration::from_secs(60),
            runnable_on_drop({
                let queue = queue.clone();
                let dropped_pending = dropped_pending.clone();
                move || {
                    assert!(
                        queue.state.try_lock().is_some(),
                        "pending timers must drop outside the queue lock"
                    );
                    assert_eq!(queue.len(), 0);
                    dropped_pending.store(true, AtomicOrdering::SeqCst);
                }
            }),
        );
        queue.schedule_at(None, runnable(|| {}));

        queue.close();
        assert!(dropped_pending.load(AtomicOrdering::SeqCst));
        assert_eq!(queue.len(), 0);

        let dropped_after_close = Arc::new(AtomicBool::new(false));
        queue.schedule_after(
            Duration::ZERO,
            runnable_on_drop({
                let dropped_after_close = dropped_after_close.clone();
                move || dropped_after_close.store(true, AtomicOrdering::SeqCst)
            }),
        );
        assert!(
            !dropped_after_close.load(AtomicOrdering::SeqCst),
            "post-close timers must be forgotten rather than dropped"
        );
        assert_eq!(queue.len(), 0);

        let mut called = false;
        assert!(queue.wait_next(|| called = true).is_none());
        assert!(!called);
    }

    #[test]
    fn canceling_timer_removes_entry_immediately_drops_outside_lock_and_prevents_wakeup() {
        let queue = Arc::new(TimerQueue::new());
        let dropped_outside_lock = Arc::new(AtomicBool::new(false));
        let fired = Arc::new(AtomicBool::new(false));

        let cancel_short = queue
            .schedule_after_cancellable(
                Duration::from_millis(30),
                runnable_on_drop({
                    let queue = queue.clone();
                    let dropped_outside_lock = dropped_outside_lock.clone();
                    move || {
                        assert!(
                            queue.state.try_lock().is_some(),
                            "canceled timer must drop outside the queue lock"
                        );
                        dropped_outside_lock.store(true, AtomicOrdering::SeqCst);
                    }
                }),
            )
            .expect("open queue returns cancel handle");
        let cancel_long = queue
            .schedule_after_cancellable(
                Duration::from_secs(60),
                runnable({
                    let fired = fired.clone();
                    move || fired.store(true, AtomicOrdering::SeqCst)
                }),
            )
            .expect("open queue returns cancel handle");
        let cancel_endless = queue
            .schedule_at_cancellable(None, runnable(|| {}))
            .expect("open queue returns cancel handle");

        assert_eq!(queue.len(), 3);

        let (ready_tx, ready_rx) = mpsc::channel();
        let (popped_tx, popped_rx) = mpsc::channel();
        let worker = thread::spawn({
            let queue = queue.clone();
            move || {
                ready_tx.send(()).unwrap();
                while let Some(runnable) = queue.wait_next(|| {}) {
                    runnable.run();
                    let _ = popped_tx.send(());
                }
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Cancel the earliest timer and the overflowed timer immediately.
        cancel_short();
        assert!(dropped_outside_lock.load(AtomicOrdering::SeqCst));
        assert_eq!(queue.len(), 2);

        // Dropping the cancel handle without calling it also cancels the entry.
        drop(cancel_endless);
        assert_eq!(queue.len(), 1);

        // Wait well past the canceled 30ms deadline: worker must not pop anything.
        assert!(popped_rx.recv_timeout(Duration::from_millis(90)).is_err());
        assert!(!fired.load(AtomicOrdering::SeqCst));

        // Canceling the remaining timer leaves the queue completely empty.
        cancel_long();
        assert_eq!(queue.len(), 0);

        // A live timer still fires normally, and calling its cancel handle afterward is a no-op.
        let (live_tx, live_rx) = mpsc::channel();
        let cancel_live = queue
            .schedule_after_cancellable(
                Duration::from_millis(5),
                runnable(move || {
                    let _ = live_tx.send(());
                }),
            )
            .expect("open queue returns cancel handle");
        live_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        popped_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_live();
        assert_eq!(queue.len(), 0);

        queue.close();
        worker.join().unwrap();
    }
}
