use std::{ops::RangeInclusive, time::Duration};

use crate::{Hsla, Pixels, Rems, Rgba};

const CRITICAL_DAMPING_TOLERANCE: f64 = 1e-4;
const DEFAULT_SPRING_EPSILON: f32 = 0.001;

/// The physical parameters of a damped harmonic oscillator.
///
/// `stiffness` and `mass` must be finite and positive. `damping` must be finite
/// and non-negative.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringConfig {
    /// The spring stiffness, conventionally written as $k$.
    pub stiffness: f32,
    /// The viscous damping coefficient, conventionally written as $c$.
    pub damping: f32,
    /// The moving mass, conventionally written as $m$.
    pub mass: f32,
}

impl SpringConfig {
    /// Creates a spring from its physical parameters.
    pub const fn new(stiffness: f32, damping: f32, mass: f32) -> Self {
        Self {
            stiffness,
            damping,
            mass,
        }
    }

    /// Returns the natural angular frequency and damping ratio $(\omega_0, \zeta)$.
    pub fn canonical(&self) -> (f32, f32) {
        let (natural_frequency, damping_ratio) = self.canonical_f64();
        (natural_frequency as f32, damping_ratio as f32)
    }

    fn canonical_f64(&self) -> (f64, f64) {
        let stiffness = f64::from(self.stiffness);
        let mass = f64::from(self.mass);
        let natural_frequency = (stiffness / mass).sqrt();
        let damping_ratio = f64::from(self.damping) / (2.0 * (stiffness * mass).sqrt());
        (natural_frequency, damping_ratio)
    }

    /// Advances a spring toward a target that remains fixed for `delta_time`.
    ///
    /// This analytic step is independent of frame rate and preserves velocity,
    /// allowing an interrupted spring to be retargeted without restarting it.
    pub fn step(&self, state: SpringState, target: f32, delta_time: f32) -> SpringState {
        if delta_time == 0.0 {
            return state;
        }
        let [[a, b], [c, d]] = self.propagator_f64(delta_time);
        let target = f64::from(target);
        let position = f64::from(state.position);
        let displacement = position - target;
        let velocity = f64::from(state.velocity);

        SpringState {
            position: (self.transition_position(target, position, a, delta_time) + b * velocity)
                as f32,
            velocity: (c * displacement + d * velocity) as f32,
        }
    }

    /// Advances a spring toward a target moving at a constant velocity.
    ///
    /// A first-order hold avoids the frame-rate-dependent lag introduced by
    /// treating a dragged target as stationary between frames.
    pub fn step_ramp(
        &self,
        state: SpringState,
        target: f32,
        target_velocity: f32,
        delta_time: f32,
    ) -> SpringState {
        if delta_time == 0.0 {
            return state;
        }
        let [[a, b], [c, d]] = self.propagator_f64(delta_time);
        let target = f64::from(target);
        let position = f64::from(state.position);
        let displacement = position - target;
        let velocity = f64::from(state.velocity);
        let target_velocity = f64::from(target_velocity);
        let (travel, speed) = self.ramp_response(f64::from(delta_time), a, b);

        SpringState {
            position: (self.transition_position(target, position, a, delta_time)
                + b * velocity
                + travel * target_velocity) as f32,
            velocity: (c * displacement + d * velocity + speed * target_velocity) as f32,
        }
    }

    fn transition_position(&self, target: f64, position: f64, a: f64, time: f32) -> f64 {
        let one_minus_a = self.one_minus_a(f64::from(time));
        if one_minus_a.abs() < 0.5 {
            position + one_minus_a * (target - position)
        } else {
            target + a * (position - target)
        }
    }

    fn one_minus_a(&self, time: f64) -> f64 {
        let (frequency, ratio) = self.canonical_f64();
        let phase = frequency * time;

        if let Some((_, speed)) = small_phase_response(time, phase, ratio) {
            return speed;
        }

        if ratio < 1.0 - CRITICAL_DAMPING_TOLERANCE {
            let decay = ratio * frequency;
            let damped_frequency = frequency * (1.0 - ratio * ratio).sqrt();
            let angle = damped_frequency * time;
            let exponential = (-decay * time).exp();
            -(-decay * time).exp_m1()
                + exponential
                    * (2.0 * (angle / 2.0).sin().powi(2) - decay * angle.sin() / damped_frequency)
        } else if ratio > 1.0 + CRITICAL_DAMPING_TOLERANCE {
            let (slow_root, fast_root) = overdamped_roots(frequency, ratio);
            let slow_rate = -slow_root;
            let fast_rate = -fast_root;
            let denominator = fast_rate - slow_rate;
            (fast_rate * -((-slow_rate * time).exp_m1())
                - slow_rate * -((-fast_rate * time).exp_m1()))
                / denominator
        } else {
            let exponential = (-phase).exp();
            -(-phase).exp_m1() - exponential * phase
        }
    }

