use crate::{BackgroundExecutor, Timer};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
    task,
    time::Duration,
};

/// A helper trait for building complex objects with imperative conditionals in a fluent style.
pub trait FluentBuilder {
    /// Imperatively modify self with the given closure.
    fn map<U>(self, f: impl FnOnce(Self) -> U) -> U
    where
        Self: Sized,
    {
        f(self)
    }

    /// Conditionally modify self with the given closure.
    fn when(self, condition: bool, then: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if condition { then(this) } else { this })
    }

    /// Conditionally modify self with the given closure.
    fn when_else(
        self,
        condition: bool,
        then: impl FnOnce(Self) -> Self,
        else_fn: impl FnOnce(Self) -> Self,
    ) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if condition { then(this) } else { else_fn(this) })
    }

    /// Conditionally unwrap and modify self with the given closure, if the given option is Some.
    fn when_some<T>(self, option: Option<T>, then: impl FnOnce(Self, T) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| {
            if let Some(value) = option {
                then(this, value)
            } else {
                this
            }
        })
    }
    /// Conditionally unwrap and modify self with the given closure, if the given option is None.
    fn when_none<T>(self, option: &Option<T>, then: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized,
    {
        self.map(|this| if option.is_some() { this } else { then(this) })
    }
}

/// Extensions for Future types that provide additional combinators and utilities.
pub trait FutureExt {
    /// Requires a Future to complete before the specified duration has elapsed.
    /// Similar to tokio::timeout.
    fn with_timeout(self, timeout: Duration, executor: &BackgroundExecutor) -> WithTimeout<Self>
    where
        Self: Sized;
}

impl<T: Future> FutureExt for T {
    fn with_timeout(self, timeout: Duration, executor: &BackgroundExecutor) -> WithTimeout<Self>
    where
        Self: Sized,
    {
        WithTimeout {
            future: self,
            timer: executor.timer(timeout),
        }
    }
}

#[pin_project::pin_project]
pub struct WithTimeout<T> {
    #[pin]
    future: T,
    #[pin]
    timer: Timer,
}

#[derive(Debug, thiserror::Error)]
#[error("Timed out before future resolved")]
/// Error returned by with_timeout when the timeout duration elapsed before the future resolved
pub struct Timeout;

impl<T: Future> Future for WithTimeout<T> {
    type Output = Result<T::Output, Timeout>;

    fn poll(self: Pin<&mut Self>, cx: &mut task::Context) -> task::Poll<Self::Output> {
        let this = self.project();

        if let task::Poll::Ready(output) = this.future.poll(cx) {
            task::Poll::Ready(Ok(output))
        } else if this.timer.poll(cx).is_ready() {
            task::Poll::Ready(Err(Timeout))
        } else {
            task::Poll::Pending
        }
    }
}

/// Increment the given atomic counter if it is not zero.
/// Return the new value of the counter.
pub(crate) fn atomic_incr_if_not_zero(counter: &AtomicUsize) -> usize {
    let mut loaded = counter.load(SeqCst);
    loop {
        if loaded == 0 {
            return 0;
        }
        match counter.compare_exchange_weak(loaded, loaded + 1, SeqCst, SeqCst) {
            Ok(x) => return x + 1,
            Err(actual) => loaded = actual,
        }
    }
}

/// Rounds to the nearest integer with 0.5 ties toward zero.
///
/// Layout and painting round thousands of edges per frame. `f32::ceil` is a function call here,
/// because SSE4.1 isn't part of the x86-64 baseline.
#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    not(target_feature = "sse4.1")
))]
#[inline]
pub(crate) fn round_half_toward_zero(value: f32) -> f32 {
    // From this number on, every `f32` is an integer. Adding it to a smaller number leaves no
    // bits for a fraction, so the sum is rounded to an integer, with ties to even.
    const FIRST_WITHOUT_FRACTION: f32 = (1u32 << 23) as f32;

    let magnitude = value.abs();
    if magnitude < FIRST_WITHOUT_FRACTION {
        let nearest = magnitude + FIRST_WITHOUT_FRACTION - FIRST_WITHOUT_FRACTION;
        let is_tie_rounded_up = nearest - magnitude == 0.5;
        (nearest - f32::from(u8::from(is_tie_rounded_up))).copysign(value)
    } else {
        value
    }
}

