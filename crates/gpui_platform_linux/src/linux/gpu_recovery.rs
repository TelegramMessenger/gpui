use calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};

const INITIAL_DELAY: Duration = Duration::from_millis(350);
const MAX_DELAY: Duration = Duration::from_secs(10);
const MAX_ATTEMPTS: u32 = 10;

#[derive(Clone, Copy, Default)]
struct RecoveryState {
    pending: bool,
    attempts: u32,
}

#[derive(Default)]
pub(super) struct GpuRecovery(Rc<Cell<RecoveryState>>);

impl GpuRecovery {
    fn delay_for_attempt(attempt: u32) -> Option<Duration> {
        if attempt >= MAX_ATTEMPTS {
            return None;
        }
        let multiplier = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
        Some(INITIAL_DELAY.saturating_mul(multiplier).min(MAX_DELAY))
    }

    pub(super) fn schedule<C: 'static, W: 'static>(
        &self,
        handle: &LoopHandle<'_, ()>,
        client: Weak<RefCell<C>>,
        windows: fn(&C) -> Vec<W>,
        wake: fn(&W),
    ) {
        self.schedule_with(handle, Timer::from_duration, move || {
            let Some(client) = client.upgrade() else {
                return;
            };
            let windows = windows(&client.borrow());
            for window in windows {
                wake(&window);
            }
        });
    }

    /// Resets the retry attempt counter after a successful recovery or explicit surface
    /// reconfigure so future recovery attempts start from the initial delay again.
    pub(super) fn reset(&self) {
        let mut state = self.0.get();
        state.attempts = 0;
        self.0.set(state);
    }

    #[cfg(test)]
    pub(super) fn exhaust_for_test(&self) {
        self.0.set(RecoveryState {
            pending: false,
            attempts: MAX_ATTEMPTS + 1,
        });
    }

    #[cfg(test)]
    pub(super) fn is_pending_for_test(&self) -> bool {
        self.0.get().pending
    }

    fn schedule_with(
        &self,
        handle: &LoopHandle<'_, ()>,
        make_timer: impl FnOnce(Duration) -> Timer,
        mut wake_windows: impl FnMut() + 'static,
    ) -> Option<Duration> {
        let mut state = self.0.get();
        if state.pending {
            return None;
        }
        let Some(delay) = Self::delay_for_attempt(state.attempts) else {
            if state.attempts == MAX_ATTEMPTS {
                state.attempts = MAX_ATTEMPTS + 1;
                self.0.set(state);
                log::warn!(
                    "GPU recovery stopped after {MAX_ATTEMPTS} attempts; waiting for a surface reconfigure"
                );
            }
            return None;
        };
        state.pending = true;
        state.attempts += 1;
        self.0.set(state);

        let shared = self.0.clone();
        if let Err(error) = handle.insert_source(make_timer(delay), move |_, (), _| {
            let mut state = shared.get();
            state.pending = false;
            shared.set(state);
            wake_windows();
            TimeoutAction::Drop
        }) {
            let mut state = self.0.get();
            state.pending = false;
            state.attempts = state.attempts.saturating_sub(1);
            self.0.set(state);
            log::error!("Failed to schedule GPU recovery: {error}");
            return None;
        }
        Some(delay)
    }

    pub(super) fn log_attempt_error(error: &anyhow::Error) {
        if !error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        {
            log::warn!("GPU recovery failed: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;

    #[test]
    fn two_windows_share_one_wake_and_a_retry_can_arm_another() {
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let recovery = GpuRecovery::default();
        let wakes = Rc::new(Cell::new(0));

        for attempt in 1..=2 {
            let mut scheduled = Vec::new();
            for _ in 0..2 {
                let wakes = wakes.clone();
                scheduled.push(recovery.schedule_with(
                    &event_loop.handle(),
                    |_| Timer::immediate(),
                    move || {
                        wakes.set(wakes.get() + 1);
                    },
                ));
            }
            assert!(scheduled[0].is_some());
            assert_eq!(scheduled[1], None);
            assert_eq!(wakes.get(), attempt - 1);
            event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
            assert_eq!(wakes.get(), attempt);
        }
    }

    #[test]
    fn exponential_backoff_caps_and_stops_until_reset() {
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let recovery = GpuRecovery::default();
        let wakes = Rc::new(Cell::new(0));

        let expected = [
            Duration::from_millis(350),
            Duration::from_millis(700),
            Duration::from_millis(1_400),
            Duration::from_millis(2_800),
            Duration::from_millis(5_600),
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(10),
            Duration::from_secs(10),
        ];
        assert_eq!(expected.len() as u32, MAX_ATTEMPTS);

        let mut observed = Vec::new();
        for _ in 0..MAX_ATTEMPTS {
            let wakes = wakes.clone();
            let delay = recovery.schedule_with(
                &event_loop.handle(),
                |_| Timer::immediate(),
                move || {
                    wakes.set(wakes.get() + 1);
                },
            );
            observed.push(delay.expect("attempt within cap should schedule"));
            event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
        }
        assert_eq!(observed, expected);
        assert_eq!(wakes.get(), MAX_ATTEMPTS);

        // Once the retry cap is reached, no more timers are armed.
        for _ in 0..3 {
            let wakes = wakes.clone();
            let delay = recovery.schedule_with(
                &event_loop.handle(),
                |_| Timer::immediate(),
                move || {
                    wakes.set(wakes.get() + 1);
                },
            );
            assert_eq!(delay, None);
        }
        event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
        assert_eq!(wakes.get(), MAX_ATTEMPTS);

        // Resetting restores the initial 350 ms delay and re-enables scheduling.
        recovery.reset();
        let wakes_after_reset = wakes.clone();
        let first_after_reset = recovery.schedule_with(
            &event_loop.handle(),
            |_| Timer::immediate(),
            move || {
                wakes_after_reset.set(wakes_after_reset.get() + 1);
            },
        );
        assert_eq!(first_after_reset, Some(INITIAL_DELAY));
        event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
        assert_eq!(wakes.get(), MAX_ATTEMPTS + 1);
    }
}
