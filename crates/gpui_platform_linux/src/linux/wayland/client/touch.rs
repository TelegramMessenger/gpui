//! Touchscreens. Each finger is followed from `wl_touch.down` until it is lifted or cancelled and
//! goes to its window as raw touches, which GPUI turns into taps, pans and long presses.

use std::{
    mem,
    time::{Duration, Instant},
};

use gpui::{
    GestureTuning, Pixels, PlatformInput, Point, TouchEvent, TouchId, TouchPhase, point, px,
};
use smallvec::SmallVec;
use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle, protocol::wl_touch};

use super::{SerialKind, WaylandClientStatePtr, WaylandWindowStatePtr, get_window};

/// The fingers on the touchscreens of the seat.
#[derive(Default)]
pub(super) struct Touches {
    down: SmallVec<[Touch; 2]>,
    /// Compositors give the number of a lifted finger to the next one. A `TouchId` is never reused.
    last_id: u64,
    clock: TouchClock,
}

struct Touch {
    /// The compositor's number of the finger.
    finger: i32,
    id: TouchId,
    window: WaylandWindowStatePtr,
    start: Point<Pixels>,
    position: Point<Pixels>,
    /// Whether lifting the finger now would be a tap.
    is_tap: bool,
}

impl Touch {
    fn move_to(&mut self, position: Point<Pixels>) {
        self.position = position;
        let slop = f64::from(GestureTuning::default().touch_slop);
        self.is_tap &= (position - self.start).magnitude() <= slop;
    }

    fn event(&self, phase: TouchPhase, sampled_at: Instant) -> TouchEvent {
        TouchEvent {
            id: self.id,
            phase,
            position: self.position,
            predicted_position: None,
            force: None,
            timestamp: Some(sampled_at),
        }
    }

    fn cancel(self) {
        let event = self.event(TouchPhase::Cancelled, Instant::now());
        self.window.handle_input(PlatformInput::Touch(event));
    }
}

impl Touches {
    fn start(
        &mut self,
        finger: i32,
        window: WaylandWindowStatePtr,
        position: Point<Pixels>,
    ) -> &Touch {
        self.last_id += 1;
        // GPUI recognizes the gestures of one finger at a time.
        let is_tap = !self.down.iter().any(|touch| touch.window.ptr_eq(&window));
        self.down.push(Touch {
            finger,
            id: TouchId(self.last_id),
            window,
            start: position,
            position,
            is_tap,
        });
        &self.down[self.down.len() - 1]
    }

    fn get_mut(&mut self, finger: i32) -> Option<&mut Touch> {
        self.down.iter_mut().find(|touch| touch.finger == finger)
    }

    fn end(&mut self, finger: i32) -> Option<Touch> {
        let index = self.down.iter().position(|touch| touch.finger == finger)?;
        Some(self.down.remove(index))
    }

    pub(super) fn forget_window(&mut self, window: &WaylandWindowStatePtr) {
        self.down.retain(|touch| !touch.window.ptr_eq(window));
    }
}

/// How long a touch can wait for a slow frame. The compositor's clock was set if one seems to have
/// waited longer.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// Converts the times of touches, which count milliseconds from an unknown start.
#[derive(Default)]
struct TouchClock {
    /// The time of the touch that arrived the fastest, and when it arrived. It tells the
    /// difference of the clocks.
    fastest: Option<(u32, Instant)>,
    /// The time of the first touch while fingers are down, and when it was sampled. The others
    /// keep their distance to it.
    first: Option<(u32, Instant)>,
}

impl TouchClock {
    /// When a touch was sampled that arrived `now`.
    fn sampled_at(&mut self, time: u32, now: Instant, is_first: bool) -> Instant {
        let convert = |(start_time, start): (u32, Instant)| {
            start + Duration::from_millis(time.wrapping_sub(start_time).into())
        };
        let sampled_at = self
            .fastest
            .map(convert)
            .filter(|sampled_at| *sampled_at <= now && now - *sampled_at <= MAX_WAIT);
        if sampled_at.is_none() {
            self.fastest = Some((time, now));
        }
        if is_first {
            // If this touch is the fastest so far, nothing tells how long it waited. Those behind
            // it can have waited with it, and arrive too early for their distance.
            self.first = Some((time, sampled_at.unwrap_or(now - MAX_WAIT)));
        }
        self.first.map_or(now, convert).min(now)
    }
}