/// Rounds to the nearest integer with 0.5 ties toward zero.
#[cfg(not(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    not(target_feature = "sse4.1")
)))]
#[inline]
pub(crate) fn round_half_toward_zero(value: f32) -> f32 {
    if value.abs() >= (1u32 << 23) as f32 {
        value
    } else {
        (value.abs() - 0.5).ceil().copysign(value)
    }
}

#[inline]
pub(crate) fn round_half_toward_zero_f64(value: f64) -> f64 {
    if value.abs() >= (1u64 << 52) as f64 {
        value
    } else {
        (value.abs() - 0.5).ceil().copysign(value)
    }
}

/// Rounds to the nearest device pixel with 0.5 ties toward zero. Content that scrolls by whole
/// device pixels adds a float error to an edge at a tie, so a tie is recognized within
/// [`DEVICE_PIXEL_TOLERANCE`].
#[inline]
pub(crate) fn round_to_device_pixel(logical: f32, scale_factor: f32) -> f32 {
    let device = logical * scale_factor;
    round_half_toward_zero((device.abs() - DEVICE_PIXEL_TOLERANCE).copysign(device))
}

#[inline]
pub(crate) fn round_stroke_to_device_pixel(logical: f32, scale_factor: f32) -> f32 {
    if logical > 0.0 {
        round_to_device_pixel(logical, scale_factor).max(1.0)
    } else {
        0.0
    }
}

/// Layout bounds are device pixels divided by the scale factor, so scaling them back can miss a
/// whole device pixel by a float error. Rounding outward ignores errors up to this size, which
/// would otherwise cover one more pixel.
pub(crate) const DEVICE_PIXEL_TOLERANCE: f32 = 1. / 256.;

/// Scales a length without rounding it, except to correct the float error of a length that
/// was a whole number of device pixels.
#[inline]
pub(crate) fn scale_to_device_pixels(logical: f32, scale_factor: f32) -> f32 {
    let device = logical * scale_factor;
    let whole = device.round();
    if (device - whole).abs() <= DEVICE_PIXEL_TOLERANCE {
        whole
    } else {
        device
    }
}

#[inline]
pub(crate) fn floor_to_device_pixel(logical: f32, scale_factor: f32) -> f32 {
    (logical * scale_factor + DEVICE_PIXEL_TOLERANCE).floor()
}

#[inline]
pub(crate) fn ceil_to_device_pixel(logical: f32, scale_factor: f32) -> f32 {
    (logical * scale_factor - DEVICE_PIXEL_TOLERANCE).ceil()
}

#[cfg(test)]
mod tests {
    use crate::{Task, TestAppContext};

    use super::*;

    #[test]
    fn round_half_toward_zero_matches_its_definition_with_ceil() {
        const FIRST_WITHOUT_FRACTION: f32 = (1u32 << 23) as f32;
        let assert_same = |value: f32| {
            for value in [value, -value] {
                let expected = (value.abs() - 0.5).ceil().copysign(value);
                let rounded = round_half_toward_zero(value);
                assert_eq!(rounded.to_bits(), expected.to_bits(), "{value:?}");
            }
        };
        for whole in (0..4_096u32).chain((1 << 23) - 4_096..1 << 23) {
            for value in [whole as f32, whole as f32 + 0.5] {
                assert_same(value.next_down().max(0.));
                assert_same(value);
                assert_same(value.next_up().min(FIRST_WITHOUT_FRACTION.next_down()));
            }
        }
        // Every exponent, with a spread of mantissas.
        for bits in (0..FIRST_WITHOUT_FRACTION.to_bits()).step_by(4_093) {
            assert_same(f32::from_bits(bits));
        }
    }

