//! Hands the files or the text that leaves a window to the program that it is dropped on.
use super::*;
use crate::linux::{
    platform::external_drag_offer,
    x11::file_drag::{ANSWER_TIMEOUT, FileDrag, Messages, Spot, client_message, target_at},
};
use gpui::{ExternalDragPayload, MouseButton};
use std::{iter, sync::Arc};
use x11rb::protocol::xproto::{
    KeyButMask, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent,
};

/// What this client offers in `XdndSelection`. A target can read it a little after the drop.
pub(super) struct Dragged {
    pub(super) source: xproto::Window,
    pub(super) is_text: bool,
    formats: Vec<(xproto::Atom, Arc<[u8]>)>,
}

impl X11ClientStatePtr {
    /// Takes over a drag that leaves the window `source`. Returns false if there is nothing to drag
    /// or no button down that could end it.
    pub(in crate::linux::x11) fn start_file_drag(
        &self,
        source: xproto::Window,
        payload: &ExternalDragPayload,
    ) -> bool {
        self.get_client()
            .and_then(|client| client.start_file_drag(source, payload).log_err())
            .unwrap_or(false)
    }
}

impl X11Client {
    fn start_file_drag(
        &self,
        source: xproto::Window,
        payload: &ExternalDragPayload,
    ) -> anyhow::Result<bool> {
        let offer = external_drag_offer(payload);
        if offer.is_empty() {
            return Ok(false);
        }
        self.stop_file_drag_timer();
        let mut state = self.0.borrow_mut();
        let connection = state.xcb_connection.clone();
        let selection = state.atoms.XdndSelection;
        let pointer = get_reply(
            || "Failed to look for the button of a file drag",
            connection.query_pointer(source),
        )?;
        if !pointer.mask.contains(KeyButMask::BUTTON1) {
            return Ok(false);
        }
        let formats = offer
            .iter()
            .map(|(name, data)| {
                let atom = get_reply(
                    || "Failed to name a dragged format",
                    connection.intern_atom(false, name.as_bytes()),
                )?;
                Ok((atom.atom, data.clone()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let types: Vec<_> = formats.iter().map(|&(atom, _)| atom).collect();
        check_reply(
            || "Failed to list the dragged formats",
            connection.change_property32(
                xproto::PropMode::REPLACE,
                source,
                state.atoms.XdndTypeList,
                AtomEnum::ATOM,
                &types,
            ),
        )?;
        check_reply(
            || "Failed to offer the dragged files",
            connection.set_selection_owner(source, selection, x11rb::CURRENT_TIME),
        )?;
        // The target of the last drag may not have answered yet, and these are other files.
        if let Some(mut last) = state.file_drag.take() {
            let was_over = last.is_over();
            let messages = last.give_up();
            state.send_file_drag_messages(last.source, &last.types, messages);
            // Another window of the app never hears of the end of its drag otherwise, and keeps
            // the button down. The window that starts the drag is inside of its update now, so the
            // news comes afterwards. A drag of the same window ends with its own.
            if !was_over && last.source != source {
                let (this, last) = (state.this.clone(), last.source);
                state.loop_handle.insert_idle(move |_| {
                    if let Some(window) =
                        this.get_client().and_then(|client| client.get_window(last))
                    {
                        window.handle_input(PlatformInput::FileDrop(FileDropEvent::Ended));
                    }
                });
            }
        }
        state.dragged = Some(Dragged {
            source,
            is_text: matches!(payload, ExternalDragPayload::Text(_)),
            formats,
        });
        state.file_drag = Some(FileDrag::new(source, types));
        Ok(true)
    }

    /// Handles what belongs to a drag of files out of a window. Returns whether the event did.
    pub(super) fn handle_file_drag_out(&self, event: &Event) -> bool {
        let state = self.0.borrow();
        let atoms = state.atoms;
        match event {
            Event::SelectionRequest(request) if request.selection == atoms.XdndSelection => {
                state.send_dragged(request).log_err();
                return true;
            }
            Event::SelectionClear(event) if event.selection == atoms.XdndSelection => {
                drop(state);
                let mut state = self.0.borrow_mut();
                state
                    .dragged
                    .take_if(|dragged| dragged.source == event.owner);
                return true;
            }
            _ => {}
        }
        let Some(drag) = &state.file_drag else {
            return false;
        };
        let (source, is_held, has_button) = (drag.source, drag.is_held(), drag.has_button());
        // The press grabs the pointer for the window of the press. Its moves and its release come
        // to that window, also over another window of this program.
        let left = MouseButton::Left;
        match event {
            Event::XinputMotion(event) if event.event == source && has_button => {
                // Another program can take the pointer, and the release with it.
                let is_down = pressed_button_from_mask(event.button_mask[0]) == Some(left);
                let spot = spot(event);
                drop(state);
                self.remember_pointer(event, event.button_mask[0]);
                self.move_file_drag(is_down.then_some(spot));
                true
            }
            Event::XinputButtonRelease(event)
                if event.event == source
                    && has_button
                    && matches!(
                        button_or_scroll_from_event_detail(event.detail),
                        Some(ButtonOrScroll::Button(MouseButton::Left))
                    ) =>
            {
                let spot = spot(event);
                drop(state);
                let buttons = event.button_mask.first().unwrap_or(&0);
                self.remember_pointer(event, buttons & !button_bit(event.detail));
                // The last move can be missing, for example after a quick flick.
                if is_held {
                    self.move_file_drag(Some(spot));
                }
                self.step_file_drag(|drag| drag.released(spot.time));
                true
            }
            Event::KeyPress(event)
                if is_held
                    && state.xkb.key_get_one_sym(event.detail.into()) == xkbc::Keysym::Escape =>
            {
                drop(state);
                self.step_file_drag(FileDrag::cancel);
                true
            }
            Event::ClientMessage(message)
                if message.window == source && message.type_ == atoms.XdndStatus =>
            {
                let [target, flags, ..] = message.data.as_data32();
                drop(state);
                self.step_file_drag(|drag| drag.answered(target, flags & 1 != 0));
                true
            }
            Event::ClientMessage(message)
                if message.window == source && message.type_ == atoms.XdndFinished =>
            {
                let [target, ..] = message.data.as_data32();
                drop(state);
                self.step_file_drag(|drag| {
                    drag.finished(target);
                    Messages::new()
                });
                true
            }
            _ => false,
        }
    }

    /// The window hears no moves meanwhile, but the pointer has to be right after the drag.
    fn remember_pointer(&self, event: &xinput::ButtonPressEvent, buttons: u32) {
        let mut state = self.0.borrow_mut();
        state.pointer = PointerState {
            position: xinput_event_position(event.event_x, event.event_y, state.scale_factor),
            root: (event.root_x, event.root_y),
            buttons,
        };
    }

    /// Follows the pointer, or ends the drag if its button is up.
    fn move_file_drag(&self, spot: Option<Spot>) {
        let Some(spot) = spot else {
            return self.step_file_drag(FileDrag::give_up);
        };
        let state = self.0.borrow();
        let Some(drag) = state.file_drag.as_ref().filter(|drag| drag.is_held()) else {
            return;
        };
        let screen = state
            .windows
            .get(&drag.source)
            .map_or(state.x_root_index, |window| {
                window.state.borrow().screen_index()
            });
        let root = state.xcb_connection.setup().roots[screen].root;
        let target = target_at(&state.xcb_connection, &state.atoms, root, (spot.x, spot.y));
        drop(state);
        self.step_file_drag(|drag| drag.moved(target, spot));
    }

    /// Changes the drag, tells the targets, and tells GPUI once the drag is over.
    fn step_file_drag(&self, step: impl FnOnce(&mut FileDrag) -> Messages) {
        self.stop_file_drag_timer();
        let mut state = self.0.borrow_mut();
        let Some(drag) = &mut state.file_drag else {
            return;
        };
        let was_over = drag.is_over();
        let messages = step(drag);
        let types = drag.types.clone();
        let (source, is_over, has_button) = (drag.source, drag.is_over(), drag.has_button());
        state.send_file_drag_messages(source, &types, messages);
        if is_over && !has_button {
            state.file_drag = None;
        } else if !has_button {
            state.start_file_drag_timer().log_err();
        }
        drop(state);
        if is_over
            && !was_over
            && let Some(window) = self.get_window(source)
        {
            window.handle_input(PlatformInput::FileDrop(FileDropEvent::Ended));
        }
    }

    /// Ends the drag of a window that closes.
    pub(super) fn forget_file_drag(&self, source: xproto::Window) {
        let mut state = self.0.borrow_mut();
        state.dragged.take_if(|dragged| dragged.source == source);
        let Some(mut drag) = state.file_drag.take_if(|drag| drag.source == source) else {
            return;
        };
        let messages = drag.give_up();
        state.send_file_drag_messages(source, &drag.types, messages);
        drop(state);
        self.stop_file_drag_timer();
    }

    fn stop_file_drag_timer(&self) {
        let mut state = self.0.borrow_mut();
        if let Some(timer) = state.file_drag_timer.take() {
            state.loop_handle.remove(timer);
        }
    }
}

impl X11ClientState {
    fn send_file_drag_messages(
        &self,
        source: xproto::Window,
        types: &[xproto::Atom],
        messages: Messages,
    ) {
        for (target, message) in messages {
            let (kind, data) = client_message(message, source, target, types, &self.atoms);
            // The target can be gone by now. The next move finds the window that is there instead.
            self.xcb_connection
                .send_event(
                    false,
                    target.receiver,
                    EventMask::NO_EVENT,
                    ClientMessageEvent::new(32, target.window, kind, data),
                )
                .log_err();
        }
        xcb_flush(&self.xcb_connection);
    }

    /// Ends a drag whose target doesn't answer after the release.
    fn start_file_drag_timer(&mut self) -> anyhow::Result<()> {
        let this = self.this.clone();
        let timer = Timer::from_duration(ANSWER_TIMEOUT);
        let timer = self
            .loop_handle
            .insert_source(timer, move |_, (), _| {
                if let Some(client) = this.get_client() {
                    client.0.borrow_mut().file_drag_timer = None;
                    client.step_file_drag(FileDrag::give_up);
                }
                TimeoutAction::Drop
            })
            .map_err(|error| error.error)?;
        self.file_drag_timer = Some(timer);
        Ok(())
    }

    fn send_dragged(&self, request: &SelectionRequestEvent) -> anyhow::Result<()> {
        let atoms = &self.atoms;
        let connection = &self.xcb_connection;
        // ICCCM 2.2 lets older clients leave the property out.
        let property = match request.property {
            x11rb::NONE => request.target,
            property => property,
        };
        let (mode, requestor) = (xproto::PropMode::REPLACE, request.requestor);
        let formats = self
            .dragged
            .as_ref()
            .filter(|dragged| dragged.source == request.owner)
            .map(|dragged| dragged.formats.as_slice())
            .unwrap_or_default();
        let written = if !formats.is_empty() && request.target == atoms.TARGETS {
            let types = formats.iter().map(|&(atom, _)| atom);
            let targets: Vec<_> = iter::once(atoms.TARGETS).chain(types).collect();
            let kind = AtomEnum::ATOM;
            connection.change_property32(mode, requestor, property, kind, &targets)
        } else if let Some((kind, data)) = formats.iter().find(|(atom, _)| *atom == request.target)
        {
            connection.change_property8(mode, requestor, property, *kind, data)
        } else {
            return self.answer_file_request(request, x11rb::NONE);
        };
        let property = match check_reply(|| "Failed to write the dragged files", written) {
            Ok(()) => property,
            Err(error) => {
                log::warn!("{error:#}");
                x11rb::NONE
            }
        };
        self.answer_file_request(request, property)
    }

    fn answer_file_request(
        &self,
        request: &SelectionRequestEvent,
        property: xproto::Atom,
    ) -> anyhow::Result<()> {
        let answer = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property,
        };
        self.xcb_connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, answer)?;
        xcb_flush(&self.xcb_connection);
        Ok(())
    }
}

fn spot(event: &xinput::ButtonPressEvent) -> Spot {
    let pixel = |value: xinput::Fp1616| (value >> 16) as i16;
    Spot {
        x: pixel(event.root_x),
        y: pixel(event.root_y),
        time: event.time,
    }
}
