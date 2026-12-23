use gpui::{
    CursorStyle, ExternalDragPayload, FileDropEvent, MouseButton, PlatformInput, Point, point,
};
use gpui_util::ResultExt as _;
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        self, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
        EventMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent,
    },
    wrapper::ConnectionExt as _,
};

use super::{X11Client, X11ClientState, check_reply, get_reply, xcb_flush};
use crate::linux::file_uri_list;

const XDND_VERSION: u32 = 5;
const OLDEST_XDND_VERSION: u32 = 3;
const LEFT_BUTTON: u32 = 1;

#[derive(Default)]
pub(super) struct DragSource {
    pointer: Option<(Point<i16>, xproto::Timestamp)>,
    drag: Option<Drag>,
    uri_list: Vec<u8>,
}

struct Drag {
    window: xproto::Window,
    target: Option<Target>,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Moving,
    Released,
    Dropped,
}

#[derive(Clone, Copy)]
struct Target {
    window: xproto::Window,
    proxy: xproto::Window,
    version: u32,
    accepts: Option<bool>,
    awaits_status: bool,
    position_changed: bool,
}

impl X11Client {
    pub(crate) fn start_external_drag(
        &self,
        window: xproto::Window,
        payload: &ExternalDragPayload,
    ) -> bool {
        let ExternalDragPayload::Files(paths) = payload;
        let uri_list = file_uri_list(paths);
        if uri_list.is_empty() {
            return false;
        }
        let mut state = self.0.borrow_mut();
        let Some((_, time)) = state.drag_source.pointer else {
            return false;
        };
        state.leave_drop_target();
        let selection = state.atoms.XdndSelection;
        if check_reply(
            || "X11 SetSelectionOwner of XdndSelection failed.",
            state
                .xcb_connection
                .set_selection_owner(window, selection, time),
        )
        .log_err()
        .is_none()
        {
            return false;
        }
        state.drag_source.uri_list = uri_list.into_bytes();
        state.drag_source.drag = Some(Drag {
            window,
            target: None,
            phase: Phase::Moving,
        });
        state.show_drag_cursor();
        state.follow_pointer_with_drag();
        true
    }

    pub(super) fn move_drag(
        &self,
        pointer: Point<i16>,
        time: xproto::Timestamp,
        pressed_button: Option<MouseButton>,
    ) -> bool {
        let mut state = self.0.borrow_mut();
        state.drag_source.pointer = Some((pointer, time));
        match state.drag_source.drag.as_ref().map(|drag| drag.phase) {
            Some(Phase::Moving) if pressed_button == Some(MouseButton::Left) => {
                state.follow_pointer_with_drag();
                true
            }
            Some(Phase::Moving) => {
                drop(state);
                self.cancel_drag();
                false
            }
            Some(Phase::Released) => true,
            Some(Phase::Dropped) | None => false,
        }
    }

    pub(super) fn press_during_drag(&self, button: u32) -> bool {
        let phase = self
            .0
            .borrow()
            .drag_source
            .drag
            .as_ref()
            .map(|drag| drag.phase);
        match phase {
            Some(Phase::Moving | Phase::Released) if button == LEFT_BUTTON => {
                self.cancel_drag();
                false
            }
            Some(Phase::Moving | Phase::Released) => true,
            Some(Phase::Dropped) => {
                self.end_drag();
                false
            }
            None => false,
        }
    }

    pub(super) fn release_during_drag(&self, button: u32, time: xproto::Timestamp) -> bool {
        let mut state = self.0.borrow_mut();
        if let Some((_, last_time)) = state.drag_source.pointer.as_mut() {
            *last_time = time;
        }
        let Some(drag) = state.drag_source.drag.as_mut() else {
            return false;
        };
        match drag.phase {
            Phase::Moving if button != LEFT_BUTTON => true,
            Phase::Moving if drag.target.is_some_and(|target| target.awaits_status) => {
                drag.phase = Phase::Released;
                true
            }
            Phase::Moving => {
                drop(state);
                self.drop_or_cancel_drag();
                true
            }
            Phase::Released => true,
            Phase::Dropped => false,
        }
    }

