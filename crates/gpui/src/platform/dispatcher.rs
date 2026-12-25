use std::{
    sync::{Arc, atomic::AtomicBool, atomic::Ordering},
    thread,
};

use crate::{
    Priority, PriorityQueueReceiver, PriorityQueueSender, RunnableVariant, TimerQueue, profiler,
    queue::{RecvError, SendError, TryIter},
};

/// Runs a scheduled task while recording its profiler timing.
#[inline(always)]
pub fn run_runnable(runnable: RunnableVariant) {
    let location = runnable.metadata().location;
    let spawned = runnable.metadata().spawned;
    profiler::update_running_task(spawned, location);
    runnable.run();
    profiler::save_task_timing();
}

/// Returns whether a main-thread send succeeded, forgetting a closed error so a `!Send` future is
/// not dropped off the main thread during shutdown.
pub(crate) fn forget_closed<T>(result: Result<(), SendError<T>>) -> bool {
    result.map_err(std::mem::forget).is_ok()
}

/// Spawns named worker threads and a timer thread sharing `run`, returning `(sender, timers,
/// handles)` with the timer thread last.
pub fn spawn_background_threads(
    worker_prefix: &str,
    timer_name: &str,
    on_timer_pop: impl Fn() + Send + 'static,
    run: impl Fn(RunnableVariant) + Send + Sync + 'static,
) -> (
    PriorityQueueSender<RunnableVariant>,
    Arc<TimerQueue>,
    Vec<thread::JoinHandle<()>>,
) {
    const MIN_THREADS: usize = 2;
    let (sender, receiver) = PriorityQueueReceiver::new();
    let timers = Arc::new(TimerQueue::new());
    let count = thread::available_parallelism().map_or(MIN_THREADS, |n| n.get().max(MIN_THREADS));
    let run = Arc::new(run);
    let mut handles: Vec<_> = (0..count)
        .map(|i| {
            let (receiver, run) = (receiver.clone(), Arc::clone(&run));
            thread::Builder::new()
                .name(format!("{worker_prefix}-{i}"))
                .spawn(move || receiver.iter().for_each(|runnable| run(runnable)))
                .expect("failed to spawn dispatcher worker thread")
        })
        .collect();
    let thread_timers = Arc::clone(&timers);
    handles.push(
        thread::Builder::new()
            .name(timer_name.to_owned())
            .spawn(move || {
                let _close = gpui_util::defer(|| thread_timers.close());
                while let Some(runnable) = thread_timers.wait_next(|| on_timer_pop()) {
                    run(runnable);
                }
            })
            .expect("failed to spawn dispatcher timer thread"),
    );
    (sender, timers, handles)
}

/// Priority queue sender that coalesces event-loop wakeups until the receiver drains to empty.
pub struct WakeQueueSender<T> {
    sender: PriorityQueueSender<T>,
    wake_posted: Arc<AtomicBool>,
}

