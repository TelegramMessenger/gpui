use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use futures::channel::oneshot;
use gpui_scheduler::Instant;

use super::{HangDetector, HangIncident};

/// Detection thresholds and polling cadence for
/// [`crate::App::start_hang_monitor`].
#[derive(Debug, Clone, Copy)]
pub struct HangMonitorConfig {
    /// Duration at which a single piece of foreground work counts as a hang.
    pub threshold: Duration,
    /// Duration at which a single piece of foreground work counts as
    /// blocking work in an interval without a measured frame (see
    /// [`super::HangTrigger::BlockingWork`]).
    pub frame_budget: Duration,
    /// How often the monitor thread drains the journal.
    pub interval: Duration,
}

/// Why [`crate::App::start_hang_monitor`] failed.
#[derive(Debug, thiserror::Error)]
pub enum HangMonitorError {
    /// The monitor was already started for this app.
    #[error("the hang monitor was already started")]
    AlreadyStarted,
    /// The monitor thread couldn't be spawned.
    #[error("failed to spawn the hang monitor thread: {0}")]
    Spawn(#[source] std::io::Error),
}

/// Why a [`HangMonitor`] polled its detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HangMonitorPollReason {
    /// The monitor's regular interval elapsed.
    Interval,
    /// A poll was requested before the application quits. Consumers should
    /// deliver any batched results now.
    Flush,
}

/// The incidents a [`HangMonitor`] collected in one poll.
pub struct HangMonitorPoll {
    /// Incidents sealed since the previous poll, possibly none.
    pub incidents: Vec<HangIncident>,
    /// See [`HangDetector::first_present_at`].
    pub first_present_at: Option<Instant>,
    /// Time since the monitor started or the previous poll that the user was
    /// actively using the app; see [`HangDetector::take_active_time`].
    pub active_time: Duration,
    /// Why this poll happened.
    pub reason: HangMonitorPollReason,
}

enum Request {
    Flush { done: oneshot::Sender<()> },
}

/// Polls a [`HangDetector`] on a dedicated OS thread.
///
/// Detection runs off the foreground thread so incidents are still collected
/// and reported while GPUI's executors are stalled. The thread owns the
/// detector and the callback; other threads only send it requests. Dropping
/// the monitor stops the thread.
pub(crate) struct HangMonitor {
    requests: mpsc::Sender<Request>,
}