    // Response to a unit target velocity from rest: speed = 1 - a, travel = integral of speed.
    fn ramp_response(&self, time: f64, a: f64, b: f64) -> (f64, f64) {
        let (frequency, mut ratio) = self.canonical_f64();
        if (ratio - 1.0).abs() <= CRITICAL_DAMPING_TOLERANCE {
            ratio = 1.0;
        }

        let phase = frequency * time;
        if let Some(response) = small_phase_response(time, phase, ratio) {
            return response;
        }

        if ratio > 1.0 {
            let (slow, fast) = overdamped_roots(frequency, ratio);
            // a = exp(slow * time) - slow * b. Integrate without forming the steady-state lag.
            let z = slow * time;
            let change = z.exp_m1();
            let speed = self.one_minus_a(time);
            let integral = if z.abs() < 1e-3 {
                -time * z * (0.5 + z / 6.0 + z * z / 24.0)
            } else {
                time - change / slow
            };
            (integral + speed / fast, speed)
        } else {
            let speed = 1.0 - a;
            (time - b - 2.0 * ratio * speed / frequency, speed)
        }
    }

    /// Returns the exact state-transition matrix for a constant target.
    ///
    /// Materializing this matrix is useful when many springs share the same
    /// configuration and frame delta. A matrix must not be reused when the
    /// frame delta changes.
    pub fn propagator(&self, delta_time: f32) -> [[f32; 2]; 2] {
        self.propagator_f64(delta_time)
            .map(|row| row.map(|value| value as f32))
    }

    fn propagator_f64(&self, delta_time: f32) -> [[f64; 2]; 2] {
        let delta_time = f64::from(delta_time);
        let (natural_frequency, damping_ratio) = self.canonical_f64();

        if damping_ratio < 1.0 - CRITICAL_DAMPING_TOLERANCE {
            let decay = damping_ratio * natural_frequency;
            let damped_frequency = natural_frequency * (1.0 - damping_ratio * damping_ratio).sqrt();
            let exponential = (-decay * delta_time).exp();
            let (sine, cosine) = (damped_frequency * delta_time).sin_cos();
            let sine_over_frequency = sine / damped_frequency;

            [
                [
                    exponential * (cosine + decay * sine_over_frequency),
                    exponential * sine_over_frequency,
                ],
                [
                    -exponential * natural_frequency * natural_frequency * sine_over_frequency,
                    exponential * (cosine - decay * sine_over_frequency),
                ],
            ]
        } else if damping_ratio > 1.0 + CRITICAL_DAMPING_TOLERANCE {
            let (slow_root, fast_root) = overdamped_roots(natural_frequency, damping_ratio);
            let denominator = slow_root - fast_root;
            let slow_exponential = (slow_root * delta_time).exp();
            let fast_exponential = (fast_root * delta_time).exp();
            let b =
                slow_exponential * -((fast_root - slow_root) * delta_time).exp_m1() / denominator;
            let a = slow_exponential - slow_root * b;
            let c = -(natural_frequency * natural_frequency) * b;
            let d = (slow_root * slow_exponential - fast_root * fast_exponential) / denominator;

            [[a, b], [c, d]]
        } else {
            let exponential = (-natural_frequency * delta_time).exp();

            [
                [
                    exponential * (1.0 + natural_frequency * delta_time),
                    exponential * delta_time,
                ],
                [
                    -exponential * natural_frequency * natural_frequency * delta_time,
                    exponential * (1.0 - natural_frequency * delta_time),
                ],
            ]
        }
    }

    /// Tests both displacement and velocity against a positional tolerance.
    ///
    /// Velocity is compared with `epsilon * natural_frequency`, giving it the
    /// corresponding animated-units-per-second scale.
    pub fn is_settled(&self, state: SpringState, target: f32, epsilon: f32) -> bool {
        let (natural_frequency, _) = self.canonical_f64();
        epsilon.is_finite()
            && epsilon >= 0.0
            && (state.position - target).abs() <= epsilon
            && f64::from(state.velocity.abs()) <= f64::from(epsilon) * natural_frequency
    }

