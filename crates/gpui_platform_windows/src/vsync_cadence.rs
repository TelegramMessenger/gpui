use std::time::Duration;

pub const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_nanos(16_666_667); // ~60 Hz
pub const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const MIN_REFRESH_INTERVAL: Duration = Duration::from_micros(1_000); // 1000 Hz cap
const MAX_REFRESH_INTERVAL: Duration = Duration::from_millis(100); // 10 Hz floor

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitDecision {
    NativeCallback,
    FallbackSleep(Duration),
    Suspended,
}

pub fn duration_from_qpc(counts: u64, ticks_per_second: u64) -> Option<Duration> {
    if ticks_per_second == 0 {
        return None;
    }
    let nanos = (counts as u128).saturating_mul(1_000_000_000) / (ticks_per_second as u128);
    let nanos = nanos.min(u64::MAX as u128) as u64;
    Some(Duration::from_nanos(nanos))
}

#[derive(Clone, Debug)]
pub struct VSyncCadence {
    interval: Duration,
    next_deadline: Option<Duration>,
    suspended: bool,
    pending_request: bool,
}

impl Default for VSyncCadence {
    fn default() -> Self {
        Self::new(DEFAULT_VSYNC_INTERVAL)
    }
}

impl VSyncCadence {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: clamp_interval(interval),
            next_deadline: None,
            suspended: false,
            pending_request: false,
        }
    }

    #[cfg(test)]
    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn set_interval(&mut self, interval: Duration) {
        let clamped = clamp_interval(interval);
        if clamped != self.interval {
            self.interval = clamped;
            self.next_deadline = None;
        }
    }

    #[cfg(test)]
    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
        if suspended {
            self.next_deadline = None;
            self.pending_request = false;
        }
    }

    #[cfg(test)]
    pub fn request_frame(&mut self) -> bool {
        if self.suspended || self.pending_request {
            return false;
        }
        self.pending_request = true;
        true
    }

    /// Evaluates one compositor wait given an injected monotonic `now` timestamp
    /// and the elapsed duration spent inside the native wait call.
    pub fn on_wait_finished(
        &mut self,
        now: Duration,
        wait_succeeded: bool,
        elapsed: Duration,
    ) -> WaitDecision {
        self.pending_request = false;
        if self.suspended {
            self.next_deadline = None;
            return WaitDecision::Suspended;
        }

        if wait_succeeded && elapsed >= VSYNC_INTERVAL_THRESHOLD {
            self.next_deadline = Some(now.saturating_add(self.interval));
            return WaitDecision::NativeCallback;
        }

        // Advance from the previous target deadline when still within one interval
        // so fallback ticks do not accumulate sleep overshoot or wait time drift.
        let base = match self.next_deadline {
            Some(prev) if prev.saturating_add(self.interval) >= now => prev,
            _ => now,
        };
        let target = base.saturating_add(self.interval);
        let sleep = target.saturating_sub(now);
        self.next_deadline = Some(target);
        WaitDecision::FallbackSleep(sleep)
    }
}

fn clamp_interval(interval: Duration) -> Duration {
    if interval < MIN_REFRESH_INTERVAL || interval > MAX_REFRESH_INTERVAL {
        DEFAULT_VSYNC_INTERVAL
    } else {
        interval
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_from_qpc_handles_high_refresh_and_zero_frequency() {
        assert_eq!(duration_from_qpc(1, 0), None);
        assert_eq!(
            duration_from_qpc(1, 120),
            Some(Duration::from_nanos(8_333_333))
        );
        assert_eq!(
            duration_from_qpc(1, 60),
            Some(Duration::from_nanos(16_666_666))
        );
        assert_eq!(
            duration_from_qpc(100, 10_000_000),
            Some(Duration::from_micros(10))
        );
    }

    #[test]
    fn fallback_deadlines_do_not_drift_over_sixty_ticks() {
        let interval = Duration::from_nanos(16_666_667);
        let mut cadence = VSyncCadence::new(interval);
        let mut now = Duration::ZERO;

        for _ in 0..60 {
            let WaitDecision::FallbackSleep(sleep) =
                cadence.on_wait_finished(now, false, Duration::from_micros(300))
            else {
                panic!("expected FallbackSleep");
            };
            // Simulate 1.2ms sleep overshoot on every frame.
            now = now + sleep + Duration::from_micros(1_200);
        }

        let expected = interval * 60;
        let drift = now.abs_diff(expected);
        assert!(
            drift <= Duration::from_millis(2),
            "expected drift <= 2ms, got {drift:?}"
        );
    }

    #[test]
    fn monitor_refresh_change_resets_deadline_cadence() {
        let hz60 = Duration::from_nanos(16_666_667);
        let hz120 = Duration::from_nanos(8_333_333);
        let mut cadence = VSyncCadence::new(hz60);

        let d1 = cadence.on_wait_finished(Duration::ZERO, true, Duration::from_millis(16));
        assert_eq!(d1, WaitDecision::NativeCallback);

        cadence.set_interval(hz120);
        assert_eq!(cadence.interval(), hz120);
        let d2 = cadence.on_wait_finished(Duration::from_millis(20), false, Duration::ZERO);
        assert_eq!(d2, WaitDecision::FallbackSleep(hz120));
    }

    #[test]
    fn coalesce_requests_and_skip_work_when_suspended() {
        let mut cadence = VSyncCadence::default();
        assert!(cadence.request_frame());
        assert!(!cadence.request_frame());

        cadence.set_suspended(true);
        assert!(!cadence.request_frame());
        assert_eq!(
            cadence.on_wait_finished(Duration::from_millis(100), true, Duration::from_millis(16)),
            WaitDecision::Suspended
        );

        cadence.set_suspended(false);
        assert!(cadence.request_frame());
    }

    #[test]
    fn delayed_wait_resets_deadline_instead_of_burst_sleeping_zero() {
        let interval = Duration::from_nanos(8_333_333);
        let mut cadence = VSyncCadence::new(interval);
        let _ = cadence.on_wait_finished(Duration::ZERO, true, Duration::from_millis(8));
        // Simulate a 200ms stall; next fallback should pace cleanly from `now`.
        let res = cadence.on_wait_finished(Duration::from_millis(200), false, Duration::ZERO);
        assert_eq!(res, WaitDecision::FallbackSleep(interval));
    }
}