impl HangMonitor {
    /// Starts a thread that polls `detector` every `interval` and passes each
    /// poll's result, including empty ones, to `on_poll` on that thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the thread can't be spawned.
    pub(crate) fn spawn<F>(
        mut detector: HangDetector,
        interval: Duration,
        mut on_poll: F,
    ) -> std::io::Result<Self>
    where
        F: FnMut(HangMonitorPoll) + Send + 'static,
    {
        // Set the active-use baseline before returning so the first poll counts
        // active time from when the monitor started.
        detector.take_active_time(detector.now(), Duration::ZERO);
        let (requests, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("HangDetection".to_string())
            .spawn(move || {
                loop {
                    let (reason, done) = match receiver.recv_timeout(interval) {
                        Ok(Request::Flush { done }) => (HangMonitorPollReason::Flush, Some(done)),
                        Err(RecvTimeoutError::Timeout) => (HangMonitorPollReason::Interval, None),
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    let incidents = detector.poll();
                    let active_time = detector.take_active_time(detector.now(), interval * 2);
                    on_poll(HangMonitorPoll {
                        incidents,
                        first_present_at: detector.first_present_at(),
                        active_time,
                        reason,
                    });
                    if let Some(done) = done {
                        done.send(()).ok();
                    }
                }
            })?;
        Ok(Self { requests })
    }

    /// Asks the monitor thread to poll now with [`HangMonitorPollReason::Flush`]
    /// without waiting for it. The returned receiver completes once the
    /// callback has returned. Returns `None` if the thread has exited.
    pub(crate) fn request_flush(&self) -> Option<oneshot::Receiver<()>> {
        let (done, finished) = oneshot::channel();
        self.requests.send(Request::Flush { done }).ok()?;
        Some(finished)
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, mpsc};
    use std::thread::ThreadId;
    use std::time::Duration;

    use gpui_scheduler::{
        BackgroundExecutor, Clock, Instant, LocalDispatch, LocalExecutor, Priority, RunnableMeta,
        Scheduler, SessionId, SystemTime, Task, ThreadPriority, Timer,
    };

    use crate::{self as gpui, Modifiers, MouseButton, TestAppContext, point, px};

    use super::{HangDetector, HangMonitor, HangMonitorConfig, HangMonitorPollReason};
    use crate::profiler::journal::{
        InputTiming, PowerState, install_test_foreground_journal, record_input,
        record_power_transition, test_executor,
    };

    const TEST_THRESHOLD: Duration = Duration::from_millis(10);

    struct SplitThreadClock {
        test_thread: ThreadId,
        start: Instant,
        poll_at: Instant,
    }

    impl Clock for SplitThreadClock {
        fn utc_now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH
        }

        fn now(&self) -> Instant {
            if std::thread::current().id() == self.test_thread {
                self.start
            } else {
                self.poll_at
            }
        }
    }

    struct ClockScheduler(Arc<SplitThreadClock>);

    impl Scheduler for ClockScheduler {
        fn is_main_thread(&self) -> bool {
            unreachable!()
        }

        fn num_cpus(&self) -> usize {
            unreachable!()
        }

        fn block(
            &self,
            _: Option<SessionId>,
            _: Pin<&mut dyn Future<Output = ()>>,
            _: Option<Duration>,
        ) -> bool {
            unreachable!()
        }

        fn schedule_local(
            &self,
            _: SessionId,
            _: async_task::Runnable<RunnableMeta>,
            _: LocalDispatch,
        ) {
            unreachable!()
        }

        fn schedule_background_with_priority(
            &self,
            _: async_task::Runnable<RunnableMeta>,
            _: Priority,
        ) {
            unreachable!()
        }

        fn schedule_blocking(&self, _: async_task::Runnable<RunnableMeta>) {
            unreachable!()
        }

        fn spawn_dedicated_thread(
            &self,
            _: String,
            _: ThreadPriority,
            _: Box<dyn FnOnce() + Send>,
        ) {
            unreachable!()
        }

        fn timer(&self, _: Duration) -> Timer {
            unreachable!()
        }

        fn clock(&self) -> Arc<dyn Clock> {
            self.0.clone()
        }

        fn spawn_dedicated(
            self: Arc<Self>,
            _: Box<
                dyn FnOnce(
                        LocalExecutor,
                    )
                        -> Pin<Box<dyn Future<Output = Box<dyn Any + Send + Sync>> + 'static>>
                    + Send
                    + 'static,
            >,
        ) -> Task<Box<dyn Any + Send + Sync>> {
            unreachable!()
        }
    }

    fn wait_for_disconnect<T>(receiver: &mpsc::Receiver<T>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match receiver.recv_timeout(remaining) {
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("hang monitor thread did not exit after drop");
                }
            }
        }
    }

    #[gpui::test]
    fn first_flush_poll_counts_active_time_from_monitor_start(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let clock = cx.dispatcher.scheduler().clock();
        let (_, cx) = cx.add_window_view(|_, _| crate::EmptyView);

        let (sender, receiver) = mpsc::channel();
        cx.cx.update(|cx| {
            cx.start_hang_monitor(
                HangMonitorConfig {
                    threshold: TEST_THRESHOLD,
                    frame_budget: TEST_THRESHOLD,
                    interval: Duration::from_secs(3600),
                },
                move |poll| {
                    sender.send((poll.reason, poll.active_time)).ok();
                },
            )
            .expect("start hang monitor");
        });

        // Idle time before deliberate input is not counted.
        clock.advance(Duration::from_secs(5));
        cx.simulate_mouse_down(point(px(5.), px(5.)), MouseButton::Left, Modifiers::none());
        clock.advance(Duration::from_secs(12));

        cx.cx.update(|cx| cx.shutdown());
        assert_eq!(
            receiver.try_recv().ok(),
            Some((HangMonitorPollReason::Flush, Duration::from_secs(12))),
        );
    }

    #[test]
    fn first_interval_poll_counts_active_time_and_respects_suspend() {
        {
            let start = Instant::now();
            let input_at = start + Duration::from_millis(5);
            let poll_at = start + Duration::from_millis(35);
            let clock = Arc::new(SplitThreadClock {
                test_thread: std::thread::current().id(),
                start,
                poll_at,
            });
            let executor = BackgroundExecutor::new(Arc::new(ClockScheduler(clock)));
            let (journal, _guard) = install_test_foreground_journal(64, 4, executor);
            let detector = HangDetector::new(journal, TEST_THRESHOLD, TEST_THRESHOLD);

            record_input(InputTiming {
                kind: "key_down",
                start: input_at,
                end: input_at,
                caused_invalidation: true,
            });

            let (sender, receiver) = mpsc::channel();
            let monitor = HangMonitor::spawn(detector, Duration::from_millis(20), move |poll| {
                sender.send((poll.reason, poll.active_time)).ok();
            })
            .expect("spawn monitor thread");

            assert_eq!(
                receiver.recv_timeout(Duration::from_secs(10)).ok(),
                Some((HangMonitorPollReason::Interval, Duration::from_millis(30))),
            );
            drop(monitor);
            wait_for_disconnect(&receiver);
        }

        {
            let (executor, clock) = test_executor();
            let (journal, _guard) = install_test_foreground_journal(64, 4, executor);

            let (sender, receiver) = mpsc::channel();
            let monitor = HangMonitor::spawn(
                HangDetector::new(journal, TEST_THRESHOLD, TEST_THRESHOLD),
                Duration::from_secs(3600),
                move |poll| {
                    sender.send((poll.reason, poll.active_time)).ok();
                },
            )
            .expect("spawn monitor thread");

            record_input(InputTiming {
                kind: "key_down",
                start: clock.now(),
                end: clock.now(),
                caused_invalidation: true,
            });
            clock.advance(Duration::from_secs(10));
            record_power_transition(PowerState::Suspended);
            clock.advance(Duration::from_secs(5));

            let flushed = monitor.request_flush().expect("monitor thread is running");
            futures::executor::block_on(flushed).expect("flush completes");
            assert_eq!(
                receiver.try_recv().ok(),
                Some((HangMonitorPollReason::Flush, Duration::ZERO)),
            );
            drop(monitor);
            wait_for_disconnect(&receiver);
        }
    }
}