impl<T> WakeQueueSender<T> {
    /// Enqueues `item` and runs `wake` when no wakeup is pending, clearing the flag if it fails.
    pub fn send(
        &self,
        priority: Priority,
        item: T,
        wake: impl FnOnce() -> bool,
    ) -> Result<(), SendError<T>> {
        self.sender.send(priority, item)?;
        if !self.wake_posted.load(Ordering::Acquire)
            && !self.wake_posted.swap(true, Ordering::AcqRel)
            && !wake()
        {
            self.wake_posted.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Clears the coalesced wake flag so the next send posts a fresh wakeup.
    pub fn clear_wake(&self) {
        self.wake_posted.store(false, Ordering::Release);
    }

    /// Returns whether a wakeup is currently marked as posted.
    pub fn is_wake_posted(&self) -> bool {
        self.wake_posted.load(Ordering::Acquire)
    }
}

impl WakeQueueSender<RunnableVariant> {
    /// Enqueues a main-thread runnable and wakes the event loop, forgetting it if closed.
    pub fn send_or_forget(
        &self,
        priority: Priority,
        runnable: RunnableVariant,
        wake: impl FnOnce() -> bool,
    ) {
        forget_closed(self.send(priority, runnable, wake));
    }
}

/// Priority queue receiver paired with [`WakeQueueSender`] that disarms wakeups race-free.
pub struct WakeQueueReceiver<T> {
    receiver: PriorityQueueReceiver<T>,
    wake_posted: Arc<AtomicBool>,
}

impl<T> Clone for WakeQueueReceiver<T> {
    fn clone(&self) -> Self {
        Self {
            receiver: self.receiver.clone(),
            wake_posted: Arc::clone(&self.wake_posted),
        }
    }
}

impl<T> WakeQueueReceiver<T> {
    /// Creates a priority queue pair with coalesced wakeup signaling.
    pub fn new() -> (WakeQueueSender<T>, Self) {
        let (sender, receiver) = PriorityQueueReceiver::new();
        let wake_posted = Arc::new(AtomicBool::new(false));
        (
            WakeQueueSender {
                sender,
                wake_posted: Arc::clone(&wake_posted),
            },
            Self {
                receiver,
                wake_posted,
            },
        )
    }

    /// Pops the next queued item, or runs `before_disarm`, clears the wake flag, and re-checks.
    pub fn try_pop_or_disarm(
        &mut self,
        before_disarm: impl FnOnce(),
    ) -> Result<Option<T>, RecvError> {
        if let Some(item) = self.receiver.try_pop()? {
            return Ok(Some(item));
        }
        before_disarm();
        self.wake_posted.store(false, Ordering::Release);
        match self.receiver.try_pop() {
            Ok(Some(item)) => {
                self.wake_posted.store(true, Ordering::Release);
                Ok(Some(item))
            }
            other => other,
        }
    }

    /// Drains currently queued items without modifying the coalesced wake flag.
    pub fn try_iter(&self) -> TryIter<T> {
        self.receiver.clone().try_iter()
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicUsize, time::Duration};

    use super::*;
    use crate::RunnableMeta;

    fn make_runnable(action: impl FnOnce() + Send + 'static) -> RunnableVariant {
        let (runnable, task) = gpui_scheduler::RunnableBuilder::new()
            .metadata(RunnableMeta::new_with_callers_location())
            .spawn(move |_| async move { action() }, |_| {});
        task.detach();
        runnable
    }

    #[test]
    fn wake_queue_coalesces_wakes_recovers_failed_wakes_and_catches_race() {
        let (sender, mut receiver) = WakeQueueReceiver::<usize>::new();
        let wakes = AtomicUsize::new(0);
        let wake_ok = || {
            wakes.fetch_add(1, Ordering::Relaxed);
            true
        };

        assert!(!sender.is_wake_posted());

        sender.send(Priority::Medium, 1, || false).unwrap();
        assert!(!sender.is_wake_posted());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);

        sender.send(Priority::Medium, 2, wake_ok).unwrap();
        sender.send(Priority::High, 3, wake_ok).unwrap();
        assert!(sender.is_wake_posted());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        let mut drained = Vec::new();
        while drained.len() < 3 {
            let item = receiver
                .try_pop_or_disarm(|| panic!("queue was not empty"))
                .unwrap()
                .unwrap();
            drained.push(item);
        }
        drained.sort_unstable();
        assert_eq!(drained, vec![1, 2, 3]);
        assert!(sender.is_wake_posted());

        let raced = receiver
            .try_pop_or_disarm(|| {
                sender.send(Priority::Medium, 4, wake_ok).unwrap();
            })
            .unwrap();
        assert_eq!(raced, Some(4));
        assert!(sender.is_wake_posted());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        assert_eq!(receiver.try_pop_or_disarm(|| {}).unwrap(), None);
        assert!(!sender.is_wake_posted());

        sender.send(Priority::Low, 5, wake_ok).unwrap();
        assert!(sender.is_wake_posted());
        assert_eq!(wakes.load(Ordering::Relaxed), 2);

        let iter_items: Vec<_> = receiver.try_iter().map_while(Result::ok).collect();
        assert_eq!(iter_items, vec![5]);
        assert!(sender.is_wake_posted());

        sender.clear_wake();
        assert!(!sender.is_wake_posted());

        drop(sender);
        assert!(receiver.try_pop_or_disarm(|| {}).is_err());
    }

    #[test]
    fn background_threads_run_workers_and_timers_and_stop_cleanly() {
        let pops = Arc::new(AtomicUsize::new(0));
        let pops_clone = Arc::clone(&pops);
        let (sender, timers, handles) = spawn_background_threads(
            "test-dispatcher-worker",
            "test-dispatcher-timer",
            move || {
                pops_clone.fetch_add(1, Ordering::SeqCst);
            },
            run_runnable,
        );
        assert!(handles.len() >= 3);

        let (tx, rx) = std::sync::mpsc::channel();
        let tx_worker = tx.clone();
        sender
            .send(
                Priority::Medium,
                make_runnable(move || tx_worker.send("worker").unwrap()),
            )
            .unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "worker");

        timers.schedule_after(
            Duration::ZERO,
            make_runnable(move || tx.send("timer").unwrap()),
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "timer");
        assert_eq!(pops.load(Ordering::SeqCst), 1);

        drop(sender);
        timers.close();
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn send_on_main_thread_forgets_runnable_after_receiver_drops() {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let (sender, receiver) = WakeQueueReceiver::<RunnableVariant>::new();
        drop(receiver);

        let dropped = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&dropped));
        let runnable = make_runnable(move || {
            let _keep = guard;
        });

        let woke = AtomicBool::new(false);
        sender.send_or_forget(Priority::Medium, runnable, || {
            woke.store(true, Ordering::SeqCst);
            true
        });
        assert!(!woke.load(Ordering::SeqCst));
        assert!(!dropped.load(Ordering::SeqCst));
    }
}
