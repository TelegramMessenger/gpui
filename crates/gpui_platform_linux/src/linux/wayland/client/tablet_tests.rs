use super::{
    SerialKind, WaylandClientStatePtr, WaylandWindow,
    test_client::{FIRST_SEAT, RegistryEvent, TestClient},
};
use gpui::{
    CursorStyle, DispatchEventResult, ExternalDragPayload, FileDragPaths, MouseButton,
    PlatformInput, PlatformWindow as _, ScrollDelta, point, px,
};
use std::{cell::RefCell, path::PathBuf, rc::Rc};
use wayland_client::{
    Proxy as _, WEnum,
    protocol::{wl_compositor, wl_display, wl_pointer, wl_registry, wl_seat, wl_surface},
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2 as manager, zwp_tablet_seat_v2 as seat, zwp_tablet_tool_v2 as tool,
    zwp_tablet_v2 as tablet,
};

const TABLET: u32 = 0xff00_0000;
const TOOL: u32 = TABLET + 1;

const ERASER: u32 = TABLET + 2;

fn connect() -> TestClient {
    connect_with(&[
        RegistryEvent::Global(6, "zwp_tablet_manager_v2", 1),
        RegistryEvent::Global(7, "wp_cursor_shape_manager_v1", 1),
        RegistryEvent::Global(8, "wl_data_device_manager", 3),
    ])
}

fn bound(client: &TestClient, global: u32) -> u32 {
    let registry = client.requests(1, wl_display::REQ_GET_REGISTRY_OPCODE)[0][0];
    let binds = client.requests(registry, wl_registry::REQ_BIND_OPCODE);
    let bind = binds.iter().find(|args| args[0] == global).expect("global");
    *bind.last().unwrap()
}

fn tablet_seat(client: &TestClient) -> u32 {
    client
        .last_request(bound(client, 6), manager::REQ_GET_TABLET_SEAT_OPCODE)
        .unwrap()[0]
}

fn connect_with(globals: &'static [RegistryEvent]) -> TestClient {
    let mut client = TestClient::connect_with(globals, &[]);
    let seat = tablet_seat(&client);
    client.emit(seat, seat::EVT_TABLET_ADDED_OPCODE, &[TABLET]);
    client.emit(TABLET, tablet::EVT_DONE_OPCODE, &[]);
    client.emit(seat, seat::EVT_TOOL_ADDED_OPCODE, &[TOOL]);
    client.emit(TOOL, tool::EVT_DONE_OPCODE, &[]);
    client
}

fn enter(client: &mut TestClient, window: &WaylandWindow) {
    enter_with(client, TOOL, window);
}

fn enter_with(client: &mut TestClient, tool: u32, window: &WaylandWindow) {
    client.emit_together(
        tool,
        &[
            (
                tool::EVT_PROXIMITY_IN_OPCODE,
                vec![10, TABLET, window.0.surface().id().protocol_id()],
            ),
            (tool::EVT_MOTION_OPCODE, vec![256 * 7, 256 * 9]),
            (tool::EVT_FRAME_OPCODE, vec![100]),
        ],
    );
}

fn frame(client: &mut TestClient, opcode: u16, args: &[u32], time: u32) {
    client.emit_together(
        TOOL,
        &[
            (opcode, args.to_vec()),
            (tool::EVT_FRAME_OPCODE, vec![time]),
        ],
    );
}

fn record(window: &WaylandWindow) -> Rc<RefCell<Vec<PlatformInput>>> {
    let inputs = Rc::new(RefCell::new(Vec::new()));
    window.on_input(Box::new({
        let inputs = inputs.clone();
        move |input| {
            inputs.borrow_mut().push(input);
            DispatchEventResult::default()
        }
    }));
    inputs
}

fn enter_mouse(client: &TestClient, window: &WaylandWindow) -> wl_pointer::WlPointer {
    let seat = client.state().wl_seat.clone();
    client.send(
        &seat,
        wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(wl_seat::Capability::Pointer),
        },
    );
    let pointer = client.state().wl_pointer.clone().unwrap();
    client.send(
        &pointer,
        wl_pointer::Event::Enter {
            serial: 1,
            surface: window.0.surface(),
            surface_x: 3.,
            surface_y: 4.,
        },
    );
    pointer
}

#[test]
fn hover_follows_motion_and_ends_on_proximity_out() {
    let mut client = connect();
    let window = client.open_window();
    enter(&mut client, &window);
    assert!(window.is_hovered());
    assert_eq!(client.state().mouse_location, Some(point(px(7.), px(9.))));
    frame(&mut client, tool::EVT_MOTION_OPCODE, &[512, 768], 101);
    assert_eq!(client.state().mouse_location, Some(point(px(2.), px(3.))));
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 102);
    assert!(!window.is_hovered());
}

