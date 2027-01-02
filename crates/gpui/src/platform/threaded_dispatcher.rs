use std::{sync::Arc, thread, time::Duration};

use parking_lot::{Condvar, Mutex};

#[cfg(not(target_family = "wasm"))]
use crate::platform::run_blocking;
use crate::{
    BackgroundExecutor, Coalesced, ForegroundSession, PlatformDispatcher, Priority,
    RunnableVariant, ThreadPriority, TimerQueue, WakeStatus, queue::PriorityQueueSender,
    run_runnable, spawn_background_threads,
};

/// A multithreaded [`PlatformDispatcher`] for tests and benchmarks.
///
/// Background tasks run in parallel on a pool of worker threads and timers fire
/// in real time on a dedicated timer thread, mirroring the production
/// dispatchers (see `LinuxDispatcher`). Main-thread tasks belong to a
/// [`ForegroundSession`] created by [`Self::foreground_session`] and are
/// queued until the creating thread drains them via [`Self::run_until_idle`],
/// since there is no platform run loop pumping them.
///
/// Unlike `gpui_scheduler::TestScheduler`, which runs everything on a
/// single thread with a virtual clock, work dispatched through this dispatcher
/// executes with production concurrency.
pub struct ThreadedDispatcher {
    background_sender: PriorityQueueSender<RunnableVariant>,
    timers: Arc<TimerQueue>,
    idle: Arc<IdleTracker>,
    main_thread_id: thread::ThreadId,
}

/// Tracks how many background and timer runnables are queued or running so
/// [`ThreadedDispatcher::run_until_idle`] knows when to stop waiting.
#[derive(Default)]
struct IdleTracker {
    inflight: Mutex<usize>,
    condvar: Condvar,
}

impl IdleTracker {
    fn increment(&self) {
        *self.inflight.lock() += 1;
    }

    fn decrement(&self) {
        let mut inflight = self.inflight.lock();
        *inflight -= 1;
        if *inflight == 0 {
            self.condvar.notify_all();
        }
    }

    /// Returns a guard that decrements the in-flight count when dropped, so
    /// the count stays correct even if the runnable being executed panics.
    fn decrement_on_drop(&self) -> impl Drop + '_ {
        gpui_util::defer(|| self.decrement())
    }

    /// Notifies waiters while holding the in-flight lock. `run_until_idle`
    /// re-checks its wake conditions under this lock before waiting, so the
    /// notification can't slip between its check and its wait and be lost.
    fn notify_under_lock(&self) {
        let _inflight = self.inflight.lock();
        self.condvar.notify_all();
    }
}

impl Default for ThreadedDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ThreadedDispatcher {
    /// Creates a dispatcher whose main thread is the calling thread.
    ///
    /// Worker and timer threads live for the lifetime of the process; the
    /// dispatcher is expected to be created once and reused.
    pub fn new() -> Self {
        let idle = Arc::new(IdleTracker::default());
        // Count a firing timer as in-flight before releasing the timer queue
        // lock so follow-up work keeps `run_until_idle` waiting. Lock order is
        // always timer state, then in-flight count.
        let (background_sender, timers, _threads) = spawn_background_threads(
            "ThreadedDispatcherWorker",
            "ThreadedDispatcherTimer",
            {
                let idle = idle.clone();
                move || idle.increment()
            },
            {
                let idle = idle.clone();
                move |runnable| {
                    let _decrement = idle.decrement_on_drop();
                    run_runnable(runnable);
                }
            },
        );

        Self {
            background_sender,
            timers,
            idle,
            main_thread_id: thread::current().id(),
        }
    }

