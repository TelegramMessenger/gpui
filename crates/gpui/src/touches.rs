//! The fingers on a touchscreen, followed from where each lands to where it lifts.

use crate::{GestureTuning, Pixels, Point, TouchEvent, TouchId, TouchPhase};
use gpui_util::collections::FxHashMap;
use std::time::{Duration, Instant};

struct Finger<T> {
    id: TouchId,
    /// What the finger landed on. A display server names it only when the finger lands.
    target: T,
    position: Point<Pixels>,
    landed_at: Point<Pixels>,
    /// Whether it has gone farther from where it landed than a tap does.
    strayed: bool,
    /// The server's time of the first sample, in milliseconds that wrap around, and the moment
    /// that the first sample was handled.
    started: (u32, Instant),
    /// The server's time of the last sample.
    latest: u32,
}

/// The fingers that are down. The system numbers them, and gives a number out again once
/// its finger has lifted, so each one gets an identifier of its own here.
pub struct Touches<T> {
    next_id: u64,
    fingers: FxHashMap<u64, Finger<T>>,
}

impl<T> Default for Touches<T> {
    fn default() -> Self {
        Self {
            next_id: 0,
            fingers: FxHashMap::default(),
        }
    }
}

impl<T: Clone> Touches<T> {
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
        let finger = Finger {
            id: TouchId(self.next_id),
            target,
            position,
            landed_at: position,
            strayed: false,
            started: (time, now),
            latest: time,
        };
        let event = finger.event(TouchPhase::Started);
        // A finger whose lifting was never reported is gone.
        self.fingers.insert(key, finger);
        event
    }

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

    /// Whether a finger that lifts now has tapped: it stayed within the slop of a tap all along.
    pub fn tapped(&self, key: u64, position: Option<Point<Pixels>>) -> bool {
        self.fingers.get(&key).is_some_and(|finger| {
            !finger.strayed && !finger.strays_to(position.unwrap_or(finger.position))
        })
    }

    /// A finger lifts where it was last seen, unless the server says where.
    pub fn up(
        &mut self,
        key: u64,
        position: Option<Point<Pixels>>,
        time: u32,
    ) -> Option<(T, TouchEvent)> {
        let mut finger = self.fingers.remove(&key)?;
        finger.position = position.unwrap_or(finger.position);
        finger.latest = time;
        Some((finger.target.clone(), finger.event(TouchPhase::Ended)))
    }

    /// The server takes one finger away without lifting it.
    pub fn cancel(&mut self, key: u64) -> Option<(T, TouchEvent)> {
        let finger = self.fingers.remove(&key)?;
        Some((finger.target.clone(), finger.event(TouchPhase::Cancelled)))
    }

    /// The server takes every finger away without lifting them.
    pub fn cancel_all(&mut self) -> Vec<(T, TouchEvent)> {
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
        assert_eq!(moved.timestamp, Some(now + Duration::from_millis(10)));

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
}