#[test]
fn tip_uses_the_press_serial_and_frame_time_for_clicks() {
    let mut client = connect();
    let window = client.open_window();
    let inputs = record(&window);
    enter(&mut client, &window);
    for time in [110, 150, 3000] {
        frame(&mut client, tool::EVT_DOWN_OPCODE, &[time + 1], time);
        frame(&mut client, tool::EVT_UP_OPCODE, &[], time + 1);
    }
    let inputs = inputs.borrow();
    let clicks = inputs
        .iter()
        .filter_map(|input| {
            if let PlatformInput::MouseDown(e) = input {
                Some((e.button, e.click_count))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        clicks,
        [
            (MouseButton::Left, 1),
            (MouseButton::Left, 2),
            (MouseButton::Left, 1)
        ]
    );
    assert_eq!(
        client
            .state()
            .serial_tracker
            .get(SerialKind::MousePress)
            .as_raw(),
        3001
    );
    assert_eq!(client.state().click.clicks.held.pressed_button(), None);
}

#[test]
fn side_button_clicks_with_the_right_button() {
    let mut client = connect();
    let window = client.open_window();
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_BUTTON_OPCODE, &[20, 0x14b, 1], 101);
    assert_eq!(
        client.state().click.clicks.held.pressed_button(),
        Some(MouseButton::Right)
    );
    frame(&mut client, tool::EVT_BUTTON_OPCODE, &[21, 0x14b, 0], 102);
    assert_eq!(client.state().click.clicks.held.pressed_button(), None);
    assert_eq!(
        client
            .state()
            .serial_tracker
            .get(SerialKind::MousePress)
            .as_raw(),
        20
    );
}

fn check_lost_pen(remove: impl FnOnce(&mut TestClient)) {
    let mut client = connect();
    let window = client.open_window();
    let inputs = record(&window);
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    remove(&mut client);
    assert!(!window.is_hovered());
    assert_eq!(client.state().click.clicks.held.pressed_button(), None);
    assert!(
        matches!(inputs.borrow().as_slice(), [.., PlatformInput::MouseDown(_), PlatformInput::MouseUp(up), PlatformInput::MouseExited(_)] if up.position == point(px(-1.), px(-1.)))
    );
}

#[test]
fn a_pen_taken_over_by_the_compositor_ends_the_press() {
    check_lost_pen(|client| frame(client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 102));
}
#[test]
fn removing_the_tool_ends_the_press_and_hover() {
    check_lost_pen(|client| client.emit(TOOL, tool::EVT_REMOVED_OPCODE, &[]));
}
#[test]
fn removing_the_tablet_ends_the_press_and_hover() {
    check_lost_pen(|client| client.emit(TABLET, tablet::EVT_REMOVED_OPCODE, &[]));
}

#[test]
fn the_last_frame_moves_and_releases_before_the_pen_leaves() {
    let mut client = connect();
    let window = client.open_window();
    let inputs = record(&window);
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    client.emit_together(
        TOOL,
        &[
            (tool::EVT_MOTION_OPCODE, vec![256 * 20, 256 * 30]),
            (tool::EVT_UP_OPCODE, vec![]),
            (tool::EVT_PROXIMITY_OUT_OPCODE, vec![]),
            (tool::EVT_FRAME_OPCODE, vec![102]),
        ],
    );
    assert!(
        matches!(inputs.borrow().as_slice(), [.., PlatformInput::MouseUp(up), PlatformInput::MouseExited(_)] if up.position == point(px(20.), px(30.)))
    );
    assert!(!window.is_hovered());
}

#[test]
fn a_file_dragged_out_with_the_pen_keeps_its_source() {
    let mut client = connect();
    let window = client.open_window();
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    let paths = FileDragPaths::new([(PathBuf::from("/tmp/file"), false)]);
    assert!(
        WaylandClientStatePtr(Rc::downgrade(&client.wayland.0))
            .start_external_drag(&window.0.surface(), &ExternalDragPayload::Files(paths))
    );
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 102);
    assert!(client.state().external_drag.is_some());
}

#[test]
fn the_mouse_works_after_the_pen_closes_the_window_it_presses() {
    let mut client = connect();
    let main = client.open_window();
    let popup = client.open_window();
    let pointer = enter_mouse(&client, &main);
    enter(&mut client, &popup);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    drop(popup);
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 102);
    client.send(
        &pointer,
        wl_pointer::Event::Motion {
            time: 103,
            surface_x: 8.,
            surface_y: 5.,
        },
    );
    assert!(main.is_hovered());
    assert_eq!(client.state().mouse_location, Some(point(px(8.), px(5.))));
}