    #[test]
    fn test_round_half_toward_zero() {
        // Midpoint ties go toward zero
        assert_eq!(round_half_toward_zero(0.5), 0.0);
        assert_eq!(round_half_toward_zero(1.5), 1.0);
        assert_eq!(round_half_toward_zero(2.5), 2.0);
        assert_eq!(round_half_toward_zero(-0.5), 0.0);
        assert_eq!(round_half_toward_zero(-1.5), -1.0);
        assert_eq!(round_half_toward_zero(-2.5), -2.0);

        // Non-midpoint values round to nearest
        assert_eq!(round_half_toward_zero(1.5001), 2.0);
        assert_eq!(round_half_toward_zero(1.4999), 1.0);
        assert_eq!(round_half_toward_zero(-1.5001), -2.0);
        assert_eq!(round_half_toward_zero(-1.4999), -1.0);

        // Integers are unchanged
        assert_eq!(round_half_toward_zero(0.0), 0.0);
        assert_eq!(round_half_toward_zero(3.0), 3.0);
        assert_eq!(round_half_toward_zero(-3.0), -3.0);
    }

    #[test]
    fn test_round_half_toward_zero_large_exact_integers() {
        for value in [8_388_609.0_f32, 16_777_215.0_f32] {
            assert_eq!(round_half_toward_zero(value), value);
            assert_eq!(round_half_toward_zero(-value), -value);
        }
        for value in [4_503_599_627_370_497.0_f64, 9_007_199_254_740_991.0_f64] {
            assert_eq!(round_half_toward_zero_f64(value), value);
            assert_eq!(round_half_toward_zero_f64(-value), -value);
        }

        assert_eq!(round_half_toward_zero(0.5), 0.0);
        assert_eq!(round_half_toward_zero(-0.5), 0.0);
        assert_eq!(round_half_toward_zero(1.5), 1.0);
        assert_eq!(round_half_toward_zero(-1.5), -1.0);
        assert_eq!(round_half_toward_zero(8_388_607.5), 8_388_607.0);
        assert_eq!(round_half_toward_zero(-8_388_607.5), -8_388_607.0);
        assert_eq!(round_half_toward_zero(0.0).to_bits(), 0.0_f32.to_bits());
        assert_eq!(round_half_toward_zero(-0.0).to_bits(), (-0.0_f32).to_bits());
        assert_eq!(round_half_toward_zero(f32::INFINITY), f32::INFINITY);
        assert_eq!(round_half_toward_zero(f32::NEG_INFINITY), f32::NEG_INFINITY);
        assert!(round_half_toward_zero(f32::NAN).is_nan());

        assert_eq!(round_half_toward_zero_f64(0.5), 0.0);
        assert_eq!(round_half_toward_zero_f64(-0.5), 0.0);
        assert_eq!(round_half_toward_zero_f64(1.5), 1.0);
        assert_eq!(round_half_toward_zero_f64(-1.5), -1.0);
        assert_eq!(
            round_half_toward_zero_f64(4_503_599_627_370_495.5),
            4_503_599_627_370_495.0
        );
        assert_eq!(
            round_half_toward_zero_f64(-4_503_599_627_370_495.5),
            -4_503_599_627_370_495.0
        );
        assert_eq!(round_half_toward_zero_f64(0.0).to_bits(), 0.0_f64.to_bits());
        assert_eq!(
            round_half_toward_zero_f64(-0.0).to_bits(),
            (-0.0_f64).to_bits()
        );
        assert_eq!(round_half_toward_zero_f64(f64::INFINITY), f64::INFINITY);
        assert_eq!(
            round_half_toward_zero_f64(f64::NEG_INFINITY),
            f64::NEG_INFINITY
        );
        assert!(round_half_toward_zero_f64(f64::NAN).is_nan());
    }