    /// Returns a conservative time after which the spring remains settled.
    ///
    /// An undamped spring has no finite settling time and returns
    /// [`Duration::MAX`].
    pub fn settle_time(&self, state: SpringState, target: f32, epsilon: f32) -> Duration {
        let displacement = f64::from(state.position) - f64::from(target);
        let velocity = f64::from(state.velocity);
        let epsilon = f64::from(epsilon);
        if displacement == 0.0 && velocity == 0.0 {
            return Duration::ZERO;
        }

        let (natural_frequency, damping_ratio) = self.canonical_f64();
        if !natural_frequency.is_finite()
            || natural_frequency <= 0.0
            || !damping_ratio.is_finite()
            || damping_ratio <= 0.0
            || !epsilon.is_finite()
            || epsilon <= 0.0
        {
            return Duration::MAX;
        }

        let velocity_threshold = epsilon * natural_frequency;

        if damping_ratio < 1.0 - CRITICAL_DAMPING_TOLERANCE {
            let decay = damping_ratio * natural_frequency;
            let damped_frequency = natural_frequency * (1.0 - damping_ratio * damping_ratio).sqrt();
            let sine_coefficient = (velocity + decay * displacement) / damped_frequency;
            let position_envelope = displacement.hypot(sine_coefficient);
            let velocity_sine = -damped_frequency * displacement - decay * sine_coefficient;
            let velocity_envelope = velocity.hypot(velocity_sine);

            find_settle_time(
                epsilon,
                velocity_threshold,
                0.0,
                natural_frequency,
                move |time| {
                    let exponential = (-decay * time).exp();
                    (
                        position_envelope * exponential,
                        velocity_envelope * exponential,
                    )
                },
            )
        } else if damping_ratio > 1.0 + CRITICAL_DAMPING_TOLERANCE {
            let (slow_root, fast_root) = overdamped_roots(natural_frequency, damping_ratio);
            let denominator = slow_root - fast_root;
            let slow_coefficient = (velocity - fast_root * displacement) / denominator;
            let fast_coefficient = (slow_root * displacement - velocity) / denominator;

            find_settle_time(
                epsilon,
                velocity_threshold,
                0.0,
                natural_frequency,
                move |time| {
                    let slow_term = slow_coefficient.abs() * (slow_root * time).exp();
                    let fast_term = fast_coefficient.abs() * (fast_root * time).exp();
                    (
                        slow_term + fast_term,
                        slow_root.abs() * slow_term + fast_root.abs() * fast_term,
                    )
                },
            )
        } else {
            let linear_coefficient = velocity + natural_frequency * displacement;
            let position_constant = displacement.abs();
            let position_linear = linear_coefficient.abs();
            let velocity_constant = velocity.abs();
            let velocity_linear = natural_frequency * linear_coefficient.abs();
            let position_peak_time =
                envelope_decay_start(position_constant, position_linear, natural_frequency);
            let velocity_peak_time =
                envelope_decay_start(velocity_constant, velocity_linear, natural_frequency);
            let position_peak = (position_constant + position_linear * position_peak_time)
                * (-natural_frequency * position_peak_time).exp();
            let velocity_peak = (velocity_constant + velocity_linear * velocity_peak_time)
                * (-natural_frequency * velocity_peak_time).exp();
            let decay_start = if position_peak > epsilon {
                position_peak_time
            } else {
                0.0
            }
            .max(if velocity_peak > velocity_threshold {
                velocity_peak_time
            } else {
                0.0
            });

            find_settle_time(
                epsilon,
                velocity_threshold,
                decay_start,
                natural_frequency,
                move |time| {
                    let exponential = (-natural_frequency * time).exp();
                    (
                        (position_constant + position_linear * time) * exponential,
                        (velocity_constant + velocity_linear * time) * exponential,
                    )
                },
            )
        }
    }
}

/// The instantaneous position and velocity of a spring.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpringState {
    /// The current value in the animated unit.
    pub position: f32,
    /// The current value's change per second.
    pub velocity: f32,
}

/// A value that can be targeted by a one-dimensional spring.
///
/// Implementations may project the spring coordinate into a richer output,
/// allowing a discrete state or a path through a multidimensional value to be
/// driven by one spring.
pub trait SpringTarget: 'static {
    /// The value supplied to the spring animator.
    type Output;

    /// Returns the target in the spring's coordinate space.
    fn target(&self) -> f32;

    /// Projects a spring coordinate into the animated output.
    fn resolve(&self, value: f32) -> Self::Output;
}

impl SpringTarget for f32 {
    type Output = f32;

    fn target(&self) -> f32 {
        *self
    }

    fn resolve(&self, value: f32) -> Self::Output {
        value
    }
}

impl SpringTarget for Pixels {
    type Output = Pixels;

    fn target(&self) -> f32 {
        self.as_f32()
    }

    fn resolve(&self, value: f32) -> Self::Output {
        Pixels::from(value)
    }
}

impl SpringTarget for Rems {
    type Output = Rems;

    fn target(&self) -> f32 {
        self.0
    }

    fn resolve(&self, value: f32) -> Self::Output {
        Rems(value)
    }
}

impl SpringTarget for bool {
    type Output = AnimationPhase;

