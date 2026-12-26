//! The fingers on a touchscreen, followed from where each lands to where it lifts.

use crate::{GestureTuning, Pixels, Point, TouchEvent, TouchId, TouchPhase};
use gpui_scheduler::Instant;
use gpui_util::collections::FxHashMap;
use std::hash::Hash;
use std::time::Duration;

struct Finger<T> {
    id: TouchId,
    /// What the finger landed on. A display server names it only when the finger lands.
    target: T,
    position: Point<Pixels>,
    landed_at: Point<Pixels>,
    /// Whether it has gone farther from where it landed than a tap does.
    strayed: bool,
    /// The server's time of the first sample, in milliseconds that wrap around, and the same
    /// moment on the clock of the samples.
    started: (u32, Instant),
    /// The server's time of the last sample.
    latest: u32,
}

struct TargetTouches {
    count: usize,
    tap_candidate: Option<TouchId>,
}

/// How far the clock of the samples runs behind, so that a sample that is handled late doesn't
/// land ahead of the moment it is handled. More than any stall, and less than the time since start
/// that `Instant` needs on Windows and the web to go back that far.
const CLOCK_HEADROOM: Duration = Duration::from_secs(60);

/// The fingers that are down. The system numbers them, and gives a number out again once
/// its finger has lifted, so each one gets an identifier of its own here.
pub struct Touches<T> {
    next_id: u64,
    fingers: FxHashMap<u64, Finger<T>>,
    targets: FxHashMap<T, TargetTouches>,
    /// A server time and the moment that stands for it, from which every finger is timed.
    clock: Option<(u32, Instant)>,
}

impl<T> Default for Touches<T> {
    fn default() -> Self {
        Self {
            next_id: 0,
            fingers: FxHashMap::default(),
            targets: FxHashMap::default(),
            clock: None,
        }
    }
}

impl<T: Clone + Eq + Hash> Touches<T> {
    /// A finger lands. `time` is the server's, and `now` the moment the event is handled.
    pub fn down(
        &mut self,
        key: u64,
        target: T,
        position: Point<Pixels>,
        time: u32,
        now: Instant,
    ) -> TouchEvent {
        self.next_id += 1;
        // A finger whose lifting was never reported is gone.
        self.remove(key);
        let id = TouchId(self.next_id);
        self.targets
            .entry(target.clone())
            .and_modify(|touches| {
                touches.count += 1;
                touches.tap_candidate = None;
            })
            .or_insert(TargetTouches {
                count: 1,
                tap_candidate: Some(id),
            });
        let finger = Finger {
            id,
            target,
            position,
            landed_at: position,
            strayed: false,
            started: (time, self.landed_on_clock(time, now)),
            latest: time,
        };
        let event = finger.event(TouchPhase::Started);
        self.fingers.insert(key, finger);
        event
    }

    /// Times a landing by the server's clock. The moment it is handled would put two taps that
    /// waited behind a slow frame close together, and a slow frame between two taps would pull
    /// them apart.
    fn landed_on_clock(&mut self, time: u32, now: Instant) -> Instant {
        let on_clock = self.clock.and_then(|(anchor_time, anchor)| {
            let elapsed = time.wrapping_sub(anchor_time) as i32;
            let length = Duration::from_millis(elapsed.unsigned_abs().into());
            let moment = if elapsed < 0 {
                anchor.checked_sub(length)
            } else {
                anchor.checked_add(length)
            }?;
            // A server whose clock jumped starts a new one.
            (moment <= now && now.duration_since(moment) <= 2 * CLOCK_HEADROOM).then_some(moment)
        });
        on_clock.unwrap_or_else(|| {
            let moment = now.checked_sub(CLOCK_HEADROOM).unwrap_or(now);
            self.clock = Some((time, moment));
            moment
        })
    }

    /// Whether a finger that lifts now has tapped: it stayed within the slop of a tap all along,
    /// with no other finger on its target.
    pub fn tapped(&self, key: u64, position: Option<Point<Pixels>>) -> bool {
        self.fingers.get(&key).is_some_and(|finger| {
            self.targets[&finger.target].tap_candidate == Some(finger.id)
                && !finger.strayed
                && !finger.strays_to(position.unwrap_or(finger.position))
        })
    }

    /// A finger lifts where it was last seen, unless the server says where.
    pub fn up(
        &mut self,
        key: u64,
        position: Option<Point<Pixels>>,
        time: u32,
    ) -> Option<(T, TouchEvent)> {
        let mut finger = self.remove(key)?;
        finger.position = position.unwrap_or(finger.position);
        finger.latest = time;
        Some((finger.target.clone(), finger.event(TouchPhase::Ended)))
    }