    /// Creates an executor for this dispatcher's background workers and timers.
    ///
    /// Use [`ForegroundExecutor::background_executor`](crate::ForegroundExecutor::background_executor)
    /// instead where there is a foreground session, to share its scheduler.
    pub fn background_executor(self: &Arc<Self>) -> BackgroundExecutor {
        #[expect(
            deprecated,
            reason = "constructs a standalone background executor without a foreground session"
        )]
        BackgroundExecutor::new(self.clone())
    }

    /// Creates a [`ForegroundSession`] bound to this dispatcher's main thread.
    pub fn foreground_session(self: &Arc<Self>) -> ForegroundSession<Coalesced> {
        assert!(
            self.is_main_thread(),
            "foreground_session must be created on the threaded dispatcher's main thread"
        );
        let idle = self.idle.clone();
        ForegroundSession::with_wake(self.clone(), move || {
            idle.notify_under_lock();
        })
    }

    /// Runs queued main thread tasks in `session` and waits until no background
    /// or timer work is queued, running, or already due.
    ///
    /// Timers that haven't reached their due time yet are *not* waited for:
    /// the dispatcher runs in real time and cannot skip ahead like the
    /// test scheduler's virtual clock, so waiting on a future timer would
    /// block for its full real duration. Tasks sleeping on such timers are
    /// considered idle. Must be called on the thread that created this
    /// dispatcher.
    pub fn run_until_idle(&self, session: &ForegroundSession<Coalesced>) {
        self.run_until_idle_with(session, || self.run_ready_main_tasks(session));
    }

    pub(crate) fn run_until_idle_with(
        &self,
        session: &ForegroundSession<Coalesced>,
        mut run_turn: impl FnMut() -> bool,
    ) {
        assert!(
            self.is_main_thread(),
            "run_until_idle must be called on the threaded dispatcher's main thread"
        );
        loop {
            if run_turn() {
                continue;
            }

            // Checked before taking the in-flight lock; the timer thread
            // locks them in the opposite order, so nesting would deadlock.
            if self.timers.has_due() {
                // Poll briefly: a firing timer leaves the heap just before it
                // registers as in-flight.
                let mut inflight = self.idle.inflight.lock();
                self.idle
                    .condvar
                    .wait_for(&mut inflight, Duration::from_millis(1));
                continue;
            }

            let mut inflight = self.idle.inflight.lock();
            // Re-checked and re-armed under the lock that the session's `wake`
            // callback notifies under, so a wake cannot be lost.
            match session.rearm_wake() {
                WakeStatus::Rearmed => {}
                WakeStatus::MoreWork | WakeStatus::Yielded => continue,
            }
            if *inflight == 0 {
                // Main-thread notifications happen before in-flight decrements,
                // and decrements happen under this lock, so the check above
                // observed all completed work.
                return;
            }
            // Woken when main-thread work arrives or the in-flight count
            // reaches zero; both notify under this lock.
            self.idle.condvar.wait(&mut inflight);
        }
    }

    /// Drives main-thread work until `ready` returns a value.
    ///
    /// Unlike [`Self::run_until_idle`], this waits across temporary quiescence.
    /// This is required when completion can arrive from an external worker that
    /// is not represented in the dispatcher's in-flight count.
    ///
    /// Readiness is checked before every main-thread turn, so this returns
    /// as soon as `ready` observes completion rather than after the queue
    /// drains — deferred work that re-queues itself (idle sweeps, pollers)
    /// must not extend a benchmark's measured interval past the completion it
    /// awaits.
    #[cfg(test)]
    pub(crate) fn run_until<R>(
        &self,
        session: &ForegroundSession<Coalesced>,
        ready: impl FnMut() -> Option<R>,
    ) -> R {
        self.run_until_with_frames(session, ready, || false)
    }

    /// Runs up to the initial queue length of main-thread tasks in `session`.
    ///
    /// Returns whether any ran. This snapshots the count, not task identities.
    pub fn run_ready_main_tasks(&self, session: &ForegroundSession<Coalesced>) -> bool {
        self.run_ready_main_tasks_with(session, || true, || {})
    }

    /// Runs a count-bounded ready turn, checking `should_continue` before every poll.
    /// Calls `after_poll` after each turn returns.
    pub(crate) fn run_ready_main_tasks_with(
        &self,
        session: &ForegroundSession<Coalesced>,
        mut should_continue: impl FnMut() -> bool,
        mut after_poll: impl FnMut(),
    ) -> bool {
        assert!(
            self.is_main_thread(),
            "run_ready_main_tasks must be called on the threaded dispatcher's main thread"
        );
        // Each batch is a pass, so a task that yields gets one turn in each.
        session.resume_yielded();
        let pending = session.pending_turns();
        let mut ran_any = false;
        for _ in 0..pending {
            if !should_continue() || !session.turn() {
                break;
            }
            ran_any = true;
            after_poll();
        }
        ran_any
    }

    #[cfg(any(test, feature = "bench-support"))]
    pub(crate) fn run_until_with_frames<R>(
        &self,
        session: &ForegroundSession<Coalesced>,
        mut ready: impl FnMut() -> Option<R>,
        mut dispatch_frames: impl FnMut() -> bool,
    ) -> R {
        assert!(
            self.is_main_thread(),
            "main tasks must run on the main thread"
        );
        loop {
            if let Some(result) = ready() {
                return result;
            }
            // Frames run after every turn, so each turn is a pass of its own.
            session.resume_yielded();
            let ran_task = session.turn();
            // A completion poll must not pull an unrelated animation frame
            // into the measured operation.
            if let Some(result) = ready() {
                return result;
            }
            let dispatched_frames = dispatch_frames();
            if ran_task || dispatched_frames {
                continue;
            }

            let mut inflight = self.idle.inflight.lock();
            match session.rearm_wake() {
                WakeStatus::Rearmed => {}
                WakeStatus::MoreWork | WakeStatus::Yielded => continue,
            }
            self.idle.condvar.wait(&mut inflight);
        }
    }

    /// Cancels all pending timers so timers armed by one workload can't fire
    /// during a later workload sharing this process-lifetime dispatcher.
    ///
    /// Dropping a timer runnable drops its completion sender, waking the task
    /// awaiting the timer. Call [`Self::run_until_idle`] after this method to
    /// drain any work that cancellation unblocks.
    pub fn cancel_pending_timers(&self) -> usize {
        self.timers.cancel_pending()
    }

    /// Describes the dispatcher's idle-tracking state, for diagnosing
    /// workloads that fail to reach quiescence.
    pub fn debug_state(&self) -> String {
        let inflight = *self.idle.inflight.lock();
        let timers = self.timers.len();
        format!("ThreadedDispatcher {{ inflight: {inflight}, pending_timers: {timers} }}")
    }

    /// Whether no main-thread work is queued in `session`, no background or
    /// timer runnables are queued or running, and no armed timer is due. Timers
    /// that aren't due yet are ignored, as in [`Self::run_until_idle`].
    #[cfg(any(test, feature = "bench-support"))]
    pub(crate) fn is_idle(&self, session: &ForegroundSession<Coalesced>) -> bool {
        !session.has_pending_turns() && !self.timers.has_due() && *self.idle.inflight.lock() == 0
    }
}

