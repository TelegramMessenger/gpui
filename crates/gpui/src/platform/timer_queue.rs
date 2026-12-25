use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

use crate::RunnableVariant;

/// Thread-safe min-heap timer queue ordered by earliest deadline, with FIFO tie-breaking.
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
    pending: BinaryHeap<TimerEntry>,
    sequence: u64,
    closed: bool,
}

struct TimerEntry {
    // Overflowed deadlines stay pending behind every finite deadline.
    deadline: Option<Reverse<Instant>>,
    sequence: u64,
    runnable: RunnableVariant,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TimerEntry {}

impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        let Self {
            deadline,
            sequence,
            runnable: _,
        } = self;
        let Self {
            deadline: other_deadline,
            sequence: other_sequence,
            runnable: _,
        } = other;
        deadline
            .cmp(other_deadline)
            .then_with(|| other_sequence.cmp(sequence))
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

    /// Schedules `runnable` for `deadline`, or indefinitely when `deadline` is `None`.
    pub fn schedule_at(&self, deadline: Option<Instant>, runnable: RunnableVariant) {
        let wake = {
            let mut state = self.state.lock();
            if state.closed {
                // Canceling the runnable would panic an awaiter during shutdown.
                std::mem::forget(runnable);
                return;
            }
            let deadline = deadline.map(Reverse);
            let wake = deadline > state.pending.peek().and_then(|first| first.deadline);
            let sequence = state.sequence;
            state.sequence += 1;
            state.pending.push(TimerEntry {
                deadline,
                sequence,
                runnable,
            });
            wake
        };
        if wake {
            self.condvar.notify_one();
        }
    }

    /// Waits for the next due timer, runs `on_pop_locked` under the queue lock, and returns it.
    pub fn wait_next(&self, on_pop_locked: impl FnOnce()) -> Option<RunnableVariant> {
        let mut state = self.state.lock();
        loop {
            if state.closed {
                return None;
            }
            let Some(Reverse(deadline)) = state.pending.peek().and_then(|entry| entry.deadline)
            else {
                self.condvar.wait(&mut state);
                continue;
            };
            if deadline > Instant::now() {
                self.condvar.wait_until(&mut state, deadline);
                continue;
            }
            let entry = state.pending.pop().expect("peeked timer entry");
            on_pop_locked();
            return Some(entry.runnable);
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
            .peek()
            .and_then(|entry| entry.deadline)
            .is_some_and(|Reverse(deadline)| deadline <= Instant::now())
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
}
