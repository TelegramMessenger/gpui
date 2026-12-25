//! Pens on Wayland. The events of a pen go through the code of the mouse, since some compositors
//! send a pen only through the tablet protocol.

use super::WaylandClientStatePtr;
use std::collections::{HashMap, HashSet};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_pointer::{ButtonState, Event as Pointer},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
    tablet::zv2::client::{
        zwp_tablet_manager_v2::ZwpTabletManagerV2, zwp_tablet_pad_group_v2 as group,
        zwp_tablet_pad_ring_v2 as ring, zwp_tablet_pad_strip_v2 as strip, zwp_tablet_pad_v2 as pad,
        zwp_tablet_seat_v2 as seat, zwp_tablet_tool_v2 as tool, zwp_tablet_v2 as tablet,
    },
};

pub(super) type TabletManager = ZwpTabletManagerV2;
type Tool = tool::ZwpTabletToolV2;
type Tablet = tablet::ZwpTabletV2;
type Seat = seat::ZwpTabletSeatV2;

delegate_noop!(WaylandClientStatePtr: ignore ZwpTabletManagerV2);
delegate_noop!(WaylandClientStatePtr: ignore ring::ZwpTabletPadRingV2);
delegate_noop!(WaylandClientStatePtr: ignore strip::ZwpTabletPadStripV2);

#[derive(Default)]
pub(super) struct Tablets {
    /// The cursor image of the active tool, when the compositor doesn't know cursor shapes. A
    /// surface keeps its role, so it can't be the one of the mouse or of another tool.
    pub(super) surface: Option<WlSurface>,
    seat: Option<Seat>,
    tablets: HashSet<Tablet>,
    tools: HashSet<Tool>,
    /// The tools near a tablet.
    pens: HashMap<Tool, Pen>,
    /// The tool that acts as the mouse now.
    pub(super) active: Option<Tool>,
    pub(super) shape: Option<WpCursorShapeDeviceV1>,
    /// Where the mouse is, also while a tool acts.
    mouse: Option<Focus>,
    /// The mouse has to enter its window again before its next event, since a tool acted meanwhile.
    resume_mouse: bool,
}

struct Focus {
    serial: u32,
    surface: WlSurface,
    position: Option<(f64, f64)>,
}

impl Focus {
    fn enter(&self) -> Option<Pointer> {
        let (surface_x, surface_y) = self.position?;
        Some(Pointer::Enter {
            serial: self.serial,
            surface: self.surface.clone(),
            surface_x,
            surface_y,
        })
    }
}

struct Pen {
    tablet: Tablet,
    focus: Focus,
    motion: bool,
    /// Serial, button and state of the presses and releases in this frame.
    buttons: Vec<(u32, u32, ButtonState)>,
    /// The side buttons that are held. Together they are one right button.
    sides: HashSet<u32>,
}

/// `BTN_LEFT` and `BTN_RIGHT` of the mouse.
const TIP: u32 = 0x110;
const SIDE: u32 = 0x111;