impl WaylandClientStatePtr {
    /// Ends the touches whose end the compositor won't report.
    pub(super) fn cancel_touches(&self) {
        let touches = mem::take(&mut self.get_client().borrow_mut().touches.down);
        for touch in touches {
            touch.cancel();
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        wl_touch: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        let mut state = client.borrow_mut();
        // Events of a touchscreen that was released can still be in the queue.
        if state.wl_touch.as_ref() != Some(wl_touch) {
            return;
        }
        let now = Instant::now();

        match event {
            wl_touch::Event::Down {
                serial,
                time,
                surface,
                id: finger,
                x,
                y,
            } => {
                let is_first = state.touches.down.is_empty();
                let sampled_at = state.touches.clock.sampled_at(time, now, is_first);
                // Moving a window and opening a popup refer to the last press.
                state.serial_tracker.update_with_focused_surface(
                    SerialKind::MousePress,
                    serial,
                    Some(surface.clone()),
                );
                let lost = state.touches.end(finger);
                let window = get_window(&mut state, &surface.id());
                let started = window.filter(|window| !window.is_blocked()).map(|window| {
                    let position = point(px(x as f32), px(y as f32));
                    let touch = state.touches.start(finger, window.clone(), position);
                    (window, touch.event(TouchPhase::Started, sampled_at))
                });
                drop(state);
                if let Some(lost) = lost {
                    lost.cancel();
                }
                if let Some((window, event)) = started {
                    window.handle_input(PlatformInput::Touch(event));
                }
            }
            wl_touch::Event::Motion {
                time,
                id: finger,
                x,
                y,
            } => {
                let sampled_at = state.touches.clock.sampled_at(time, now, false);
                let Some(touch) = state.touches.get_mut(finger) else {
                    return;
                };
                touch.move_to(point(px(x as f32), px(y as f32)));
                let window = touch.window.clone();
                let event = touch.event(TouchPhase::Moved, sampled_at);
                // A dialog can open under a finger. GPUI must not wait for the finger after that.
                let blocked = window
                    .is_blocked()
                    .then(|| state.touches.end(finger))
                    .flatten();
                drop(state);
                match blocked {
                    Some(touch) => touch.cancel(),
                    None => window.handle_input(PlatformInput::Touch(event)),
                }
            }
            wl_touch::Event::Up {
                time, id: finger, ..
            } => {
                let sampled_at = state.touches.clock.sampled_at(time, now, false);
                let Some(touch) = state.touches.end(finger) else {
                    return;
                };
                state.enter_token = None;
                drop(state);
                if touch.window.is_blocked() {
                    touch.cancel();
                    return;
                }
                if touch.is_tap {
                    this.end_composition();
                }
                let event = touch.event(TouchPhase::Ended, sampled_at);
                touch.window.handle_input(PlatformInput::Touch(event));
            }
            wl_touch::Event::Cancel => {
                drop(state);
                this.cancel_touches();
            }
            // Fingers don't depend on each other here, so they don't have to wait for the end of a
            // frame.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use gpui::PlatformWindow as _;
    use wayland_client::{WEnum, protocol::wl_seat};

    use super::super::{WaylandWindow, test_client::TestClient};
    use super::*;

    type Received = Rc<RefCell<Vec<(u64, TouchPhase, f32)>>>;

    /// Opens a window that records the id, phase and x position of its touches.
    fn open_window(client: &TestClient) -> (WaylandWindow, Received) {
        let window = client.open_window();
        let received = Received::default();
        window.on_input(Box::new({
            let received = received.clone();
            move |input| {
                if let PlatformInput::Touch(event) = input {
                    received
                        .borrow_mut()
                        .push((event.id.0, event.phase, event.position.x.into()));
                }
                gpui::DispatchEventResult::default()
            }
        }));
        (window, received)
    }

    fn set_capabilities(client: &TestClient, capabilities: wl_seat::Capability) {
        let seat = client.state().wl_seat.clone();
        client.send(
            &seat,
            wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(capabilities),
            },
        );
    }

    fn connect_touchscreen(client: &TestClient) -> wl_touch::WlTouch {
        set_capabilities(client, wl_seat::Capability::Touch);
        client.state().wl_touch.clone().expect("touchscreen")
    }

    fn down(window: &WaylandWindow, id: i32, x: f64) -> wl_touch::Event {
        wl_touch::Event::Down {
            serial: 10 + id as u32,
            time: 0,
            surface: window.0.surface(),
            id,
            x,
            y: 0.,
        }
    }

    fn motion(id: i32, x: f64) -> wl_touch::Event {
        wl_touch::Event::Motion {
            time: 0,
            id,
            x,
            y: 0.,
        }
    }

    fn up(id: i32) -> wl_touch::Event {
        wl_touch::Event::Up {
            serial: 99,
            time: 0,
            id,
        }
    }

    #[test]
    fn fingers_stay_with_the_window_they_touched() {
        use TouchPhase::{Ended, Moved, Started};

        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let (window, received) = open_window(&client);
        let (other, received_by_other) = open_window(&client);

        for event in [
            down(&window, 0, 1.),
            wl_touch::Event::Frame,
            down(&other, 1, 2.),
            motion(0, 3.),
            motion(1, 4.),
            up(0),
            // The next finger gets the number of the lifted one.
            down(&window, 0, 5.),
            up(1),
            up(0),
        ] {
            client.send(&touchscreen, event);
        }

        assert_eq!(
            *received.borrow(),
            [
                (1, Started, 1.),
                (1, Moved, 3.),
                (1, Ended, 3.),
                (3, Started, 5.),
                (3, Ended, 5.),
            ]
        );
        assert_eq!(
            *received_by_other.borrow(),
            [(2, Started, 2.), (2, Moved, 4.), (2, Ended, 4.)]
        );
        // Requests that need a press are declined with the serial of a release.
        let press = client.state().serial_tracker.get(SerialKind::MousePress);
        assert_eq!(press.as_raw(), 10);
    }

    #[test]
    fn touches_without_an_end_are_cancelled() {
        use TouchPhase::{Cancelled, Started};

        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let (window, received) = open_window(&client);
        let received = move || mem::take(&mut *received.borrow_mut());

        client.send(&touchscreen, down(&window, 0, 1.));
        client.send(&touchscreen, wl_touch::Event::Cancel);
        client.send(&touchscreen, up(0));
        assert_eq!(received(), [(1, Started, 1.), (1, Cancelled, 1.)]);

        client.send(&touchscreen, down(&window, 0, 2.));
        client.send(&touchscreen, down(&window, 0, 3.));
        assert_eq!(
            received(),
            [(2, Started, 2.), (2, Cancelled, 2.), (3, Started, 3.)]
        );

        set_capabilities(&client, wl_seat::Capability::empty());
        assert_eq!(received(), [(3, Cancelled, 3.)]);
        client.send(&touchscreen, down(&window, 0, 4.));
        assert_eq!(received(), []);
    }

    #[test]
    fn a_dialog_ends_the_touches_below_it() {
        use TouchPhase::{Cancelled, Started};

        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let (window, received) = open_window(&client);
        let (dialog, _) = open_window(&client);
        for id in 0..2 {
            client.send(&touchscreen, down(&window, id, 1.));
        }

        window.0.add_child(dialog.0.surface().id(), true);
        client.send(&touchscreen, motion(0, 2.));
        for id in 0..2 {
            client.send(&touchscreen, up(id));
        }
        client.send(&touchscreen, down(&window, 0, 3.));
        client.send(&touchscreen, up(0));

        assert_eq!(
            *received.borrow(),
            [
                (1, Started, 1.),
                (2, Started, 1.),
                (1, Cancelled, 2.),
                (2, Cancelled, 1.),
            ]
        );
    }

    #[test]
    fn a_window_can_close_under_a_finger() {
        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let (window, received) = open_window(&client);
        client.send(&touchscreen, down(&window, 0, 1.));

        drop(window);
        client.send(&touchscreen, motion(0, 2.));
        client.send(&touchscreen, up(0));

        assert_eq!(*received.borrow(), [(1, TouchPhase::Started, 1.)]);
    }

    #[test]
    fn a_tap_ends_the_composition_and_a_pan_does_not() {
        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let (window, _) = open_window(&client);
        {
            let mut state = client.wayland.0.borrow_mut();
            state.keyboard_focused_window = Some(window.0.clone());
            state.pre_edit_text = Some("´".to_owned());
        }

        client.send(&touchscreen, down(&window, 0, 1.));
        client.send(&touchscreen, motion(0, 50.));
        client.send(&touchscreen, motion(0, 1.));
        client.send(&touchscreen, up(0));
        assert!(client.state().pre_edit_text.is_some());

        client.send(&touchscreen, down(&window, 0, 1.));
        client.send(&touchscreen, motion(0, 4.));
        client.send(&touchscreen, up(0));
        assert!(client.state().pre_edit_text.is_none());
    }

    #[test]
    fn the_first_touches_keep_their_distance() {
        let client = TestClient::connect();
        let touchscreen = connect_touchscreen(&client);
        let window = client.open_window();
        let sampled_at = Rc::new(RefCell::new(Vec::new()));
        window.on_input(Box::new({
            let sampled_at = sampled_at.clone();
            move |input| {
                if let PlatformInput::Touch(event) = input {
                    sampled_at.borrow_mut().extend(event.timestamp);
                }
                gpui::DispatchEventResult::default()
            }
        }));

        // The window gets all of them at once, as after a slow frame.
        let events = [
            down(&window, 0, 0.),
            motion(0, 10.),
            down(&window, 1, 0.),
            motion(0, 20.),
            up(1),
            up(0),
        ];
        for (sample, mut event) in (0..).zip(events) {
            if let wl_touch::Event::Down { time, .. }
            | wl_touch::Event::Motion { time, .. }
            | wl_touch::Event::Up { time, .. } = &mut event
            {
                *time = 10 * sample;
            }
            client.send(&touchscreen, event);
        }

        let sampled_at = sampled_at.take();
        let first = sampled_at[0];
        assert_eq!(
            Vec::from_iter(sampled_at.iter().map(|time| (*time - first).as_millis())),
            [0, 10, 20, 30, 40, 50]
        );
        assert!(sampled_at[5] <= Instant::now());
    }

    #[test]
    fn delayed_touches_keep_their_distance() {
        let millis = Duration::from_millis;
        let start = Instant::now() + millis(60_000);
        let mut clock = TouchClock::default();
        let mut sampled_at = |time: u32, arrival, is_first| {
            // The clock's range ends after 5 ms.
            let time = (u32::MAX - 5).wrapping_add(time);
            clock.sampled_at(time, start + millis(arrival), is_first)
        };

        // Two fingers, one after the other, wait for the first frame.
        for down in [0, 100] {
            let first = sampled_at(down, 500, true);
            for time in [10, 20, 30] {
                let moved = sampled_at(down + time, 500, false);
                assert_eq!(moved - first, millis(time.into()));
            }
        }

        // This one arrives at once, which tells the difference of the clocks.
        sampled_at(600, 600, true);
        for (time, is_first) in [(700, true), (710, false), (720, false)] {
            assert_eq!(sampled_at(time, 790, is_first), start + millis(time.into()));
        }

        // The compositor's clock is set, each time to another time.
        for (time, arrival) in [(10_000, 800), (0, 900), (100, 5_000)] {
            assert_eq!(
                sampled_at(time, arrival, true),
                start + millis(arrival) - MAX_WAIT
            );
        }
    }
}
