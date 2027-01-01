use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::{DisplayId, FrameRequestSource};
use gpui_util::ResultExt;
use smallvec::SmallVec;
use windows::Win32::{
    Foundation::HWND,
    Graphics::{
        Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
        Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput},
        Gdi::HMONITOR,
    },
    System::Performance::QueryPerformanceFrequency,
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // SAFETY: The output pointer is valid for the duration of the call.
    if unsafe { QueryPerformanceFrequency(&mut frequency) }.is_err() {
        return 0;
    }
    frequency.try_into().unwrap_or_default()
});

use crate::vsync_cadence::{
    DEFAULT_VSYNC_INTERVAL, VSYNC_INTERVAL_THRESHOLD, VSyncCadence, WaitClock, WaitDecision,
    duration_from_qpc, wait_for_cadence,
};

struct SystemWaitClock {
    epoch: Instant,
}

impl WaitClock for SystemWaitClock {
    fn now(&self) -> Duration {
        self.epoch.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// What paces a window's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameClock {
    /// The compositor, which ticks at the rate of the fastest display.
    Compositor,
    /// The vertical blanks of a display slower than the compositor.
    Display(DisplayId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlowDisplay {
    pub(crate) id: DisplayId,
    interval: Duration,
}

/// The displays that refresh too slowly to follow the compositor clock.
/// Displays with an unknown rate follow it.
pub(crate) fn slow_displays(
    displays: impl IntoIterator<Item = (DisplayId, Option<Duration>)>,
) -> SmallVec<[SlowDisplay; 2]> {
    let displays: SmallVec<[SlowDisplay; 4]> = displays
        .into_iter()
        .filter_map(|(id, interval)| interval.map(|interval| SlowDisplay { id, interval }))
        .collect();
    let Some(fastest) = displays.iter().map(|display| display.interval).min() else {
        return SmallVec::new();
    };
    // Nominally equal modes can differ slightly, such as 59.94 and 60 Hz.
    let threshold = fastest.mul_f64(1.1);
    displays
        .into_iter()
        .filter(|display| display.interval > threshold)
        .collect()
}

pub(crate) struct VSyncProvider {
    cadence: VSyncCadence,
    clock: Box<dyn WaitClock>,
    wait: Box<dyn Fn() -> bool>,
}

impl VSyncProvider {
    pub(crate) fn for_display(display: SlowDisplay) -> Self {
        let SlowDisplay { id, interval } = display;
        let output = dxgi_output(HMONITOR(u64::from(id) as _))
            .context("Failed to find the display's DXGI output")
            .log_err();
        Self::new(interval, move || {
            output.as_ref().is_some_and(|output| {
                // SAFETY: The closure owns the output, and the wait takes no pointers.
                unsafe { output.WaitForVBlank() }.is_ok()
            })
        })
    }

    pub(crate) fn compositor() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        Self::new(interval, || {
            // SAFETY: DwmFlush takes no pointers and waits for the compositor.
            unsafe { DwmFlush().is_ok() }
        })
    }

    fn new(interval: Duration, wait: impl Fn() -> bool + 'static) -> Self {
        Self {
            cadence: VSyncCadence::new(interval),
            clock: Box::new(SystemWaitClock {
                epoch: Instant::now(),
            }),
            wait: Box::new(wait),
        }
    }

    pub(crate) fn wait_for_vsync(&mut self) -> FrameRequestSource {
        match wait_for_cadence(&mut self.cadence, self.clock.as_ref(), || (self.wait)()) {
            WaitDecision::NativeCallback => FrameRequestSource::NativeCallback,
            WaitDecision::FallbackSleep(_) => {
                log::trace!("VSyncProvider::wait_for_vsync() took less time than expected");
                FrameRequestSource::LocalSchedule
            }
        }
    }

    pub(crate) fn refresh_interval(&mut self) {
        let interval = get_dwm_interval()
            .context("Failed to refresh DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        self.set_interval(interval);
    }

    pub(crate) fn set_interval(&mut self, interval: Duration) {
        self.cadence.set_interval(interval);
    }
}

fn dxgi_output(monitor: HMONITOR) -> Result<IDXGIOutput> {
    // SAFETY: This takes no pointers and returns an owned interface.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    // SAFETY: The factory is live, and the call returns an owned interface.
    (0..)
        .map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok())
        .flat_map(|adapter| {
            // SAFETY: The adapter is live, and the call returns an owned interface.
            (0..).map_while(move |index| unsafe { adapter.EnumOutputs(index) }.ok())
        })
        .find(|output| {
            // SAFETY: The output is live, and the description is returned by value.
            unsafe { output.GetDesc() }.is_ok_and(|desc| desc.Monitor == monitor)
        })
        .context("no output shows this display")
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: The timing structure is fully initialized, including cbSize.
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    Ok(refresh_interval(&timing_info, *QPC_TICKS_PER_SECOND))
}

fn refresh_interval(timing: &DWM_TIMING_INFO, frequency: u64) -> Duration {
    // DWM has reported a qpcRefreshPeriod of 60 ticks. In that case use the
    // refresh rate in frames per second, inverted to seconds per frame.
    retrieve_duration(timing.qpcRefreshPeriod, frequency)
        .or_else(|| {
            retrieve_duration(
                timing.rateRefresh.uiDenominator.into(),
                timing.rateRefresh.uiNumerator.into(),
            )
        })
        .unwrap_or(DEFAULT_VSYNC_INTERVAL)
}

fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Option<Duration> {
    if counts > ticks_per_second {
        return None;
    }

    duration_from_qpc(counts, ticks_per_second)
        .filter(|interval| *interval >= VSYNC_INTERVAL_THRESHOLD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vsync_cadence::FakeClock;
    use std::rc::Rc;

    fn timing(period: u64, numerator: u32, denominator: u32) -> DWM_TIMING_INFO {
        let mut timing = DWM_TIMING_INFO {
            qpcRefreshPeriod: period,
            ..Default::default()
        };
        timing.rateRefresh.uiNumerator = numerator;
        timing.rateRefresh.uiDenominator = denominator;
        timing
    }

    struct SharedClock(Rc<FakeClock>);

    impl WaitClock for SharedClock {
        fn now(&self) -> Duration {
            self.0.now()
        }

        fn sleep(&self, duration: Duration) {
            self.0.sleep(duration);
        }
    }

    fn provider_with(
        interval: Duration,
        clock: Rc<FakeClock>,
        wait: impl Fn() -> bool + 'static,
    ) -> VSyncProvider {
        VSyncProvider {
            cadence: VSyncCadence::new(interval),
            clock: Box::new(SharedClock(clock)),
            wait: Box::new(wait),
        }
    }

    #[test]
    fn only_displays_slower_than_the_fastest_need_their_own_clock() {
        let hz = |rate: f64| Some(Duration::from_secs_f64(1. / rate));
        let slow = |rates: &[Option<Duration>]| -> Vec<u64> {
            let displays = rates.iter().zip(1..);
            slow_displays(displays.map(|(interval, id)| (DisplayId::new(id), *interval)))
                .into_iter()
                .map(|display| display.id.into())
                .collect()
        };

        assert_eq!(slow(&[hz(60.), hz(144.), hz(120.), None]), [1, 3]);
        assert_eq!(slow(&[hz(60.), hz(59.)]), [0; 0]);
        assert_eq!(slow(&[hz(60.)]), [0; 0]);
        assert_eq!(slow(&[None, None]), [0; 0]);
    }

    #[test]
    fn qpc_frequency_need_not_be_a_whole_number_of_mhz() {
        assert_eq!(
            refresh_interval(&timing(240_000, 120, 1), 14_400_000),
            Duration::from_nanos(16_666_666)
        );
    }

    #[test]
    fn implausible_qpc_period_uses_the_fractional_refresh_rate() {
        for period in [60, 10_000_001] {
            assert_eq!(
                refresh_interval(&timing(period, 60_000, 1001), 10_000_000),
                Duration::from_nanos(16_683_333)
            );
        }
    }

    #[test]
    fn one_second_is_valid_but_missing_timing_uses_the_default() {
        assert_eq!(
            refresh_interval(&timing(10_000_000, 0, 0), 10_000_000),
            Duration::from_secs(1)
        );
        assert_eq!(
            refresh_interval(&timing(0, 0, 0), 0),
            DEFAULT_VSYNC_INTERVAL
        );
    }

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let clock = Rc::new(FakeClock::new());
        let wait_clock = clock.clone();
        let mut provider = provider_with(DEFAULT_VSYNC_INTERVAL, clock.clone(), move || {
            wait_clock.advance(VSYNC_INTERVAL_THRESHOLD * 2);
            true
        });

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
        assert!(clock.sleeps().is_empty());
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let clock = Rc::new(FakeClock::new());
        let wait_clock = clock.clone();
        let mut provider = provider_with(DEFAULT_VSYNC_INTERVAL, clock.clone(), move || {
            wait_clock.advance(VSYNC_INTERVAL_THRESHOLD * 2);
            false
        });

        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
        assert!(clock.sleeps().iter().all(|sleep| !sleep.is_zero()));
    }

    #[test]
    fn delayed_wait_recovers_without_a_zero_sleep_burst() {
        let interval = Duration::from_nanos(8_333_333);
        let clock = Rc::new(FakeClock::new());
        let wait_clock = clock.clone();
        let mut provider = provider_with(interval, clock.clone(), move || {
            wait_clock.advance(Duration::from_millis(8));
            true
        });
        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );

        clock.advance(Duration::from_millis(200));
        let wait_clock = clock.clone();
        provider.wait = Box::new(move || {
            wait_clock.advance(Duration::ZERO);
            false
        });
        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
        assert_eq!(clock.sleeps().last().copied(), Some(interval));
    }

    #[test]
    fn fallback_deadlines_follow_the_injected_clock_without_wall_sleep() {
        let interval = DEFAULT_VSYNC_INTERVAL;
        let clock = Rc::new(FakeClock::with_overshoot(Duration::from_micros(1_200)));
        let mut provider = provider_with(interval, clock.clone(), || false);

        for _ in 0..60 {
            assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
        }

        let drift = clock.now().abs_diff(interval * 60);
        assert!(
            drift <= Duration::from_millis(2),
            "expected drift <= 2ms, got {drift:?}"
        );
        assert_eq!(clock.sleeps().len(), 60);
    }

    #[test]
    fn set_interval_updates_cadence_for_subsequent_fallback() {
        let hz120 = Duration::from_nanos(8_333_333);
        let clock = Rc::new(FakeClock::new());
        let mut provider = provider_with(DEFAULT_VSYNC_INTERVAL, clock.clone(), || false);
        provider.set_interval(hz120);
        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
        assert_eq!(clock.sleeps(), vec![hz120]);
    }
}