    pub(super) fn drag_status(&self, data: [u32; 5]) {
        let [target_window, flags, ..] = data;
        let mut state = self.0.borrow_mut();
        let Some(drag) = state.drag_source.drag.as_mut() else {
            return;
        };
        let phase = drag.phase;
        let Some(target) = drag
            .target
            .as_mut()
            .filter(|target| target.window == target_window)
        else {
            return;
        };
        target.awaits_status = false;
        target.accepts = Some(flags & 1 != 0);
        let position_changed = target.position_changed;
        match phase {
            Phase::Moving => {
                if position_changed {
                    state.send_drag_position();
                }
                state.show_drag_cursor();
            }
            Phase::Released if position_changed => state.send_drag_position(),
            Phase::Released => {
                drop(state);
                self.drop_or_cancel_drag();
            }
            Phase::Dropped => {}
        }
    }

    pub(super) fn drag_finished(&self, data: [u32; 5]) {
        let finished = self
            .0
            .borrow()
            .drag_source
            .drag
            .as_ref()
            .is_some_and(|drag| {
                drag.phase == Phase::Dropped
                    && drag.target.is_some_and(|target| target.window == data[0])
            });
        if finished {
            self.end_drag();
        }
    }

    pub(super) fn cancel_drag(&self) -> bool {
        let mut state = self.0.borrow_mut();
        let Some(drag) = &state.drag_source.drag else {
            return false;
        };
        if drag.phase == Phase::Dropped {
            return false;
        }
        state.leave_drop_target();
        drop(state);
        self.end_drag();
        true
    }

    pub(super) fn forget_drag_source(&self, window: xproto::Window) {
        let mut state = self.0.borrow_mut();
        if state
            .drag_source
            .drag
            .as_ref()
            .is_some_and(|drag| drag.window == window)
        {
            state.leave_drop_target();
            state.drag_source.drag = None;
        }
    }

    pub(super) fn send_drag_data(&self, event: SelectionRequestEvent) {
        let state = self.0.borrow();
        let atoms = state.atoms;
        let connection = &state.xcb_connection;
        let property = if event.property == x11rb::NONE {
            event.target
        } else {
            event.property
        };
        let written = if event.target == atoms.TextUriList {
            check_reply(
                || "Failed to write the dragged files",
                connection.change_property8(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    event.target,
                    &state.drag_source.uri_list,
                ),
            )
            .log_err()
            .is_some()
        } else if event.target == atoms.TARGETS {
            check_reply(
                || "Failed to write the types of the drag",
                connection.change_property32(
                    PropMode::REPLACE,
                    event.requestor,
                    property,
                    AtomEnum::ATOM,
                    &[atoms.TARGETS, atoms.TextUriList],
                ),
            )
            .log_err()
            .is_some()
        } else {
            false
        };
        let notify = SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: event.time,
            requestor: event.requestor,
            selection: event.selection,
            target: event.target,
            property: if written { property } else { x11rb::NONE },
        };
        check_reply(
            || "Failed to answer a request for the dragged files",
            connection.send_event(false, event.requestor, EventMask::NO_EVENT, notify),
        )
        .log_err();
        xcb_flush(connection);
    }

    fn drop_or_cancel_drag(&self) {
        let mut state = self.0.borrow_mut();
        let time = state.drag_source.pointer.map_or(0, |(_, time)| time);
        let Some(drag) = state.drag_source.drag.as_mut() else {
            return;
        };
        let source = drag.window;
        match drag.target {
            Some(target) if target.accepts == Some(true) => {
                drag.phase = Phase::Dropped;
                state.restore_cursor_after_drag(source);
                let drop_atom = state.atoms.XdndDrop;
                state.send_to_drop_target(target, drop_atom, [source, 0, time, 0, 0]);
            }
            _ => {
                drop(state);
                self.cancel_drag();
            }
        }
    }

    fn end_drag(&self) {
        let mut state = self.0.borrow_mut();
        let Some(drag) = state.drag_source.drag.take() else {
            return;
        };
        state.restore_cursor_after_drag(drag.window);
        super::reset_all_pointer_device_scroll_positions(&mut state.pointer_device_states);
        drop(state);
        if let Some(window) = self.get_window(drag.window) {
            window.handle_input(PlatformInput::FileDrop(FileDropEvent::Ended));
        }
    }
}

impl X11ClientState {
    fn follow_pointer_with_drag(&mut self) {
        let Some((pointer, _)) = self.drag_source.pointer else {
            return;
        };
        let found = self.drop_target_at(pointer);
        let Some(drag) = &self.drag_source.drag else {
            return;
        };
        let source = drag.window;
        if drag.target.map(|target| target.window) != found.map(|target| target.window) {
            self.leave_drop_target();
            if let Some(drag) = &mut self.drag_source.drag {
                drag.target = found;
            }
            self.show_drag_cursor();
            if let Some(target) = found {
                let enter = self.atoms.XdndEnter;
                let uri_list = self.atoms.TextUriList;
                self.send_to_drop_target(
                    target,
                    enter,
                    [source, target.version << 24, uri_list, 0, 0],
                );
            }
        }
        match self
            .drag_source
            .drag
            .as_mut()
            .and_then(|drag| drag.target.as_mut())
        {
            Some(target) if target.awaits_status => target.position_changed = true,
            Some(_) => self.send_drag_position(),
            None => {}
        }
    }