    /// The server takes one finger away without lifting it.
    pub fn cancel(&mut self, key: u64) -> Option<(T, TouchEvent)> {
        let finger = self.remove(key)?;
        Some((finger.target.clone(), finger.event(TouchPhase::Cancelled)))
    }

    fn remove(&mut self, key: u64) -> Option<Finger<T>> {
        let finger = self.fingers.remove(&key)?;
        if let Some(touches) = self.targets.get_mut(&finger.target) {
            touches.count -= 1;
            if touches.count == 0 {
                self.targets.remove(&finger.target);
            }
        }
        Some(finger)
    }
}

impl<T: Clone> Touches<T> {
    /// A finger moves, or stays where it is.
    pub fn moved(
        &mut self,
        key: u64,
        position: Point<Pixels>,
        time: u32,
    ) -> Option<(T, TouchEvent)> {
        let finger = self.fingers.get_mut(&key)?;
        finger.strayed |= finger.strays_to(position);
        finger.position = position;
        finger.latest = time;
        Some((finger.target.clone(), finger.event(TouchPhase::Moved)))
    }

    /// The server takes every finger away without lifting them.
    pub fn cancel_all(&mut self) -> Vec<(T, TouchEvent)> {
        self.targets.clear();
        let fingers = std::mem::take(&mut self.fingers);
        let mut fingers: Vec<_> = fingers.into_values().collect();
        fingers.sort_by_key(|finger| finger.id);
        fingers
            .into_iter()
            .map(|finger| (finger.target.clone(), finger.event(TouchPhase::Cancelled)))
            .collect()
    }
}

impl<T> Finger<T> {
    fn strays_to(&self, position: Point<Pixels>) -> bool {
        (position - self.landed_at).magnitude() > f64::from(GestureTuning::default().touch_slop)
    }

    /// The sample keeps the distance in time that the server saw, however late it is handled.
    fn event(&self, phase: TouchPhase) -> TouchEvent {
        let age = Duration::from_millis(self.latest.wrapping_sub(self.started.0).into());
        TouchEvent {
            id: self.id,
            phase,
            position: self.position,
            timestamp: Some(self.started.1 + age),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::px;

    #[test]
    fn a_number_that_is_given_out_again_is_another_touch() {
        let mut touches = Touches::default();
        let now = Instant::now();
        let at = |x: f32| Point::new(px(x), px(5.));
        let down = touches.down(3, "list", at(1.), u32::MAX - 4, now);
        let other = touches.down(4, "menu", at(2.), 0, now);
        assert_ne!(other.id, down.id);

        let (target, moved) = touches.moved(3, at(9.), 5).unwrap();
        assert_eq!((target, moved.phase), ("list", TouchPhase::Moved));
        assert_eq!((moved.id, moved.position), (down.id, at(9.)));
        let since_landed = moved
            .timestamp
            .zip(down.timestamp)
            .map(|(to, from)| to - from);
        assert_eq!(since_landed, Some(Duration::from_millis(10)));

        let (target, cancelled) = touches.cancel(3).unwrap();
        assert_eq!((target, cancelled.phase), ("list", TouchPhase::Cancelled));
        assert_eq!((cancelled.id, cancelled.position), (down.id, at(9.)));
        assert!(touches.cancel(3).is_none());
        assert!(touches.moved(3, at(1.), 6).is_none());
        assert!(touches.up(3, None, 6).is_none());

        let again = touches.down(3, "list", at(1.), 7, now);
        assert!(again.id != down.id && again.id != other.id);
        assert_eq!(touches.up(4, None, 8).unwrap().1.id, other.id);
    }

    #[test]
    fn fingers_that_pinch_do_not_tap() {
        let mut touches = Touches::default();
        let now = Instant::now();
        let at = Point::new(px(1.), px(5.));
        for (key, target) in [(1, "photo"), (2, "photo"), (3, "menu")] {
            touches.down(key, target, at, 0, now);
        }
        for (key, taps) in [(1, false), (2, false), (3, true)] {
            assert_eq!(touches.tapped(key, Some(at)), taps, "finger {key}");
            touches.up(key, None, 1);
        }

        touches.down(1, "photo", at, 2, now);
        touches.down(2, "photo", at, 2, now);
        touches.cancel(1);
        touches.down(3, "photo", at, 2, now);
        assert!(!touches.tapped(3, None));
        touches.cancel(2);
        touches.cancel(3);
        touches.down(4, "photo", at, 2, now);
        assert!(touches.tapped(4, None));
        touches.cancel_all();

        for _ in 0..2 {
            touches.down(1, "photo", at, 2, now);
            assert!(touches.tapped(1, Some(at)));
        }
    }
}
