use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use parking_lot::{Condvar, Mutex, WaitTimeoutResult};

use crate::window::cover::COVER_CHECK_INTERVAL;

// Keep checking for device loss and missed native notifications while idle.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(crate) struct VsyncWorker {
    stopped: AtomicBool,
    frame_waits: AtomicBool,
    generation: Mutex<u64>,
    changed: Condvar,
}

impl VsyncWorker {
    pub(crate) fn wake(&self) {
        let mut generation = self.generation.lock();
        *generation = generation.wrapping_add(2) | 1;
        self.changed.notify_one();
    }

    pub(crate) fn wake_for_vsync(&self) {
        let mut generation = self.generation.lock();
        *generation = generation.wrapping_add(2);
        self.changed.notify_one();
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake();
    }

    /// Whether a covered window waits for a frame. It must soon get one once it is seen again.
    pub(crate) fn set_frame_waits(&self, frame_waits: bool) {
        self.frame_waits.store(frame_waits, Ordering::Relaxed);
    }

    pub(crate) fn idle_check_interval(&self) -> Duration {
        if self.frame_waits.load(Ordering::Relaxed) {
            COVER_CHECK_INTERVAL
        } else {
            IDLE_CHECK_INTERVAL
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn take_generation(&self) -> u64 {
        let mut generation = self.generation.lock();
        *generation &= !1;
        *generation
    }

    fn begin_scan(&self, active: bool, seen: Option<u64>) -> Option<u64> {
        if active {
            return None;
        }
        let mut generation = self.generation.lock();
        if seen.is_some_and(|seen| *generation != seen && *generation & 1 == 0) {
            return None;
        }
        *generation &= !1;
        Some(*generation)
    }

    #[allow(dead_code)]
    fn check_device(&self, check: impl FnOnce() -> Result<()>) -> Option<u64> {
        self.check_device_with(None, check)
    }

    fn check_device_with(
        &self,
        pre_snapshot: Option<u64>,
        check: impl FnOnce() -> Result<()>,
    ) -> Option<u64> {
        // Recovery can synchronously call the UI thread. Take the snapshot
        // first and hold no lock across recovery or the following window scan.
        let generation = pre_snapshot.unwrap_or_else(|| self.take_generation());
        if self.is_stopped() {
            return None;
        }
        let result = check();
        if self.is_stopped() {
            return None;
        }
        if let Err(error) = result {
            log::error!("Failed to replace the lost devices, will retry: {error:?}");
        }
        Some(generation)
    }

    fn wait_while_idle(&self, seen: u64, timeout: Duration) -> WaitTimeoutResult {
        self.changed.wait_while_for(
            &mut self.generation.lock(),
            |generation| *generation == seen && !self.is_stopped(),
            timeout,
        )
    }

    #[cfg(test)]
    pub(crate) fn woken_by(&self, action: impl FnOnce()) -> bool {
        let seen = self.check_device(|| Ok(())).unwrap();
        action();
        !self.wait_while_idle(seen, Duration::ZERO).timed_out() && !self.is_stopped()
    }

    pub(crate) fn run(
        &self,
        mut wait_for_vsync: impl FnMut() -> gpui::FrameRequestSource,
        mut check_device: impl FnMut() -> Result<()>,
        mut request_frames: impl FnMut(
            Option<gpui_scheduler::Instant>,
            gpui::FrameRequestSource,
        ) -> Option<bool>,
    ) {
        let mut active = false;
        let mut seen_generation = None;
        while !self.is_stopped() {
            let (source, pre_snapshot) = match self.begin_scan(active, seen_generation) {
                None => (wait_for_vsync(), None),
                Some(generation) => (gpui::FrameRequestSource::LocalSchedule, Some(generation)),
            };
            let at = gpui::PlatformFrameSignal::capture(gpui_scheduler::Instant::now);
            let Some(generation) = self.check_device_with(pre_snapshot, &mut check_device) else {
                break;
            };
            seen_generation = Some(generation);
            let Some(needs_vsync) = request_frames(at, source) else {
                break;
            };
            active = needs_vsync;
            if !active {
                self.wait_while_idle(generation, self.idle_check_interval());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_racing_with_idle_rescans_before_vsync() {
        use gpui::FrameRequestSource::{LocalSchedule, NativeCallback};

        let worker = VsyncWorker::default();
        let mut scans = [
            (LocalSchedule, Some(true)),
            (NativeCallback, Some(false)),
            (LocalSchedule, Some(true)),
            (NativeCallback, None),
        ]
        .into_iter();
        worker.run(
            || NativeCallback,
            || Ok(()),
            |_, source| {
                let (expected, needs_vsync) = scans.next().unwrap();
                assert_eq!(source, expected);
                if needs_vsync == Some(false) {
                    // A restore arrived after the scan found the last window minimized.
                    worker.wake();
                }
                needs_vsync
            },
        );
        assert!(scans.next().is_none());
    }

    #[test]
    fn a_wake_during_device_check_prevents_parking() {
        let worker = VsyncWorker::default();
        let seen = worker
            .check_device(|| {
                worker.wake();
                Ok(())
            })
            .unwrap();
        // A zero deadline distinguishes a stale snapshot from a timed-out wait.
        assert!(!worker.wait_while_idle(seen, Duration::ZERO).timed_out());
    }

    #[test]
    fn a_wake_during_the_scan_only_invalidates_the_current_wait() {
        let worker = VsyncWorker::default();
        let seen = worker.check_device(|| Ok(())).unwrap();
        worker.wake();
        worker.wake();
        assert!(!worker.wait_while_idle(seen, Duration::ZERO).timed_out());
        let next = worker.check_device(|| Ok(())).unwrap();
        assert!(worker.wait_while_idle(next, Duration::ZERO).timed_out());
    }

    #[test]
    fn a_failed_recovery_is_tried_again() {
        let worker = VsyncWorker::default();
        let checks = std::cell::Cell::new(0);
        let mut scans = 0;
        worker.run(
            || gpui::FrameRequestSource::NativeCallback,
            || {
                checks.set(checks.get() + 1);
                anyhow::ensure!(checks.get() == 3, "no adapter");
                Ok(())
            },
            |_, _| {
                scans += 1;
                (checks.get() < 3).then_some(true)
            },
        );
        assert_eq!((checks.get(), scans), (3, 3));
    }

    #[test]
    fn stopping_during_vsync_or_recovery_skips_the_next_scan() {
        let worker = VsyncWorker::default();
        let mut scans = 0;
        worker.run(
            || {
                worker.stop();
                gpui::FrameRequestSource::NativeCallback
            },
            || Ok(()),
            |_, _| {
                scans += 1;
                Some(true)
            },
        );
        assert_eq!(scans, 1);

        let replacement = VsyncWorker::default();
        replacement.run(
            || unreachable!(),
            || {
                replacement.stop();
                anyhow::bail!("the old device was removed")
            },
            |_, _| unreachable!(),
        );
        assert!(replacement.is_stopped());
    }

    #[test]
    fn a_paced_wake_waits_for_vsync_after_the_worker_parks() {
        use gpui::FrameRequestSource::{LocalSchedule, NativeCallback};

        let worker = VsyncWorker::default();
        let mut scans = [(LocalSchedule, Some(false)), (NativeCallback, None)].into_iter();
        worker.run(
            || NativeCallback,
            || Ok(()),
            |_, source| {
                let (expected, result) = scans.next().unwrap();
                assert_eq!(source, expected);
                if result == Some(false) {
                    worker.wake_for_vsync();
                }
                result
            },
        );
        assert!(scans.next().is_none());
    }

    #[test]
    fn a_paced_wake_during_an_idle_scan_does_not_park() {
        use gpui::FrameRequestSource::{LocalSchedule, NativeCallback};

        let worker = VsyncWorker::default();
        let mut checks = 0;
        let mut scans = [(LocalSchedule, Some(false)), (NativeCallback, None)].into_iter();
        worker.run(
            || NativeCallback,
            || {
                checks += 1;
                if checks == 1 {
                    worker.wake_for_vsync();
                }
                Ok(())
            },
            |_, source| {
                let (expected, result) = scans.next().unwrap();
                assert_eq!(source, expected);
                result
            },
        );
        assert!(scans.next().is_none());
    }

    #[test]
    fn immediate_wake_overrides_paced_wake_in_both_orders() {
        use gpui::FrameRequestSource::{LocalSchedule, NativeCallback};

        for paced_first in [true, false] {
            let worker = VsyncWorker::default();
            let mut scans = [(LocalSchedule, Some(false)), (LocalSchedule, None)].into_iter();
            worker.run(
                || NativeCallback,
                || Ok(()),
                |_, source| {
                    let (expected, result) = scans.next().unwrap();
                    assert_eq!(source, expected);
                    if result == Some(false) {
                        if paced_first {
                            worker.wake_for_vsync();
                            worker.wake();
                        } else {
                            worker.wake();
                            worker.wake_for_vsync();
                        }
                    }
                    result
                },
            );
            assert!(scans.next().is_none());
        }
    }

    #[test]
    fn a_wake_during_wait_for_vsync_is_cleared_before_the_next_park() {
        use gpui::FrameRequestSource::{LocalSchedule, NativeCallback};

        let worker = VsyncWorker::default();
        let mut scans = [
            (LocalSchedule, Some(true)),
            (NativeCallback, Some(false)),
            (NativeCallback, None),
        ]
        .into_iter();
        worker.run(
            || {
                worker.wake();
                NativeCallback
            },
            || Ok(()),
            |_, source| {
                let (expected, result) = scans.next().unwrap();
                assert_eq!(source, expected);
                if result == Some(false) {
                    worker.wake_for_vsync();
                }
                result
            },
        );
        assert!(scans.next().is_none());
    }

    #[test]
    fn a_paced_wake_after_idle_begin_scan_is_not_swallowed_by_check_device() {
        let worker = VsyncWorker::default();
        assert_eq!(worker.begin_scan(false, Some(0)), Some(0));
        worker.wake_for_vsync();
        assert_eq!(worker.check_device_with(Some(0), || Ok(())), Some(0));
        assert!(!worker.wait_while_idle(0, Duration::ZERO).timed_out());
        assert_eq!(worker.begin_scan(false, Some(0)), None);
    }

    #[test]
    fn idle_timeout_uses_local_schedule_without_waiting_for_vsync() {
        let worker = VsyncWorker::default();
        let mut waited = false;
        let mut scan = 0;
        worker.run(
            || {
                waited = true;
                gpui::FrameRequestSource::NativeCallback
            },
            || Ok(()),
            |_, source| {
                scan += 1;
                assert_eq!(source, gpui::FrameRequestSource::LocalSchedule);
                if scan == 1 { Some(false) } else { None }
            },
        );
        assert_eq!(scan, 2);
        assert!(!waited);
    }
}