    fn send_drag_position(&mut self) {
        let Some((pointer, time)) = self.drag_source.pointer else {
            return;
        };
        let atoms = self.atoms;
        let Some(drag) = &mut self.drag_source.drag else {
            return;
        };
        let source = drag.window;
        let Some(target) = &mut drag.target else {
            return;
        };
        target.awaits_status = true;
        target.position_changed = false;
        let target = *target;
        let position = u32::from(pointer.x as u16) << 16 | u32::from(pointer.y as u16);
        self.send_to_drop_target(
            target,
            atoms.XdndPosition,
            [source, 0, position, time, atoms.XdndActionCopy],
        );
    }

    fn leave_drop_target(&mut self) {
        let Some(drag) = &mut self.drag_source.drag else {
            return;
        };
        if drag.phase == Phase::Dropped {
            return;
        }
        let source = drag.window;
        if let Some(target) = drag.target.take() {
            let leave = self.atoms.XdndLeave;
            self.send_to_drop_target(target, leave, [source, 0, 0, 0, 0]);
        }
    }

    fn send_to_drop_target(&self, target: Target, message: xproto::Atom, data: [u32; 5]) {
        let event = ClientMessageEvent::new(32, target.window, message, data);
        check_reply(
            || "Failed to send a drag and drop message",
            self.xcb_connection
                .send_event(false, target.proxy, EventMask::NO_EVENT, event),
        )
        .log_err();
        xcb_flush(&self.xcb_connection);
    }

    fn drop_target_at(&self, pointer: Point<i16>) -> Option<Target> {
        let root = self.xcb_connection.setup().roots[self.x_root_index].root;
        let mut parent = root;
        loop {
            let child = get_reply(
                || "Failed to find the window under the drag",
                self.xcb_connection
                    .translate_coordinates(root, parent, pointer.x, pointer.y),
            )
            .log_err()?
            .child;
            if child == x11rb::NONE {
                return self.drop_target(root);
            }
            if let Some(target) = self.drop_target(child) {
                return Some(target);
            }
            parent = child;
        }
    }

    fn drop_target(&self, window: xproto::Window) -> Option<Target> {
        let proxy_of = |window| self.first_property_value(window, self.atoms.XdndProxy);
        let proxy = proxy_of(window)
            .filter(|&proxy| proxy_of(proxy) == Some(proxy))
            .unwrap_or(window);
        let version = self.first_property_value(proxy, self.atoms.XdndAware)?;
        (version >= OLDEST_XDND_VERSION).then_some(Target {
            window,
            proxy,
            version: version.min(XDND_VERSION),
            accepts: None,
            awaits_status: false,
            position_changed: false,
        })
    }

    fn first_property_value(&self, window: xproto::Window, property: xproto::Atom) -> Option<u32> {
        self.xcb_connection
            .get_property(false, window, property, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn show_drag_cursor(&mut self) {
        let Some(drag) = &self.drag_source.drag else {
            return;
        };
        let style = match drag.target.and_then(|target| target.accepts) {
            Some(true) => CursorStyle::DragCopy,
            Some(false) => CursorStyle::OperationNotAllowed,
            None => CursorStyle::ClosedHand,
        };
        self.set_drag_cursor(drag.window, style);
    }

    fn restore_cursor_after_drag(&mut self, window: xproto::Window) {
        let style = self
            .cursor_styles
            .get(&window)
            .copied()
            .unwrap_or(CursorStyle::Arrow);
        self.set_drag_cursor(window, style);
    }

    fn set_drag_cursor(&mut self, window: xproto::Window, style: CursorStyle) {
        let Some(cursor) = self.get_cursor_icon(style) else {
            return;
        };
        check_reply(
            || "Failed to set the cursor of a drag",
            self.xcb_connection.change_window_attributes(
                window,
                &ChangeWindowAttributesAux {
                    cursor: Some(cursor),
                    ..Default::default()
                },
            ),
        )
        .log_err();
        xcb_flush(&self.xcb_connection);
    }
}

pub(super) fn root_point(x: i32, y: i32) -> Point<i16> {
    point((x >> 16) as i16, (y >> 16) as i16)
}