#[test]
fn the_first_wheel_step_after_the_pen_scrolls_by_lines() {
    let mut client = connect();
    let window = client.open_window();
    let pointer = enter_mouse(&client, &window);
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 101);
    let inputs = record(&window);
    let axis = WEnum::Value(wl_pointer::Axis::VerticalScroll);
    for event in [
        wl_pointer::Event::AxisSource {
            axis_source: WEnum::Value(wl_pointer::AxisSource::Wheel),
        },
        wl_pointer::Event::AxisValue120 {
            axis,
            value120: 120,
        },
        wl_pointer::Event::Axis {
            time: 102,
            axis,
            value: 10.,
        },
        wl_pointer::Event::Frame,
    ] {
        client.send(&pointer, event);
    }
    assert!(
        matches!(inputs.borrow().as_slice(), [.., PlatformInput::Scroll(e)] if matches!(e.delta, ScrollDelta::Lines(_)))
    );
}

#[test]
fn each_tool_gets_its_own_cursor_surface() {
    let mut client = connect_with(&[RegistryEvent::Global(6, "zwp_tablet_manager_v2", 1)]);
    let seat = tablet_seat(&client);
    client.emit(seat, seat::EVT_TOOL_ADDED_OPCODE, &[ERASER]);
    let window = client.open_window();
    let compositor = bound(&client, 1);
    let surfaces = |client: &TestClient| {
        client
            .requests(compositor, wl_compositor::REQ_CREATE_SURFACE_OPCODE)
            .len()
    };
    let before = surfaces(&client);
    enter(&mut client, &window);
    assert_eq!(surfaces(&client), before + 1);
    let cursor = client
        .last_request(compositor, wl_compositor::REQ_CREATE_SURFACE_OPCODE)
        .unwrap()[0];
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 101);
    assert_eq!(
        client
            .requests(cursor, wl_surface::REQ_DESTROY_OPCODE)
            .len(),
        1
    );
    enter_with(&mut client, ERASER, &window);
    assert_eq!(surfaces(&client), before + 2);
}

#[test]
fn a_second_tool_waits_until_the_first_leaves() {
    let mut client = connect();
    let seat = tablet_seat(&client);
    client.emit(seat, seat::EVT_TOOL_ADDED_OPCODE, &[ERASER]);
    let window = client.open_window();
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    enter_with(&mut client, ERASER, &window);
    client.emit_together(
        ERASER,
        &[
            (tool::EVT_MOTION_OPCODE, vec![256 * 20, 256 * 30]),
            (tool::EVT_UP_OPCODE, vec![]),
            (tool::EVT_FRAME_OPCODE, vec![102]),
            (tool::EVT_PROXIMITY_OUT_OPCODE, vec![]),
            (tool::EVT_FRAME_OPCODE, vec![102]),
        ],
    );
    assert_eq!(client.state().mouse_location, Some(point(px(7.), px(9.))));
    assert!(window.is_hovered());
    assert_eq!(
        client.state().click.clicks.held.pressed_button(),
        Some(MouseButton::Left)
    );
    frame(&mut client, tool::EVT_UP_OPCODE, &[], 103);
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 104);
    enter_with(&mut client, ERASER, &window);
    assert!(window.is_hovered());
}

#[test]
fn a_mouse_drag_survives_the_pen_and_the_mouse_can_return() {
    let mut client = connect();
    let mouse = client.open_window();
    let pen = client.open_window();
    let pointer = enter_mouse(&client, &mouse);
    let button = |state| wl_pointer::Event::Button {
        serial: 2,
        time: 90,
        button: 0x110,
        state: WEnum::Value(state),
    };
    client.send(&pointer, button(wl_pointer::ButtonState::Pressed));
    enter(&mut client, &pen);
    assert!(mouse.is_hovered());
    client.send(&pointer, button(wl_pointer::ButtonState::Released));
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[12], 110);
    client.send(
        &pointer,
        wl_pointer::Event::Motion {
            time: 111,
            surface_x: 6.,
            surface_y: 5.,
        },
    );
    assert!(pen.is_hovered());
    client.send(&pointer, button(wl_pointer::ButtonState::Released));
    assert_eq!(
        client.state().click.clicks.held.pressed_button(),
        Some(MouseButton::Left)
    );
    frame(&mut client, tool::EVT_UP_OPCODE, &[], 111);
    client.send(
        &pointer,
        wl_pointer::Event::Motion {
            time: 112,
            surface_x: 8.,
            surface_y: 5.,
        },
    );
    assert!(mouse.is_hovered());
    assert!(!pen.is_hovered());
    client.send(&pointer, button(wl_pointer::ButtonState::Pressed));
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 113);
    assert_eq!(
        client.state().click.clicks.held.pressed_button(),
        Some(MouseButton::Left)
    );
    client.send(&pointer, button(wl_pointer::ButtonState::Released));
    assert_eq!(client.state().click.clicks.held.pressed_button(), None);
}