    fn target(&self) -> f32 {
        if *self { 1.0 } else { 0.0 }
    }

    fn resolve(&self, value: f32) -> Self::Output {
        AnimationPhase(value)
    }
}

/// A potentially overshooting coordinate within an animation.
///
/// Phases are not restricted to 0..1. Multi-stage animations can assign each
/// stage its own coordinate and interpolate over ranges such as 1..=2.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct AnimationPhase(
    /// The unbounded phase coordinate.
    pub f32,
);

impl AnimationPhase {
    /// Restricts this phase to the bounds of a range.
    pub fn clamp(self, range: RangeInclusive<f32>) -> Self {
        let (first, second) = range.into_inner();
        Self(self.0.clamp(first.min(second), first.max(second)))
    }

    /// Interpolates between values using 0 and 1 as their phase coordinates.
    pub fn interpolate<T: Interpolate>(self, from: T, to: T) -> T {
        T::interpolate(from, to, self.0)
    }

    /// Interpolates between values without extrapolating beyond 0 and 1.
    pub fn interpolate_clamped<T: Interpolate>(self, from: T, to: T) -> T {
        T::interpolate(from, to, self.0.clamp(0.0, 1.0))
    }

    /// Interpolates between values assigned to arbitrary phase coordinates.
    pub fn interpolate_between<T: Interpolate>(
        self,
        range: RangeInclusive<f32>,
        from: T,
        to: T,
    ) -> T {
        let (start, end) = range.into_inner();
        let phase = if start == end {
            if self.0 < start { 0.0 } else { 1.0 }
        } else {
            (self.0 - start) / (end - start)
        };
        T::interpolate(from, to, phase)
    }

    /// Interpolates over arbitrary phase coordinates without extrapolating.
    pub fn interpolate_between_clamped<T: Interpolate>(
        self,
        range: RangeInclusive<f32>,
        from: T,
        to: T,
    ) -> T {
        let (start, end) = range.into_inner();
        let phase = if start == end {
            if self.0 < start { 0.0 } else { 1.0 }
        } else {
            ((self.0 - start) / (end - start)).clamp(0.0, 1.0)
        };
        T::interpolate(from, to, phase)
    }
}

impl From<f32> for AnimationPhase {
    fn from(value: f32) -> Self {
        Self(value)
    }
}

impl From<bool> for AnimationPhase {
    fn from(value: bool) -> Self {
        Self(if value { 1.0 } else { 0.0 })
    }
}

impl SpringTarget for AnimationPhase {
    type Output = AnimationPhase;

    fn target(&self) -> f32 {
        self.0
    }

    fn resolve(&self, value: f32) -> Self::Output {
        Self(value)
    }
}

/// A value that supports linear interpolation and extrapolation.
pub trait Interpolate: Sized {
    /// Resolves the value at `phase`, where 0 is `from` and 1 is `to`.
    fn interpolate(from: Self, to: Self, phase: f32) -> Self;
}

impl Interpolate for f32 {
    fn interpolate(from: Self, to: Self, phase: f32) -> Self {
        from + (to - from) * phase
    }
}

impl Interpolate for Pixels {
    fn interpolate(from: Self, to: Self, phase: f32) -> Self {
        from + (to - from) * phase
    }
}

impl Interpolate for Rems {
    fn interpolate(from: Self, to: Self, phase: f32) -> Self {
        from + (to - from) * phase
    }
}

impl Interpolate for Rgba {
    fn interpolate(from: Self, to: Self, phase: f32) -> Self {
        Self {
            r: f32::interpolate(from.r, to.r, phase),
            g: f32::interpolate(from.g, to.g, phase),
            b: f32::interpolate(from.b, to.b, phase),
            a: f32::interpolate(from.a, to.a, phase),
        }
    }
}

impl Interpolate for Hsla {
    fn interpolate(from: Self, to: Self, phase: f32) -> Self {
        // The hue of a gray has no meaning, so keep the hue of the other color.
        let from_hue = if from.s == 0.0 { to.h } else { from.h };
        let to_hue = if to.s == 0.0 { from_hue } else { to.h };
        let hue_delta = (to_hue - from_hue + 0.5).rem_euclid(1.0) - 0.5;
        Self {
            h: (from_hue + hue_delta * phase).rem_euclid(1.0),
            s: f32::interpolate(from.s, to.s, phase),
            l: f32::interpolate(from.l, to.l, phase),
            a: f32::interpolate(from.a, to.a, phase),
        }
    }
}

/// Controls how a spring advances and resolves its presentation value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpringPlayback {
    /// Advances toward the latest target, preserving velocity across retargets.
    #[default]
    Running,
    /// Holds the current position and velocity until playback resumes.
    Paused,
    /// Holds the current position and discards velocity.
    Stopped,
    /// Snaps to the latest target and discards velocity.
    Completed,
    /// Returns to the initial value and discards velocity.
    Cancelled,
}