impl WaylandClientStatePtr {
    /// Handles an event of the mouse, unless a tool acts and the mouse can't take over.
    pub(super) fn mouse_event(&mut self, event: Pointer) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let busy = state.click.clicks.held.pressed_button().is_some();
        let tablets = &mut state.tablets;
        if tablets.seat.is_none() {
            drop(state);
            return self.pointer_event(event);
        }
        if let Pointer::Enter {
            serial,
            surface,
            surface_x,
            surface_y,
        } = &event
        {
            tablets.mouse = Some(Focus {
                serial: *serial,
                surface: surface.clone(),
                position: Some((*surface_x, *surface_y)),
            });
            tablets.resume_mouse = tablets.active.is_some();
        }
        if let Pointer::Leave { .. } = event {
            tablets.mouse = None;
            if std::mem::take(&mut tablets.resume_mouse) {
                return;
            }
        }
        if let Pointer::Motion {
            surface_x,
            surface_y,
            ..
        } = &event
            && let Some(mouse) = &mut tablets.mouse
        {
            mouse.position = Some((*surface_x, *surface_y));
        }
        if tablets.resume_mouse {
            if busy
                || !matches!(
                    event,
                    Pointer::Motion { .. }
                        | Pointer::Button {
                            state: WEnum::Value(ButtonState::Pressed),
                            ..
                        }
                        | Pointer::AxisSource { .. }
                        | Pointer::AxisDiscrete { .. }
                        | Pointer::AxisValue120 { .. }
                        | Pointer::Axis { .. }
                )
            {
                return;
            }
            tablets.resume_mouse = false;
            let enter = tablets.mouse.as_ref().and_then(Focus::enter);
            let active = tablets.active.clone();
            drop(state);
            if let Some(tool) = active {
                self.leave_pen(&tool);
            }
            if let Some(enter) = enter {
                self.pointer_event(enter);
            }
        } else if tablets.active.is_some() {
            return;
        } else {
            drop(state);
        }
        self.pointer_event(event);
    }

    fn finish_pen(&mut self, tool: &Tool) {
        self.leave_pen(tool);
        self.get_client().borrow_mut().tablets.pens.remove(tool);
    }

    fn leave_pen(&mut self, tool: &Tool) {
        let client = self.get_client();
        let state = client.borrow();
        if state.tablets.active.as_ref() != Some(tool) {
            return;
        }
        let Some(pen) = state.tablets.pens.get(tool) else {
            return;
        };
        let surface = pen.focus.surface.clone();
        drop(state);
        self.pointer_event(Pointer::Leave { serial: 0, surface });
        let mut state = client.borrow_mut();
        state.click.clicks.held.clear();
        state.tablets.active = None;
        if let Some(shape) = state.tablets.shape.take() {
            shape.destroy();
        }
        if let Some(surface) = state.tablets.surface.take() {
            surface.destroy();
        }
    }

    pub(super) fn remove_tablet_seat(&mut self) {
        let client = self.get_client();
        let active = client.borrow().tablets.active.clone();
        if let Some(tool) = active {
            self.finish_pen(&tool);
        }
        let tablets = std::mem::take(&mut client.borrow_mut().tablets);
        for tool in tablets.tools {
            tool.destroy();
        }
        for tablet in tablets.tablets {
            tablet.destroy();
        }
        if let Some(seat) = tablets.seat {
            seat.destroy();
        }
    }

    /// Applies the events that a tool sent since its last frame.
    fn pen_frame(&mut self, tool: &Tool, time: u32) {
        let client = self.get_client();
        let mut state = client.borrow_mut();
        let entering = state.tablets.active.is_none();
        let busy = state.click.clicks.held.pressed_button().is_some()
            && state.mouse_focused_window.is_some();
        let other = state
            .tablets
            .active
            .as_ref()
            .is_some_and(|active| active != tool);
        let Some(pen) = state.tablets.pens.get_mut(tool) else {
            return;
        };
        let moved = std::mem::take(&mut pen.motion);
        let buttons = std::mem::take(&mut pen.buttons);
        if other || (entering && (busy || (!moved && buttons.is_empty()))) {
            return;
        }
        let Some((surface_x, surface_y)) = pen.focus.position else {
            pen.buttons = buttons;
            return;
        };
        if entering {
            let enter = pen.focus.enter();
            let previous = state.mouse_focused_window.as_ref().map(|w| w.surface());
            state.tablets.resume_mouse = state.tablets.mouse.is_some();
            drop(state);
            if let Some(surface) = previous {
                self.pointer_event(Pointer::Leave { serial: 0, surface });
            }
            let mut state = client.borrow_mut();
            state.tablets.shape = state
                .globals
                .cursor_shape_manager
                .as_ref()
                .map(|manager| manager.get_tablet_tool_v2(tool, &state.globals.qh, ()));
            state.tablets.active = Some(tool.clone());
            drop(state);
            if let Some(enter) = enter {
                self.pointer_event(enter);
            }
        } else {
            drop(state);
            if moved {
                self.pointer_event(Pointer::Motion {
                    time,
                    surface_x,
                    surface_y,
                });
            }
        }
        for (serial, button, action) in buttons {
            let held = super::linux_button_to_gpui(button)
                .is_some_and(|b| client.borrow().click.clicks.held.contains(b));
            if held != (action == ButtonState::Pressed) {
                self.pointer_event(Pointer::Button {
                    serial,
                    time,
                    button,
                    state: WEnum::Value(action),
                });
            }
        }
    }
}