#[test]
fn a_tip_that_went_down_during_a_mouse_drag_releases_nothing() {
    let mut client = connect();
    let window = client.open_window();
    let pointer = enter_mouse(&client, &window);
    let button = |state| wl_pointer::Event::Button {
        serial: 2,
        time: 90,
        button: 0x110,
        state: WEnum::Value(state),
    };
    client.send(&pointer, button(wl_pointer::ButtonState::Pressed));
    enter(&mut client, &window);
    frame(&mut client, tool::EVT_DOWN_OPCODE, &[11], 101);
    client.send(&pointer, button(wl_pointer::ButtonState::Released));
    let inputs = record(&window);
    frame(&mut client, tool::EVT_UP_OPCODE, &[], 102);
    assert!(matches!(
        inputs.borrow().as_slice(),
        [PlatformInput::MouseExited(_), PlatformInput::MouseMove(_)]
    ));
}

#[test]
fn the_pen_works_after_the_mouse_closes_the_window_it_presses() {
    let mut client = connect();
    let main = client.open_window();
    let popup = client.open_window();
    let pointer = enter_mouse(&client, &popup);
    client.send(
        &pointer,
        wl_pointer::Event::Button {
            serial: 2,
            time: 90,
            button: 0x110,
            state: WEnum::Value(wl_pointer::ButtonState::Pressed),
        },
    );
    drop(popup);
    enter(&mut client, &main);
    assert!(main.is_hovered());
}

#[test]
fn removing_the_seat_ends_the_press_and_destroys_its_objects() {
    check_lost_pen(|client| {
        let seat = tablet_seat(client);
        let registry = client.requests(1, wl_display::REQ_GET_REGISTRY_OPCODE)[0][0];
        client.emit(
            registry,
            wl_registry::EVT_GLOBAL_REMOVE_OPCODE,
            &[FIRST_SEAT],
        );
        for (object, destroy) in [
            (TOOL, tool::REQ_DESTROY_OPCODE),
            (TABLET, tablet::REQ_DESTROY_OPCODE),
            (seat, seat::REQ_DESTROY_OPCODE),
        ] {
            assert_eq!(client.requests(object, destroy).len(), 1);
        }
    });
}

#[test]
fn the_cursor_uses_the_tool_and_proximity_serial() {
    use wayland_protocols::wp::cursor_shape::v1::client::{
        wp_cursor_shape_device_v1 as device, wp_cursor_shape_manager_v1 as shapes,
    };
    let mut client = connect();
    let window = client.open_window();
    enter(&mut client, &window);
    let request = client
        .last_request(bound(&client, 7), shapes::REQ_GET_TABLET_TOOL_V2_OPCODE)
        .unwrap();
    assert_eq!(request[1], TOOL);
    assert_eq!(
        client.last_request(request[0], device::REQ_SET_SHAPE_OPCODE),
        Some(vec![10, device::Shape::Default as u32])
    );
    client.wayland.set_cursor_style(CursorStyle::IBeam);
    assert_eq!(
        client.last_request(request[0], device::REQ_SET_SHAPE_OPCODE),
        Some(vec![10, device::Shape::Text as u32])
    );
}

#[test]
fn two_side_buttons_share_one_right_click() {
    let mut client = connect();
    let window = client.open_window();
    let inputs = record(&window);
    enter(&mut client, &window);
    for (serial, button, pressed) in [(21, 0x14b, 1), (22, 0x14c, 1), (23, 0x14b, 0)] {
        frame(
            &mut client,
            tool::EVT_BUTTON_OPCODE,
            &[serial, button, pressed],
            serial + 100,
        );
    }
    assert_eq!(
        client.state().click.clicks.held.pressed_button(),
        Some(MouseButton::Right)
    );
    frame(&mut client, tool::EVT_BUTTON_OPCODE, &[24, 0x14c, 0], 130);
    frame(&mut client, tool::EVT_PROXIMITY_OUT_OPCODE, &[], 131);
    assert!(
        matches!(inputs.borrow().as_slice(), [PlatformInput::MouseMove(_),PlatformInput::MouseDown(_),PlatformInput::MouseUp(e),PlatformInput::MouseExited(_)] if e.button==MouseButton::Right)
    );
}