/// A stateful spring animation targeting a value or projected path.
#[derive(Clone, Debug)]
pub struct SpringAnimation<T = ()> {
    pub(crate) config: SpringConfig,
    pub(crate) target: T,
    pub(crate) epsilon: f32,
    pub(crate) initial: Option<f32>,
    pub(crate) playback: SpringPlayback,
}

impl SpringAnimation<()> {
    /// Creates a spring animation builder.
    pub fn new(config: SpringConfig) -> Self {
        Self {
            config,
            target: (),
            epsilon: DEFAULT_SPRING_EPSILON,
            initial: None,
            playback: SpringPlayback::Running,
        }
    }

    /// Sets the value or path targeted by this spring.
    pub fn to<T: SpringTarget>(self, target: T) -> SpringAnimation<T> {
        let SpringAnimation {
            config,
            target: (),
            epsilon,
            initial,
            playback,
        } = self;
        SpringAnimation {
            config,
            target,
            epsilon,
            initial,
            playback,
        }
    }
}

impl<T> SpringAnimation<T> {
    /// Sets the settling tolerance in the target's scalar coordinate space.
    /// Negative and non-finite tolerances are ignored.
    pub fn with_epsilon(mut self, epsilon: f32) -> Self {
        if epsilon.is_finite() && epsilon >= 0.0 {
            self.epsilon = epsilon;
        }
        self
    }

    /// Sets how the spring advances or resolves its current value.
    pub fn playback(mut self, playback: SpringPlayback) -> Self {
        self.playback = playback;
        self
    }
}

impl<T: SpringTarget> SpringAnimation<T> {
    /// Sets the coordinate used when this element has no prior spring state.
    pub fn from(mut self, initial: T) -> Self {
        self.initial = Some(initial.target());
        self
    }
}

/// Adapts a spring starting at zero with no velocity to GPUI's duration-based easing API.
///
/// The returned easing can overshoot the normalized 0..1 output range. Retargeting
/// this duration-based form restarts the spring; use [`SpringConfig::step`] when
/// preserving velocity matters.
pub fn sampled_easing(config: SpringConfig, epsilon: f32) -> (Duration, impl Fn(f32) -> f32) {
    let initial_state = SpringState {
        position: 0.0,
        velocity: 0.0,
    };
    let duration = config.settle_time(initial_state, 1.0, epsilon);
    let duration_seconds = duration.as_secs_f32();

    (duration, move |progress| {
        if progress <= 0.0 {
            0.0
        } else if progress >= 1.0 {
            1.0
        } else {
            config
                .step(initial_state, 1.0, progress * duration_seconds)
                .position
        }
    })
}

fn small_phase_response(time: f64, phase: f64, ratio: f64) -> Option<(f64, f64)> {
    let damping = 2.0 * ratio * phase;
    if phase.abs().max(damping.abs()) >= 1e-3 {
        return None;
    }

    let square = phase * phase;
    let correction = damping * damping - square;
    let speed = square * (0.5 - damping / 6.0 + correction / 24.0);
    let travel = time * square * (1.0 / 6.0 - damping / 24.0 + correction / 120.0);
    Some((travel, speed))
}

fn overdamped_roots(natural_frequency: f64, damping_ratio: f64) -> (f64, f64) {
    let root_sum = damping_ratio + (damping_ratio * damping_ratio - 1.0).sqrt();
    (-natural_frequency / root_sum, -natural_frequency * root_sum)
}

fn envelope_decay_start(constant: f64, linear: f64, decay: f64) -> f64 {
    if linear == 0.0 {
        0.0
    } else {
        (1.0 / decay - constant / linear).max(0.0)
    }
}

fn find_settle_time(
    position_threshold: f64,
    velocity_threshold: f64,
    decay_start: f64,
    natural_frequency: f64,
    envelope: impl Fn(f64) -> (f64, f64),
) -> Duration {
    let decay_start = decay_start as f32;
    let is_below_threshold = |time| {
        let (position, velocity) = envelope(f64::from(time));
        position <= position_threshold && velocity <= velocity_threshold
    };

    if is_below_threshold(decay_start) {
        return duration_from_secs(decay_start);
    }

    let mut lower_bound = decay_start;
    let mut upper_bound =
        decay_start.max(natural_frequency.recip().min(Duration::MAX.as_secs_f64()) as f32);
    while !is_below_threshold(upper_bound) {
        if upper_bound >= Duration::MAX.as_secs_f32() {
            return Duration::MAX;
        }
        lower_bound = upper_bound;
        upper_bound *= 2.0;
    }

    // After doubling, the bracket spans less than 2^24 of its smallest spacing.
    // Rounding can add at most one such spacing per halving, leaving at most
    // two after 24 steps and adjacent floats after one more.
    let iterations = if lower_bound * 2.0 == upper_bound {
        f32::MANTISSA_DIGITS + 1
    } else {
        32
    };
    for _ in 0..iterations {
        let midpoint = (lower_bound + upper_bound) / 2.0;
        if is_below_threshold(midpoint) {
            upper_bound = midpoint;
        } else {
            lower_bound = midpoint;
        }
    }

    duration_from_secs(upper_bound)
}

