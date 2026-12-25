//! Fingers on a touchscreen, on the wire of a small compositor. No display server is needed.
use super::{SerialKind, WaylandWindow, test_client::TestClient};
use gpui::{DispatchEventResult, PlatformInput, PlatformWindow as _, TouchEvent, TouchPhase};
use std::{cell::RefCell, rc::Rc, time::Duration};
use wayland_backend::protocol::WEnum;
use wayland_client::Proxy as _;
use wayland_client::protocol::{wl_seat, wl_touch};

struct Touchscreen {
    client: TestClient,
    touch: wl_touch::WlTouch,
}

impl Touchscreen {
    fn plug_in(client: &TestClient) -> wl_touch::WlTouch {
        let seat = client.state().wl_seat.clone();
        let capabilities = WEnum::Value(wl_seat::Capability::Touch);
        client.send(&seat, wl_seat::Event::Capabilities { capabilities });
        let touch = client.state().wl_touch.clone();
        touch.expect("the seat has a touchscreen")
    }

    fn connect() -> Self {
        let client = TestClient::connect();
        let touch = Self::plug_in(&client);
        Self { client, touch }
    }

    fn down(&self, window: &WaylandWindow, id: i32, time: u32, (x, y): (f64, f64)) {
        let (serial, surface) = (time.wrapping_add(100), window.0.surface());
        let down = wl_touch::Event::Down {
            serial,
            time,
            surface,
            id,
            x,
            y,
        };
        self.client.send(&self.touch, down);
    }

    fn motion(&self, id: i32, time: u32, (x, y): (f64, f64)) {
        self.client
            .send(&self.touch, wl_touch::Event::Motion { time, id, x, y });
    }

    fn up(&self, id: i32, time: u32) {
        let serial = time.wrapping_add(100);
        self.client
            .send(&self.touch, wl_touch::Event::Up { serial, time, id });
    }

    fn remove(&self) {
        let seat = self.client.state().wl_seat.clone();
        let capabilities = WEnum::Value(wl_seat::Capability::empty());
        self.client
            .send(&seat, wl_seat::Event::Capabilities { capabilities });
    }
}

fn record_touches(window: &WaylandWindow) -> Rc<RefCell<Vec<TouchEvent>>> {
    let touches = Rc::new(RefCell::new(Vec::new()));
    window.on_input(Box::new({
        let touches = touches.clone();
        move |input| {
            if let PlatformInput::Touch(event) = input {
                touches.borrow_mut().push(event);
            }
            DispatchEventResult::default()
        }
    }));
    touches
}

/// The finger, the phase and the position of each event.
fn summary(touches: &Rc<RefCell<Vec<TouchEvent>>>) -> Vec<(u64, TouchPhase, (f32, f32))> {
    let touches = touches.borrow();
    let at = |event: &TouchEvent| (event.position.x.into(), event.position.y.into());
    touches
        .iter()
        .map(|event| (event.id.0, event.phase, at(event)))
        .collect()
}