    #[test]
    fn test_device_pixel_helpers() {
        // Snap uses half-toward-zero: 1.0 * 1.5 = 1.5 ties toward 1.0.
        assert_eq!(round_to_device_pixel(1.0, 1.5), 1.0);
        // Below the tie rounds down, above rounds up.
        assert_eq!(round_to_device_pixel(0.3, 2.0), 1.0);
        assert_eq!(round_to_device_pixel(1.4, 1.0), 1.0);
        assert_eq!(round_to_device_pixel(1.6, 1.0), 2.0);

        // Stroke uses snap, but clamps positive input up to at least 1dp.
        assert_eq!(round_stroke_to_device_pixel(0.0, 1.0), 0.0);
        assert_eq!(round_stroke_to_device_pixel(0.4, 1.0), 1.0);
        assert_eq!(round_stroke_to_device_pixel(0.5, 1.0), 1.0);
        assert_eq!(round_stroke_to_device_pixel(1.0, 1.5), 1.0);
        assert_eq!(round_stroke_to_device_pixel(1.6, 1.0), 2.0);

        // Cover's near edge floors, far edge ceils. Together they form a strict superset.
        assert_eq!(floor_to_device_pixel(0.3, 2.0), 0.0);
        assert_eq!(ceil_to_device_pixel(0.3, 2.0), 1.0);
        assert_eq!(floor_to_device_pixel(2.1, 1.0), 2.0);
        assert_eq!(ceil_to_device_pixel(2.1, 1.0), 3.0);

        // Integer device-pixel inputs are stable under all three.
        assert_eq!(round_to_device_pixel(2.0, 2.0), 4.0);
        assert_eq!(floor_to_device_pixel(2.0, 2.0), 4.0);
        assert_eq!(ceil_to_device_pixel(2.0, 2.0), 4.0);
    }

    #[test]
    fn test_round_stroke_to_device_pixel_non_positive_and_nan() {
        for scale_factor in [1.0, 1.5, 2.0] {
            for logical in [0.0, -0.0, -0.1, -1.0, f32::NEG_INFINITY, f32::NAN] {
                let rounded = round_stroke_to_device_pixel(logical, scale_factor);
                assert_eq!(
                    rounded, 0.0,
                    "logical={logical:?}, scale_factor={scale_factor}"
                );
                assert_eq!(
                    rounded.to_bits(),
                    0.0_f32.to_bits(),
                    "logical={logical:?}, scale_factor={scale_factor}"
                );
            }

            assert_eq!(round_stroke_to_device_pixel(0.1, scale_factor), 1.0);
            assert_eq!(round_stroke_to_device_pixel(0.4, scale_factor), 1.0);
        }

        assert_eq!(round_stroke_to_device_pixel(1.0, 1.0), 1.0);
        assert_eq!(round_stroke_to_device_pixel(1.0, 1.5), 1.0);
        assert_eq!(round_stroke_to_device_pixel(1.0, 2.0), 2.0);
        assert_eq!(round_stroke_to_device_pixel(2.0, 1.0), 2.0);
        assert_eq!(round_stroke_to_device_pixel(2.0, 1.5), 3.0);
        assert_eq!(round_stroke_to_device_pixel(2.0, 2.0), 4.0);
    }

    #[test]
    fn test_round_half_toward_zero_f64() {
        assert_eq!(round_half_toward_zero_f64(0.5), 0.0);
        assert_eq!(round_half_toward_zero_f64(-0.5), 0.0);
        assert_eq!(round_half_toward_zero_f64(1.5), 1.0);
        assert_eq!(round_half_toward_zero_f64(-1.5), -1.0);
        assert_eq!(round_half_toward_zero_f64(2.5001), 3.0);
    }

    #[gpui::test]
    async fn test_with_timeout(cx: &mut TestAppContext) {
        Task::ready(())
            .with_timeout(Duration::from_secs(1), &cx.executor())
            .await
            .expect("Timeout should be noop");

        let long_duration = Duration::from_secs(6000);
        let short_duration = Duration::from_secs(1);
        cx.executor()
            .timer(long_duration)
            .with_timeout(short_duration, &cx.executor())
            .await
            .expect_err("timeout should have triggered");

        let fut = cx
            .executor()
            .timer(long_duration)
            .with_timeout(short_duration, &cx.executor());
        cx.advance_clock(short_duration * 2);
        futures::FutureExt::now_or_never(fut)
            .unwrap_or_else(|| panic!("timeout should have triggered"))
            .expect_err("timeout");
    }
}