fn duration_from_secs(seconds: f32) -> Duration {
    if !seconds.is_finite() || seconds >= Duration::MAX.as_secs_f32() {
        Duration::MAX
    } else if seconds <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f32(seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPSILON: f32 = 1e-4;

    #[test]
    fn spring_targets_resolve_typed_outputs() {
        assert_eq!(12.0_f32.target(), 12.0);
        assert_eq!(12.0_f32.resolve(14.0), 14.0);
        assert_eq!(Pixels::from(12.0).target(), 12.0);
        assert_eq!(Pixels::from(12.0).resolve(14.0), Pixels::from(14.0));
        assert_eq!(false.target(), 0.0);
        assert_eq!(true.target(), 1.0);
        assert_eq!(true.resolve(1.25), AnimationPhase(1.25));
    }

    #[test]
    fn animation_phases_interpolate_over_arbitrary_ranges() {
        let phase = AnimationPhase(1.5);
        assert_eq!(phase.interpolate_between(1.0..=2.0, 10.0, 20.0), 15.0);
        assert_eq!(
            phase.interpolate_between_clamped(2.0..=3.0, 10.0, 20.0),
            10.0
        );
        assert_eq!(
            AnimationPhase(3.5).interpolate_between(2.0..=3.0, 10.0, 20.0),
            25.0
        );
    }

    #[test]
    fn hsla_interpolation_takes_the_shortest_hue_path() {
        let from = Hsla {
            h: 0.9,
            s: 0.5,
            l: 0.5,
            a: 1.0,
        };
        let to = Hsla {
            h: 0.1,
            s: 1.0,
            l: 0.75,
            a: 0.5,
        };
        let result = AnimationPhase(0.5).interpolate(from, to);

        assert!(result.h < EPSILON || (1.0 - result.h) < EPSILON);
        assert!((result.s - 0.75).abs() < EPSILON);
        assert!((result.l - 0.625).abs() < EPSILON);
        assert!((result.a - 0.75).abs() < EPSILON);
    }

    #[test]
    fn hsla_interpolation_ignores_the_hue_of_grays() {
        let blue = crate::blue();
        for gray in [crate::white(), crate::transparent_black()] {
            for color in [
                AnimationPhase(0.5).interpolate(gray, blue),
                AnimationPhase(0.5).interpolate(blue, gray),
            ] {
                assert!((color.h - blue.h).abs() < EPSILON, "{color:?}");
                assert!((color.s - blue.s / 2.0).abs() < EPSILON, "{color:?}");
            }
        }
    }

    #[test]
    fn propagators_compose_and_have_expected_determinant() {
        for damping_ratio in [0.4, 1.0, 1.5] {
            let natural_frequency = 12.0;
            let config = SpringConfig::new(
                natural_frequency * natural_frequency,
                2.0 * damping_ratio * natural_frequency,
                1.0,
            );
            let first = config.propagator(0.013);
            let second = config.propagator(0.021);
            let combined = multiply(second, first);
            let direct = config.propagator(0.034);

            for row in 0..2 {
                for column in 0..2 {
                    assert!(
                        (combined[row][column] - direct[row][column]).abs() < 2e-4,
                        "{damping_ratio}: {combined:?} != {direct:?}"
                    );
                }
            }

            let determinant = direct[0][0] * direct[1][1] - direct[0][1] * direct[1][0];
            let expected = (-2.0 * damping_ratio * natural_frequency * 0.034).exp();
            assert!((determinant - expected).abs() < 2e-4);
        }
    }

    #[test]
    fn large_spring_parameters_preserve_critical_damping() {
        let config = SpringConfig::new(1e20, 2e20, 1e20);
        let unit = SpringConfig::new(1.0, 2.0, 1.0);
        let state = SpringState {
            position: 1.0,
            velocity: 0.0,
        };

        assert_eq!(config.canonical(), (1.0, 1.0));
        assert_eq!(config.step(state, 0.0, 1.0), unit.step(state, 0.0, 1.0));
        let duration = config.settle_time(state, 0.0, 0.001);
        assert_ne!(duration, Duration::MAX);
        assert_eq!(duration, unit.settle_time(state, 0.0, 0.001));
    }

    #[test]
    fn large_spring_damping_preserves_slow_decay() {
        let config = SpringConfig::new(1.0, 2e20, 1.0);
        let state = SpringState {
            position: 1.0,
            velocity: 0.0,
        };

        let first = config.step(state, 0.0, 2e20);
        let second = config.step(first, 0.0, 2e20);
        assert!((first.position - (-1.0_f32).exp()).abs() < EPSILON);
        assert!((second.position - (-2.0_f32).exp()).abs() < EPSILON);
        assert!(second.velocity.is_finite() && second.velocity < 0.0);

        let duration = config.settle_time(state, 0.0, 0.95);
        assert!((1e19..1.1e19).contains(&duration.as_secs_f32()));
    }

    #[test]
    fn large_spring_damping_preserves_ramp_translation() {
        let config = SpringConfig::new(1.0, 2e20, 1.0);
        for dt in [1.0 / 60.0, 1.0] {
            let advance = |x| {
                let state = SpringState {
                    position: x,
                    velocity: 0.0,
                };
                config.step_ramp(state, x, 1.0, dt)
            };
            let origin = advance(0.0);
            let velocity = dt / config.damping;
            assert!((origin.velocity / velocity - 1.0).abs() < EPSILON);
            assert!((origin.position / (0.5 * dt * velocity) - 1.0).abs() < EPSILON);

            for x in [1.0, 10.0] {
                let shifted = advance(x);
                assert_eq!(shifted.position, x + origin.position);
                assert_eq!(shifted.velocity, origin.velocity);
            }
        }
    }

    #[test]
    fn large_spring_damping_preserves_multistep_ramp_translation() {
        let config = SpringConfig::new(1.0, 2e20, 1.0);
        for &(velocity, expected_position, expected_velocity) in
            &[(2e20_f32, 0.5_f32, 1.0_f32), (1.0, 2.5e-21, 5e-21)]
        {
            for steps in [1, 2, 60] {
                let delta_time = 1.0 / steps as f32;
                let mut state = SpringState::default();
                for index in 0..steps {
                    state = config.step_ramp(
                        state,
                        index as f32 * delta_time * velocity,
                        velocity,
                        delta_time,
                    );
                }
                assert!((state.position - expected_position).abs() <= expected_position * 1e-5);
                assert!((state.velocity - expected_velocity).abs() <= expected_velocity * 1e-5);
            }
        }

        for steps in [1, 2, 60] {
            let delta_time = 1.0 / steps as f32;
            let mut state = SpringState::default();
            for _ in 0..steps {
                state = config.step(state, 2e20, delta_time);
            }
            assert!((state.position - 1.0).abs() <= 1e-5);
            assert!(state.position.is_finite() && state.velocity.is_finite());
        }
    }

    #[test]
    fn small_transition_coefficient_preserves_large_position() {
        let config = SpringConfig::new(1.0, 2e20, 1.0);
        let state = config.step(
            SpringState {
                position: 1e6,
                velocity: 0.0,
            },
            0.0,
            1e25,
        );
        assert!(state.position.is_finite() && state.velocity.is_finite());
        assert_eq!(state.position, 0.0);
    }

    #[test]
    fn spring_step_zero_delta_preserves_state() {
        let state = SpringState {
            position: 0.1,
            velocity: 0.3,
        };
        for damping in [4.0, 20.0, 40.0] {
            let config = SpringConfig::new(100.0, damping, 1.0);
            for delta in [0.0, -0.0] {
                assert_eq!(config.step(state, 1000.0, delta), state);
            }
        }
    }

    #[test]
    fn spring_ramp_zero_delta_preserves_state() {
        let state = SpringState {
            position: 0.1,
            velocity: 0.3,
        };
        for damping in [4.0, 20.0, 40.0] {
            let config = SpringConfig::new(100.0, damping, 1.0);
            for delta in [0.0, -0.0] {
                assert_eq!(config.step_ramp(state, 1000.0, 800.0, delta), state);
            }
        }
    }

    #[test]
    fn step_preserves_semigroup_for_every_damping_regime() {
        let state = SpringState {
            position: -3.0,
            velocity: 5.0,
        };
        for damping in [4.0, 20.0, 40.0] {
            let config = SpringConfig::new(100.0, damping, 1.0);
            let stepped = config.step(config.step(state, 7.0, 0.013), 7.0, 0.021);
            let direct = config.step(state, 7.0, 0.034);

            assert!((stepped.position - direct.position).abs() < 2e-4);
            assert!((stepped.velocity - direct.velocity).abs() < 2e-4);
        }
    }

    #[test]
    fn ramp_tracks_steady_state_lag() {
        let natural_frequency = 10.0;
        let damping_ratio = 0.8;
        let target_velocity = 3.0;
        let config = SpringConfig::new(
            natural_frequency * natural_frequency,
            2.0 * damping_ratio * natural_frequency,
            1.0,
        );
        let lag = -2.0 * damping_ratio * target_velocity / natural_frequency;
        let state = SpringState {
            position: lag,
            velocity: target_velocity,
        };
        let next = config.step_ramp(state, 0.0, target_velocity, 0.25);

        assert!((next.position - (target_velocity * 0.25 + lag)).abs() < EPSILON);
        assert!((next.velocity - target_velocity).abs() < EPSILON);
    }

    #[test]
    fn settling_requires_low_velocity() {
        let config = SpringConfig::new(100.0, 10.0, 1.0);
        assert!(!config.is_settled(
            SpringState {
                position: 1.0,
                velocity: 1.0,
            },
            1.0,
            0.01,
        ));
        assert!(config.is_settled(
            SpringState {
                position: 1.005,
                velocity: 0.05,
            },
            1.0,
            0.01,
        ));
    }

    #[test]
    fn settle_time_is_conservative_for_every_damping_regime() {
        let initial_state = SpringState {
            position: -2.0,
            velocity: 4.0,
        };
        for damping in [4.0, 20.0, 40.0] {
            let config = SpringConfig::new(100.0, damping, 1.0);
            let duration = config.settle_time(initial_state, 3.0, 0.001);
            assert_ne!(duration, Duration::MAX);

            for additional_time in [0.0, 0.1, 1.0] {
                let state =
                    config.step(initial_state, 3.0, duration.as_secs_f32() + additional_time);
                assert!(
                    config.is_settled(state, 3.0, 0.001),
                    "{damping}: {duration:?} produced {state:?}"
                );
            }
        }
    }

    #[test]
    fn settle_time_accounts_for_motion_outside_an_instantaneous_tolerance() {
        let config = SpringConfig::new(100.0, 2.0, 1.0);
        let state = SpringState {
            position: 1.125,
            velocity: 1.25,
        };
        assert!(config.is_settled(state, 1.0, 0.125));

        let duration = config.settle_time(state, 1.0, 0.125);
        assert!(duration > Duration::ZERO);
        assert!(config.is_settled(config.step(state, 1.0, duration.as_secs_f32()), 1.0, 0.125,));
    }

    #[test]
    fn critically_damped_subthreshold_motion_is_already_settled() {
        let config = SpringConfig::new(100.0, 20.0, 1.0);
        assert_eq!(
            config.settle_time(
                SpringState {
                    position: 0.0,
                    velocity: 0.001,
                },
                0.0,
                0.001,
            ),
            Duration::ZERO
        );

        let slow_config = SpringConfig::new(0.01, 0.2, 1.0);
        assert_eq!(
            slow_config.settle_time(
                SpringState {
                    position: 0.0,
                    velocity: 1e-5,
                },
                0.0,
                0.001,
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn critically_damped_settle_time_ignores_a_subthreshold_position_peak() {
        let config = SpringConfig::new(100.0, 20.0, 1.0);
        let state = SpringState {
            position: 0.0,
            velocity: 0.11,
        };
        let epsilon = 0.01;
        let duration = config.settle_time(state, 0.0, epsilon);

        assert!(duration > Duration::ZERO);
        assert!(duration < Duration::from_millis(100));
        assert!(config.is_settled(
            config.step(state, 0.0, duration.as_secs_f32()),
            0.0,
            epsilon
        ));
    }

    #[test]
    fn undamped_spring_never_settles() {
        let config = SpringConfig::new(100.0, 0.0, 1.0);
        assert_eq!(
            config.settle_time(
                SpringState {
                    position: 0.0,
                    velocity: 0.0,
                },
                1.0,
                0.001,
            ),
            Duration::MAX
        );
    }

    #[test]
    fn sampled_easing_has_exact_endpoints_and_can_overshoot() {
        let config = SpringConfig::new(100.0, 6.0, 1.0);
        let (duration, easing) = sampled_easing(config, 0.001);

        assert_ne!(duration, Duration::MAX);
        assert_eq!(easing(0.0), 0.0);
        assert_eq!(easing(1.0), 1.0);
        assert!((1..100).any(|step| easing(step as f32 / 100.0) > 1.0));
    }

    fn multiply(left: [[f32; 2]; 2], right: [[f32; 2]; 2]) -> [[f32; 2]; 2] {
        [
            [
                left[0][0] * right[0][0] + left[0][1] * right[1][0],
                left[0][0] * right[0][1] + left[0][1] * right[1][1],
            ],
            [
                left[1][0] * right[0][0] + left[1][1] * right[1][0],
                left[1][0] * right[0][1] + left[1][1] * right[1][1],
            ],
        ]
    }
}