#[test]
fn a_finger_goes_to_the_window_it_landed_on() {
    let screen = Touchscreen::connect();
    let (window, other) = (screen.client.open_window(), screen.client.open_window());
    let (touches, others) = (record_touches(&window), record_touches(&other));

    // The clock of the compositor wraps around after the second sample.
    let t = |milliseconds: u32| (u32::MAX - 30).wrapping_add(milliseconds);
    screen.down(&window, 0, t(0), (10., 20.));
    screen.motion(0, t(16), (12., 26.));
    // The second finger lands on the other window, and the first goes on.
    screen.down(&other, 1, t(20), (50., 60.));
    screen.motion(0, t(32), (14., 30.));
    screen.up(0, t(48));
    screen.up(1, t(50));

    use TouchPhase::{Ended, Moved, Started};
    assert_eq!(
        summary(&touches),
        [
            (1, Started, (10., 20.)),
            (1, Moved, (12., 26.)),
            (1, Moved, (14., 30.)),
            (1, Ended, (14., 30.)),
        ]
    );
    assert_eq!(
        summary(&others),
        [(2, Started, (50., 60.)), (2, Ended, (50., 60.))]
    );
    // The samples keep the distances of the compositor's clock, however late they are handled.
    let touches = touches.borrow();
    let times = touches
        .iter()
        .map(|event| event.timestamp.unwrap() - touches[0].timestamp.unwrap());
    assert_eq!(
        times.collect::<Vec<_>>(),
        [0, 16, 32, 48].map(Duration::from_millis)
    );
    // The press that a window move or a popup grab can name.
    let serial = screen
        .client
        .state()
        .serial_tracker
        .get(SerialKind::MousePress);
    assert_eq!(serial.as_raw(), t(20).wrapping_add(100));
    // A tap can also ask for an activation token with it.
    let context = screen.client.state().serial_tracker.activation_context();
    let context = context.map(|context| (context.serial.as_raw(), context.requesting_surface.id()));
    assert_eq!(
        context,
        Some((t(20).wrapping_add(100), other.0.surface().id()))
    );
    // Another capabilities event leaves the touchscreen as it is.
    assert_eq!(Touchscreen::plug_in(&screen.client), screen.touch);
}

#[test]
fn fingers_are_cancelled_when_the_compositor_takes_them_away() {
    let screen = Touchscreen::connect();
    let window = screen.client.open_window();
    let touches = record_touches(&window);
    screen.down(&window, 0, 10, (1., 2.));
    screen.down(&window, 1, 11, (3., 4.));
    screen.client.send(&screen.touch, wl_touch::Event::Cancel);
    // The number of a cancelled finger is given out again.
    screen.up(0, 12);
    screen.down(&window, 0, 13, (5., 6.));
    screen.motion(0, 14, (7., 8.));

    // The touchscreen goes away with its finger on the screen.
    screen.remove();
    assert!(screen.client.state().wl_touch.is_none());
    screen.up(0, 15);
    let (touch, release) = (
        screen.touch.id().protocol_id(),
        wl_touch::REQ_RELEASE_OPCODE,
    );
    assert_eq!(screen.client.requests(touch, release).len(), 1);

    use TouchPhase::{Cancelled, Moved, Started};
    assert_eq!(
        summary(&touches),
        [
            (1, Started, (1., 2.)),
            (2, Started, (3., 4.)),
            (1, Cancelled, (1., 2.)),
            (2, Cancelled, (3., 4.)),
            (3, Started, (5., 6.)),
            (3, Moved, (7., 8.)),
            (3, Cancelled, (7., 8.)),
        ]
    );
    assert_ne!(Touchscreen::plug_in(&screen.client), screen.touch);
}

#[test]
fn a_window_behind_a_dialog_gets_no_new_fingers_but_the_last_of_the_old() {
    let screen = Touchscreen::connect();
    let window = screen.client.open_window();
    let touches = record_touches(&window);
    screen.down(&window, 0, 10, (1., 2.));
    screen.down(&window, 2, 11, (7., 8.));

    window.0.add_child(window.0.surface().id(), true);
    screen.motion(0, 20, (3., 4.));
    screen.down(&window, 1, 21, (5., 6.));
    screen.up(1, 22);
    screen.up(0, 30);
    screen.client.send(&screen.touch, wl_touch::Event::Cancel);

    use TouchPhase::{Cancelled, Ended, Started};
    assert_eq!(
        summary(&touches),
        [
            (1, Started, (1., 2.)),
            (2, Started, (7., 8.)),
            (1, Ended, (3., 4.)),
            (2, Cancelled, (7., 8.)),
        ]
    );
}