impl PlatformDispatcher for ThreadedDispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main_thread_id
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        self.idle.increment();
        self.background_sender
            .send(priority, runnable)
            .unwrap_or_else(|_| panic!("threaded dispatcher workers are no longer running"));
    }

    #[cfg(not(target_family = "wasm"))]
    fn dispatch_blocking(&self, runnable: RunnableVariant) {
        let idle = self.idle.clone();
        idle.increment();
        let decrement = gpui_util::defer(move || idle.decrement());
        blocking::unblock(move || {
            let _decrement = decrement;
            run_blocking(runnable);
        })
        .detach();
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.timers.schedule_after(duration, runnable);
    }

    fn dispatch_after_cancellable(
        &self,
        duration: Duration,
        runnable: RunnableVariant,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        self.timers.schedule_after_cancellable(duration, runnable)
    }

    fn spawn_dedicated_thread(
        &self,
        name: String,
        _priority: ThreadPriority,
        body: Box<dyn FnOnce() + Send>,
    ) -> anyhow::Result<()> {
        thread::Builder::new().name(name).spawn(body)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use futures::FutureExt as _;

    use super::*;

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn spawn_blocking_tracks_work_until_completion_even_after_cancellation() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let background = session.executor().background_executor();
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let (done, wait_done) = std::sync::mpsc::channel();
        let timeout = Duration::from_secs(5);
        let task = background.spawn_blocking(move || {
            started.send(()).unwrap();
            wait_release.recv_timeout(timeout).unwrap();
            done.send(42).unwrap();
        });
        wait_started.recv_timeout(timeout).unwrap();
        drop(task);
        assert!(!dispatcher.is_idle(&session));
        background
            .spawn(async move { release.send(()).unwrap() })
            .detach();
        dispatcher.run_until_idle(&session);
        assert_eq!(wait_done.try_recv().unwrap(), 42);
        assert!(dispatcher.is_idle(&session));
    }

    #[test]
    fn is_idle_tracks_queued_work_but_ignores_undue_timers() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        assert!(dispatcher.is_idle(&session));

        foreground.spawn(async {}).detach();
        assert!(!dispatcher.is_idle(&session));
        dispatcher.run_until_idle(&session);
        assert!(dispatcher.is_idle(&session));

        let background = foreground.background_executor();
        let timer = background.timer(Duration::from_secs(60));
        assert!(
            dispatcher.is_idle(&session),
            "a timer that is not due yet should not count as pending work"
        );
        drop(timer);
        dispatcher.cancel_pending_timers();
        dispatcher.run_until_idle(&session);
        assert!(dispatcher.is_idle(&session));
    }

    #[test]
    fn delays_too_long_for_the_clock_do_not_panic() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        let background = foreground.background_executor();

        let mut never = background.timer(Duration::MAX);
        let soon = background.timer(Duration::from_millis(10));
        assert!(
            foreground.block_with_timeout(Duration::MAX, soon).is_ok(),
            "the block should end when the short timer completes"
        );
        assert!((&mut never).now_or_never().is_none());
        assert_eq!(dispatcher.cancel_pending_timers(), 1);
    }

    #[test]
    fn the_longest_timer_stays_pending_until_it_is_canceled() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        let mut timer = foreground.background_executor().timer(Duration::MAX);
        assert!(dispatcher.is_idle(&session));
        assert_eq!((&mut timer).now_or_never(), None);
        assert_eq!(dispatcher.cancel_pending_timers(), 1);
        assert_eq!(timer.now_or_never(), Some(()));
    }

    #[test]
    fn run_ready_main_tasks_does_not_wait_for_background_handoffs() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        let background = foreground.background_executor();

        let (sender, receiver) = futures::channel::oneshot::channel();
        // The background task hands off only once the test releases it, so the
        // handoff is still pending while `run_ready_main_tasks` runs.
        let (release, released) = std::sync::mpsc::channel::<()>();
        background
            .spawn(async move {
                released.recv().ok();
                sender.send(()).ok();
            })
            .detach();

        let completed = Arc::new(AtomicBool::new(false));
        foreground
            .spawn({
                let completed = completed.clone();
                async move {
                    receiver.await.ok();
                    completed.store(true, Ordering::SeqCst);
                }
            })
            .detach();

        assert!(dispatcher.run_ready_main_tasks(&session));
        assert!(!completed.load(Ordering::SeqCst));

        release.send(()).unwrap();
        dispatcher.run_until_idle(&session);
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn run_until_idle_completes_background_to_main_handoffs() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        let background = foreground.background_executor();

        let (sender, receiver) = futures::channel::oneshot::channel();
        // The background task hands off only once the foreground task is
        // waiting for it, so `run_until_idle` has to wait for the handoff.
        let (release, released) = std::sync::mpsc::channel::<()>();
        background
            .spawn(async move {
                released.recv().ok();
                sender.send(()).ok();
            })
            .detach();

        let completed = Arc::new(AtomicBool::new(false));
        foreground
            .spawn({
                let completed = completed.clone();
                async move {
                    release.send(()).ok();
                    receiver.await.ok();
                    completed.store(true, Ordering::SeqCst);
                }
            })
            .detach();

        dispatcher.run_until_idle(&session);
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn run_until_waits_for_untracked_external_wakes() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();
        let (sender, receiver) = futures::channel::oneshot::channel();
        // The external thread wakes the task only once it is waiting, so
        // `run_until` has to wait for a wake it doesn't track.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let sender_thread = thread::spawn(move || {
            released.recv().ok();
            sender
                .send(())
                .expect("foreground receiver should remain alive");
        });

        let completed = Arc::new(AtomicBool::new(false));
        foreground
            .spawn({
                let completed = completed.clone();
                async move {
                    release.send(()).ok();
                    receiver
                        .await
                        .expect("external sender should deliver its wake");
                    completed.store(true, Ordering::SeqCst);
                }
            })
            .detach();

        dispatcher.run_until(&session, || completed.load(Ordering::SeqCst).then_some(()));
        sender_thread.join().expect("sender thread should finish");
        assert!(completed.load(Ordering::SeqCst));
    }

    #[test]
    fn run_until_returns_at_readiness_despite_requeuing_main_work() {
        const REQUEUE_LIMIT: usize = 10_000;

        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();

        // Mirrors main-thread work that yields and immediately re-queues
        // itself (e.g. an idle-time sweep): the main queue never drains until
        // such work finishes every iteration, so readiness must be observed
        // between runnables rather than only at quiescence.
        let iterations = Arc::new(AtomicUsize::new(0));
        foreground
            .spawn({
                let iterations = iterations.clone();
                async move {
                    for _ in 0..REQUEUE_LIMIT {
                        iterations.fetch_add(1, Ordering::SeqCst);
                        yield_once().await;
                    }
                }
            })
            .detach();

        let completed = Arc::new(AtomicBool::new(false));
        foreground
            .spawn({
                let completed = completed.clone();
                async move {
                    completed.store(true, Ordering::SeqCst);
                }
            })
            .detach();

        dispatcher.run_until(&session, || completed.load(Ordering::SeqCst).then_some(()));
        assert!(
            iterations.load(Ordering::SeqCst) < REQUEUE_LIMIT,
            "run_until should return at readiness instead of draining re-queued main work"
        );
    }

    /// Completes after one re-schedule: the poll returns `Pending` and wakes
    /// immediately, so the runnable re-enters the main queue.
    fn yield_once() -> impl Future<Output = ()> {
        let mut yielded = false;
        std::future::poll_fn(move |poll_context| {
            if yielded {
                std::task::Poll::Ready(())
            } else {
                yielded = true;
                poll_context.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        })
    }

    #[test]
    fn run_ready_main_tasks_advances_requeuing_work_one_batch_per_call() {
        const REQUEUE_LIMIT: usize = 10_000;

        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let foreground = session.executor();

        let iterations = Arc::new(AtomicUsize::new(0));
        foreground
            .spawn({
                let iterations = iterations.clone();
                async move {
                    for _ in 0..REQUEUE_LIMIT {
                        iterations.fetch_add(1, Ordering::SeqCst);
                        yield_once().await;
                    }
                }
            })
            .detach();

        assert!(dispatcher.run_ready_main_tasks(&session));
        assert_eq!(iterations.load(Ordering::SeqCst), 1);
        assert!(dispatcher.run_ready_main_tasks(&session));
        assert_eq!(iterations.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn run_until_keeps_running_yielding_work_between_frames() {
        const FRAME_LIMIT: usize = 100;

        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let task = session.executor().spawn(async {
            for _ in 0..3 {
                yield_once().await;
            }
        });

        let frames = std::cell::Cell::new(0);
        dispatcher.run_until_with_frames(
            &session,
            || (task.is_ready() || frames.get() == FRAME_LIMIT).then_some(()),
            || {
                frames.set(frames.get() + 1);
                true
            },
        );
        assert!(task.is_ready(), "frames kept a yielding task from running");
    }

    #[test]
    fn timers_fire_in_real_time() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let background = session.executor().background_executor();

        let (fired, fired_receiver) = std::sync::mpsc::channel();
        let timer = background.timer(Duration::from_millis(10));
        background
            .spawn(async move {
                timer.await;
                fired.send(()).ok();
            })
            .detach();

        fired_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the timer should fire");
    }

    #[test]
    fn cancel_pending_timers_wakes_waiters_without_waiting_for_deadline() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let session = dispatcher.foreground_session();
        let background = session.executor().background_executor();

        let fired = Arc::new(AtomicBool::new(false));
        let timer = background.timer(Duration::from_secs(10));
        background
            .spawn({
                let fired = fired.clone();
                async move {
                    timer.await;
                    fired.store(true, Ordering::SeqCst);
                }
            })
            .detach();

        dispatcher.run_until_idle(&session);
        assert_eq!(dispatcher.cancel_pending_timers(), 1);
        dispatcher.run_until_idle(&session);

        assert!(fired.load(Ordering::SeqCst));
        assert_eq!(dispatcher.cancel_pending_timers(), 0);
    }

    #[test]
    fn dropping_timer_before_expiration_cancels_pending_timer_immediately() {
        let dispatcher = Arc::new(ThreadedDispatcher::new());
        let background = dispatcher.background_executor();

        let mut timers = Vec::new();
        for _ in 0..50 {
            timers.push(background.timer(Duration::from_secs(60)));
            timers.push(background.timer(Duration::MAX));
        }
        assert_eq!(dispatcher.timers.len(), 100);

        drop(timers);
        assert_eq!(dispatcher.timers.len(), 0);

        // A short timer that is dropped before firing must not leave inflight work behind.
        let short = background.timer(Duration::from_millis(20));
        assert_eq!(dispatcher.timers.len(), 1);
        drop(short);
        assert_eq!(dispatcher.timers.len(), 0);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(*dispatcher.idle.inflight.lock(), 0);
    }
}
