//! The momentum of a scroll with the fingers on a trackpad.
//!
//! A Wayland compositor reports when the fingers lift. Letting the scroll run out is up to the
//! application.

use std::{mem, time::Instant};

use gpui::{Modifiers, Pixels, Point, px};

/// The speed of the fingers is that of their moves in this time before the last one. In
/// milliseconds.
const RECENT: u32 = 50;

/// Fingers that lift later than this after their last move were at rest. libinput holds the moves
/// back for as long when only some of the fingers have lifted yet. In milliseconds.
const REST: u32 = 100;

/// The time in which the speed falls to 1/e, as in GTK. In seconds.
const SLOWDOWN: f32 = 0.25;

/// The limit that touch flings have as well. In pixels per second.
const MAX_SPEED: f32 = 8000.;

/// A scroll below this speed is over. In pixels per second.
const MIN_SPEED: f32 = 10.;

#[derive(Default)]
pub(super) struct TrackpadScroll {
    /// The time of the last axis event by the compositor's clock, in milliseconds.
    pub(super) time: u32,
    moves: Vec<(u32, Point<Pixels>)>,
    /// The keys held during the last move, which the momentum keeps. Ctrl pressed later must not
    /// turn the scroll into a zoom.
    modifiers: Modifiers,
    /// Whether one of the moves was a command like zooming, which ends with the fingers.
    is_command: bool,
    momentum: Option<Momentum>,
}

struct Momentum {
    /// The velocity of the fingers when they lifted, in pixels per second.
    velocity: Point<f32>,
    lifted_at: Instant,
    scrolled: Point<Pixels>,
}

impl TrackpadScroll {
    pub(super) fn move_by(&mut self, delta: Point<Pixels>, modifiers: Modifiers) {
        self.momentum = None;
        self.modifiers = modifiers;
        self.is_command |= modifiers.control || modifiers.alt || modifiers.platform;
        let time = self.time;
        // The compositor's clock overflows.
        self.moves
            .retain(|(earlier, _)| time.wrapping_sub(*earlier) <= RECENT);
        self.moves.push((time, delta));
    }

    /// Ends the scroll of the fingers. Returns whether it goes on without them.
    pub(super) fn lift(&mut self, now: Instant) -> bool {
        let is_command = mem::take(&mut self.is_command);
        // KWin 5 ends each axis on its own, so a second lift without moves can follow.
        let moves = mem::take(&mut self.moves);
        let (Some((first, _)), Some((last, _))) = (moves.first(), moves.last()) else {
            return self.momentum.is_some();
        };
        let duration = last.wrapping_sub(*first);
        let rested = self.time.wrapping_sub(*last) > REST;
        if duration == 0 || rested || is_command {
            return false;
        }
        // It is unknown when the first move began.
        let distance = moves
            .iter()
            .filter(|(time, _)| time != first)
            .fold(Point::default(), |sum, (_, delta)| sum + *delta);
        let velocity = distance.map(|distance| f32::from(distance) * 1000. / duration as f32);
        let excess = (speed(velocity) / MAX_SPEED).max(1.);
        self.momentum = Some(Momentum {
            velocity: velocity.map(|velocity| velocity / excess),
            lifted_at: now,
            scrolled: Point::default(),
        });
        true
    }

    /// Fingers that are still down get no momentum either, unless they move again.
    pub(super) fn stop(&mut self) {
        self.moves.clear();
        self.is_command = false;
        self.momentum = None;
    }

    /// Returns how far the scroll went on since the last call, with the keys that apply to it, or
    /// `None` when it is over.
    pub(super) fn coast(&mut self, now: Instant) -> Option<(Point<Pixels>, Modifiers)> {
        let momentum = self.momentum.as_mut()?;
        let elapsed = now.duration_since(momentum.lifted_at).as_secs_f32();
        let remaining = (-elapsed / SLOWDOWN).exp();
        if speed(momentum.velocity) * remaining < MIN_SPEED {
            self.stop();
            return None;
        }
        let scrolled = momentum
            .velocity
            .map(|velocity| px(velocity * SLOWDOWN * (1. - remaining)));
        let delta = scrolled - mem::replace(&mut momentum.scrolled, scrolled);
        Some((delta, self.modifiers))
    }
}

fn speed(velocity: Point<f32>) -> f32 {
    velocity.x.hypot(velocity.y)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::point;

    use super::*;

    #[test]
    fn a_scroll_goes_on_at_the_speed_of_the_last_moves() {
        let mut scroll = TrackpadScroll::default();
        // A slow start, then 12 pixels every 8 ms.
        for (step, distance) in (0..20).zip([1.; 10].into_iter().chain([12.; 10])) {
            scroll.time = 8 * step;
            scroll.move_by(point(px(0.), px(distance)), Modifiers::default());
        }
        // The fingers lift one after the other.
        scroll.time += 80;
        let lifted_at = Instant::now();
        assert!(scroll.lift(lifted_at));

        let mut steps = Vec::new();
        for step in 1.. {
            let Some((delta, _)) = scroll.coast(lifted_at + Duration::from_millis(8 * step)) else {
                break;
            };
            assert_eq!(delta.x, px(0.));
            steps.push(f32::from(delta.y));
        }
        assert!((steps[0] - 11.8).abs() < 0.1, "{}", steps[0]);
        assert!(steps.is_sorted_by(|a, b| a > b));
        // 1500 pixels per second for 250 ms, without the last 10 pixels per second.
        let distance = steps.iter().sum::<f32>();
        assert!((distance - 372.5).abs() < 0.1, "{distance}");
        assert!(scroll.coast(lifted_at).is_none());
    }

    #[test]
    fn moves_at_nearly_the_same_time_make_no_leap() {
        let lifted_at = Instant::now();
        let mut scroll = TrackpadScroll::default();
        let moved = point(px(30.), px(40.));
        scroll.move_by(moved, Modifiers::default());
        scroll.move_by(moved, Modifiers::default());
        assert!(!scroll.lift(lifted_at));

        scroll.move_by(moved, Modifiers::default());
        scroll.time += 1;
        scroll.move_by(moved, Modifiers::default());
        assert!(scroll.lift(lifted_at));
        let (delta, _) = scroll
            .coast(lifted_at + Duration::from_secs(1))
            .expect("momentum");
        assert!(delta.x < px(1200.) && delta.y < px(1600.), "{delta:?}");
    }
}
