use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::FrameRequestSource;
use gpui_util::ResultExt;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
    System::Performance::QueryPerformanceFrequency,
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

use crate::vsync_cadence::{
    DEFAULT_VSYNC_INTERVAL, VSYNC_INTERVAL_THRESHOLD, VSyncCadence, WaitDecision,
    duration_from_qpc,
};

pub(crate) struct VSyncProvider {
    epoch: Instant,
    cadence: VSyncCadence,
    f: Box<dyn Fn() -> bool>,
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f = Box::new(|| unsafe { DwmFlush().is_ok() });
        Self {
            epoch: Instant::now(),
            cadence: VSyncCadence::new(interval),
            f,
        }
    }

    pub(crate) fn wait_for_vsync(&mut self) -> FrameRequestSource {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        let now = vsync_start.saturating_duration_since(self.epoch) + elapsed;
        match self.cadence.on_wait_finished(now, wait_succeeded, elapsed) {
            WaitDecision::NativeCallback => FrameRequestSource::NativeCallback,
            WaitDecision::FallbackSleep(sleep) => {
                log::trace!("VSyncProvider::wait_for_vsync() took less time than expected");
                if !sleep.is_zero() {
                    std::thread::sleep(sleep);
                }
                FrameRequestSource::LocalSchedule
            }
            WaitDecision::Suspended => FrameRequestSource::LocalSchedule,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_interval(&mut self, interval: Duration) {
        self.cadence.set_interval(interval);
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    duration_from_qpc(counts, ticks_per_second).unwrap_or(DEFAULT_VSYNC_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let mut provider = VSyncProvider {
            epoch: Instant::now(),
            cadence: VSyncCadence::new(DEFAULT_VSYNC_INTERVAL),
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                true
            }),
        };

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let mut provider = VSyncProvider {
            epoch: Instant::now(),
            cadence: VSyncCadence::new(DEFAULT_VSYNC_INTERVAL),
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                false
            }),
        };

        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
    }
}