impl Dispatch<Tool, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        tool: &Tool,
        event: tool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use tool::Event;
        let client = this.get_client();
        match event {
            Event::ProximityIn {
                serial,
                tablet,
                surface,
            } => {
                this.finish_pen(tool);
                client.borrow_mut().tablets.pens.insert(
                    tool.clone(),
                    Pen {
                        tablet,
                        focus: Focus {
                            serial,
                            surface,
                            position: None,
                        },
                        motion: false,
                        buttons: Vec::new(),
                        sides: HashSet::new(),
                    },
                );
            }
            Event::ProximityOut => {
                let active = client.borrow().tablets.active.as_ref() == Some(tool);
                if active {
                    this.pen_frame(tool, 0);
                }
                this.finish_pen(tool);
            }
            Event::Removed => {
                this.finish_pen(tool);
                client.borrow_mut().tablets.tools.remove(tool);
                tool.destroy();
            }
            Event::Frame { time } => this.pen_frame(tool, time),
            Event::Motion { x, y } => {
                if let Some(pen) = client.borrow_mut().tablets.pens.get_mut(tool) {
                    pen.focus.position = Some((x, y));
                    pen.motion = true;
                }
            }
            Event::Down { serial } => {
                if let Some(pen) = client.borrow_mut().tablets.pens.get_mut(tool) {
                    pen.buttons.push((serial, TIP, ButtonState::Pressed));
                }
            }
            Event::Up => {
                if let Some(pen) = client.borrow_mut().tablets.pens.get_mut(tool) {
                    pen.buttons.push((0, TIP, ButtonState::Released));
                }
            }
            Event::Button {
                serial,
                button,
                state,
            } => {
                if let Some(pen) = client.borrow_mut().tablets.pens.get_mut(tool) {
                    let was_down = !pen.sides.is_empty();
                    if state == WEnum::Value(tool::ButtonState::Pressed) {
                        pen.sides.insert(button);
                    }
                    if state == WEnum::Value(tool::ButtonState::Released) {
                        pen.sides.remove(&button);
                    }
                    if was_down == pen.sides.is_empty() {
                        pen.buttons.push((
                            serial,
                            SIDE,
                            if was_down {
                                ButtonState::Released
                            } else {
                                ButtonState::Pressed
                            },
                        ));
                    }
                }
            }
            Event::Type { .. }
            | Event::HardwareSerial { .. }
            | Event::HardwareIdWacom { .. }
            | Event::Capability { .. }
            | Event::Done
            | Event::Pressure { .. }
            | Event::Distance { .. }
            | Event::Tilt { .. }
            | Event::Rotation { .. }
            | Event::Slider { .. }
            | Event::Wheel { .. } => {}
            _ => {}
        }
    }
}

impl Dispatch<Tablet, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        tablet: &Tablet,
        event: tablet::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let tablet::Event::Removed = event {
            let client = this.get_client();
            client.borrow_mut().tablets.tablets.remove(tablet);
            let tools = client
                .borrow()
                .tablets
                .pens
                .iter()
                .filter(|(_, pen)| pen.tablet == *tablet)
                .map(|(tool, _)| tool.clone())
                .collect::<Vec<_>>();
            for tool in tools {
                this.finish_pen(&tool);
            }
            tablet.destroy();
        }
    }
}

impl Dispatch<Seat, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &Seat,
        event: seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let client = this.get_client();
        match event {
            seat::Event::TabletAdded { id } => {
                client.borrow_mut().tablets.tablets.insert(id);
            }
            seat::Event::ToolAdded { id } => {
                client.borrow_mut().tablets.tools.insert(id);
            }
            seat::Event::PadAdded { id } => id.destroy(),
            _ => {}
        }
    }
    event_created_child!(WaylandClientStatePtr, Seat, [
        seat::EVT_TABLET_ADDED_OPCODE => (Tablet, ()),
        seat::EVT_TOOL_ADDED_OPCODE => (Tool, ()),
        seat::EVT_PAD_ADDED_OPCODE => (pad::ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<pad::ZwpTabletPadV2, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &pad::ZwpTabletPadV2,
        event: pad::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let pad::Event::Group { pad_group } = event {
            pad_group.destroy();
        }
    }
    event_created_child!(WaylandClientStatePtr, pad::ZwpTabletPadV2, [
        pad::EVT_GROUP_OPCODE => (group::ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<group::ZwpTabletPadGroupV2, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &group::ZwpTabletPadGroupV2,
        event: group::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let group::Event::Ring { ring } = event {
            ring.destroy();
        } else if let group::Event::Strip { strip } = event {
            strip.destroy();
        }
    }
    event_created_child!(WaylandClientStatePtr, group::ZwpTabletPadGroupV2, [
        group::EVT_RING_OPCODE => (ring::ZwpTabletPadRingV2, ()),
        group::EVT_STRIP_OPCODE => (strip::ZwpTabletPadStripV2, ()),
    ]);
}

impl Tablets {
    pub(super) fn new(
        globals: &super::Globals,
        seat: &wayland_client::protocol::wl_seat::WlSeat,
    ) -> Self {
        Self {
            seat: globals
                .tablet_manager
                .as_ref()
                .map(|m| m.get_tablet_seat(seat, &globals.qh, ())),
            ..Self::default()
        }
    }
}