// GPUI turns the touches into clicks and scrolls itself, in `Window::dispatch_event`, for every
// platform. Here the touches that a compositor sends reach a window of the test platform.
#[gpui::test]
fn a_tap_a_pan_and_a_pinch_on_the_touchscreen_reach_their_element(cx: &mut gpui::TestAppContext) {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, Render, StatefulInteractiveElement as _,
        Styled as _, Window, div,
    };
    use std::cell::Cell;

    struct Target(Rc<Cell<usize>>, Rc<Cell<f32>>, Rc<Cell<f32>>);

    impl Render for Target {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (clicks, scrolled, zoom) = (self.0.clone(), self.1.clone(), self.2.clone());
            div()
                .id("target")
                .size_full()
                .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                .on_scroll(move |event, _, _| {
                    let delta = event
                        .delta
                        .pixel_delta(gpui::px(20.), gpui::size(gpui::px(1.), gpui::px(1.)));
                    scrolled.set(scrolled.get() + f32::from(delta.y));
                })
                .on_pinch(move |event, _, _| zoom.set(zoom.get() * (1. + event.delta)))
        }
    }

    let screen = Touchscreen::connect();
    let wayland_window = screen.client.open_window();
    let touches = Rc::new(RefCell::new(Vec::new()));
    wayland_window.on_input(Box::new({
        let touches = touches.clone();
        move |input| {
            touches.borrow_mut().push(input);
            DispatchEventResult::default()
        }
    }));
    let (clicks, scrolled) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0.)));
    let zoom = Rc::new(Cell::new(1.));
    let window = cx.add_window({
        let (clicks, scrolled, zoom) = (clicks.clone(), scrolled.clone(), zoom.clone());
        move |_, _| Target(clicks, scrolled, zoom)
    });
    let mut handle = |touches: &Rc<RefCell<Vec<PlatformInput>>>| {
        for input in touches.take() {
            let any: gpui::AnyWindowHandle = window.into();
            any.update(cx, |_, window, cx| window.dispatch_event(input, cx))
                .unwrap();
        }
    };

    screen.down(&wayland_window, 0, 1000, (30., 40.));
    screen.up(0, 1040);
    handle(&touches);
    assert_eq!((clicks.get(), scrolled.get()), (1, 0.));

    screen.down(&wayland_window, 1, 2000, (30., 100.));
    for step in 1..=10 {
        screen.motion(1, 2000 + step * 16, (30., 100. + 10. * step as f64));
    }
    screen.up(1, 2200);
    handle(&touches);
    assert_eq!(clicks.get(), 1);
    assert!(scrolled.get() != 0., "the pan did not scroll");

    scrolled.set(0.);
    screen.down(&wayland_window, 2, 3000, (30., 40.));
    screen.down(&wayland_window, 3, 3010, (60., 80.));
    screen.motion(3, 3026, (150., 200.));
    screen.motion(2, 3042, (90., 120.));
    screen.up(3, 3058);
    screen.motion(2, 3074, (90., 20.));
    screen.up(2, 3090);
    handle(&touches);
    assert_eq!((clicks.get(), scrolled.get()), (1, 0.));
    assert!((zoom.get() - 2.).abs() < 1e-5, "zoom: {}", zoom.get());
}

#[test]
fn a_tap_ends_a_composition_and_a_pan_leaves_it() {
    let screen = Touchscreen::connect();
    let window = screen.client.open_window();
    screen.client.state_mut().keyboard_focused_window = Some(window.0.clone());
    screen.client.state_mut().pre_edit_text = Some("´".to_owned());

    // A finger that scrolls leaves the accent waiting for its letter, even if it comes back.
    screen.down(&window, 0, 0, (10., 20.));
    screen.motion(0, 16, (10., 60.));
    screen.motion(0, 32, (10., 20.));
    screen.up(0, 48);
    assert_eq!(screen.client.state().pre_edit_text.as_deref(), Some("´"));

    // So do two fingers that pinch.
    screen.down(&window, 0, 60, (10., 20.));
    screen.down(&window, 1, 64, (50., 20.));
    screen.up(0, 80);
    screen.up(1, 90);
    assert_eq!(screen.client.state().pre_edit_text.as_deref(), Some("´"));

    // A tap puts it in the text, as a click does.
    screen.down(&window, 0, 100, (10., 20.));
    screen.motion(0, 116, (13., 24.));
    screen.up(0, 132);
    assert_eq!(screen.client.state().pre_edit_text, None);
}
