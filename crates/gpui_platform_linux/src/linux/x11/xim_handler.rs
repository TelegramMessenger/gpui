use std::{default::Default, ops::Range};

use x11rb::protocol::{Event, xproto};
use xim::{AHashMap, AttributeName, Client, ClientError, ClientHandler};

pub(crate) enum XimCallbackEvent {
    XimXEvent(x11rb::protocol::Event),
    XimPreeditEvent(xproto::Window, String, Option<Range<usize>>),
    XimCommitEvent(xproto::Window, String),
    /// The server can make the next input context.
    XimReadyEvent,
    /// The server has answered `XimHandler::ask`.
    XimAnswerEvent,
}

/// Bit 7 of X11's `response_type` marks synthetic events from `SendEvent`.
fn forwarded_key_event(xev: xproto::KeyPressEvent) -> Option<Event> {
    match xev.response_type & 0x7f {
        xproto::KEY_PRESS_EVENT => Some(Event::KeyPress(xev)),
        xproto::KEY_RELEASE_EVENT => Some(Event::KeyRelease(xev)),
        _ => None,
    }
}

#[test]
fn forwarded_synthetic_key_events_are_dispatched() {
    let key_event = |response_type: u8, detail: u8| xproto::KeyPressEvent {
        response_type,
        detail,
        event: 42,
        ..Default::default()
    };
    assert!(matches!(
        forwarded_key_event(key_event(xproto::KEY_PRESS_EVENT | 0x80, 38)),
        Some(Event::KeyPress(ev)) if ev.detail == 38
    ));
    assert!(matches!(
        forwarded_key_event(key_event(xproto::KEY_RELEASE_EVENT | 0x80, 38)),
        Some(Event::KeyRelease(ev)) if ev.detail == 38
    ));
    assert!(forwarded_key_event(key_event(xproto::FOCUS_IN_EVENT | 0x80, 0)).is_none());
}

pub(crate) struct XimHandler {
    pub(super) im_id: u16,
    pub(super) connected: bool,
    /// The input context that has the focus, as far as the input method knows.
    pub(super) focused_ic: Option<u16>,
    pub(super) window: xproto::Window,
    pub(super) messages: super::xim_messages::XimMessages,
    /// The window that `X11rbClient` has made for this connection.
    pub(super) client_window: Option<xproto::Window>,
    pub(super) last_callback_event: Option<XimCallbackEvent>,
    /// One for each window that has had the focus, by the server's id. The server remembers in it
    /// whether the user has switched the input method on.
    input_contexts: AHashMap<u16, InputContext>,
    /// The window whose input context the server is making. The answer doesn't name it.
    requested_window: Option<xproto::Window>,
}

struct InputContext {
    window: xproto::Window,
    /// The text that the user is composing in the window.
    preedit: String,
}

impl XimHandler {
    pub(crate) fn new() -> Self {
        Self {
            im_id: Default::default(),
            connected: false,
            focused_ic: None,
            window: Default::default(),
            messages: Default::default(),
            client_window: None,
            last_callback_event: None,
            input_contexts: AHashMap::default(),
            requested_window: None,
        }
    }

    /// Asks the server something that it always answers. Its handshake ends with the same question.
    pub(super) fn ask<C: Client>(&self, client: &mut C) -> Result<(), ClientError> {
        client.get_im_values(self.im_id, &[AttributeName::QueryInputStyle])
    }

    pub(super) fn input_context(&self, window: xproto::Window) -> Option<u16> {
        let mut input_contexts = self.input_contexts.iter();
        input_contexts.find_map(|(id, context)| (context.window == window).then_some(*id))
    }

    /// Returns whether to ask the server now to make the input context of `self.window`.
    pub(super) fn request_input_context(&mut self) -> bool {
        if !self.connected || self.requested_window.is_some() {
            return false;
        }
        self.requested_window = Some(self.window);
        true
    }

    /// Returns the input context if its window has closed in the meantime.
    fn add_input_context(&mut self, input_context_id: u16) -> Option<u16> {
        match self.requested_window.take() {
            None | Some(x11rb::NONE) => Some(input_context_id),
            Some(window) => {
                let preedit = String::new();
                let input_context = InputContext { window, preedit };
                self.input_contexts.insert(input_context_id, input_context);
                None
            }
        }
    }

    /// Forgets a closed window and returns the input context the server can destroy.
    pub(super) fn remove_window(&mut self, window: xproto::Window) -> Option<u16> {
        if self.requested_window == Some(window) {
            self.requested_window = Some(x11rb::NONE);
        }
        let input_context_id = self.input_context(window)?;
        self.input_contexts.remove(&input_context_id);
        // The server can give this ID to the next context.
        self.focused_ic
            .take_if(|focused_ic| *focused_ic == input_context_id);
        Some(input_context_id)
    }

    fn reset_connection(&mut self) {
        self.connected = false;
        self.focused_ic = None;
        self.requested_window = None;
        self.input_contexts.clear();
    }

    /// Forgets the text that the user is composing in `self.window`.
    pub(super) fn clear_preedit(&mut self) {
        if let Some(input_context_id) = self.input_context(self.window) {
            self.clear_preedit_for_ic(input_context_id);
        }
    }

    fn clear_preedit_for_ic(&mut self, input_context_id: u16) {
        if let Some(input_context) = self.input_contexts.get_mut(&input_context_id) {
            input_context.preedit.clear();
        }
    }

    fn apply_commit(&mut self, input_context_id: u16, text: &str) {
        self.clear_preedit_for_ic(input_context_id);
        if let Some(input_context) = self.input_contexts.get(&input_context_id) {
            self.last_callback_event = Some(XimCallbackEvent::XimCommitEvent(
                input_context.window,
                String::from(text),
            ));
        }
    }

    fn apply_preedit_draw(
        &mut self,
        input_context_id: u16,
        caret: i32,
        chg_first: i32,
        chg_len: i32,
        status: xim::PreeditDrawStatus,
        preedit_string: &str,
    ) {
        let Some(input_context) = self.input_contexts.get_mut(&input_context_id) else {
            return;
        };
        let preedit = &mut input_context.preedit;
        let start_char = usize::try_from(chg_first).unwrap_or(0);
        let chg_len = usize::try_from(chg_len).unwrap_or(0);
        let start_byte = char_byte_offset(preedit, start_char);
        let end_byte = start_byte + char_byte_offset(&preedit[start_byte..], chg_len);
        if status.contains(xim::PreeditDrawStatus::NO_STRING) {
            if start_byte < end_byte {
                preedit.replace_range(start_byte..end_byte, "");
            }
        } else {
            preedit.replace_range(start_byte..end_byte, preedit_string);
        }
        let caret = preedit_caret(preedit, caret);
        self.last_callback_event = Some(XimCallbackEvent::XimPreeditEvent(
            input_context.window,
            preedit.clone(),
            caret,
        ));
    }
}

impl<C: Client<XEvent = xproto::KeyPressEvent>> ClientHandler<C> for XimHandler {
    fn handle_connect(&mut self, client: &mut C) -> Result<(), ClientError> {
        client.open("C")
    }

    fn handle_open(&mut self, client: &mut C, input_method_id: u16) -> Result<(), ClientError> {
        self.im_id = input_method_id;
        self.ask(client)
    }

    fn handle_get_im_values(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        let was_connected = std::mem::replace(&mut self.connected, true);
        self.last_callback_event = Some(if was_connected {
            XimCallbackEvent::XimAnswerEvent
        } else {
            XimCallbackEvent::XimReadyEvent
        });
        Ok(())
    }

    fn handle_create_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.last_callback_event = Some(XimCallbackEvent::XimReadyEvent);
        if let Some(unused) = self.add_input_context(input_context_id) {
            client.destroy_ic(input_method_id, unused)?;
        }
        Ok(())
    }

    fn handle_commit(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
        text: &str,
    ) -> Result<(), ClientError> {
        self.apply_commit(input_context_id, text);
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        _input_context_id: u16,
        _flag: xim::ForwardEventFlag,
        xev: C::XEvent,
    ) -> Result<(), ClientError> {
        if let Some(event) = forwarded_key_event(xev) {
            self.last_callback_event = Some(XimCallbackEvent::XimXEvent(event));
        }
        Ok(())
    }

    fn handle_close(&mut self, client: &mut C, _input_method_id: u16) -> Result<(), ClientError> {
        self.reset_connection();
        client.disconnect()
    }

    fn handle_disconnect(&mut self) {
        self.reset_connection();
    }

    fn handle_preedit_start(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.clear_preedit_for_ic(input_context_id);
        Ok(())
    }

    fn handle_preedit_done(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.clear_preedit_for_ic(input_context_id);
        Ok(())
    }

    fn handle_destroy_ic(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.clear_preedit_for_ic(input_context_id);
        Ok(())
    }

    fn handle_reset_ic(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
        _preedit_text: &str,
    ) -> Result<(), ClientError> {
        self.clear_preedit_for_ic(input_context_id);
        Ok(())
    }

    fn handle_preedit_draw(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
        caret: i32,
        chg_first: i32,
        chg_len: i32,
        status: xim::PreeditDrawStatus,
        preedit_string: &str,
        _feedbacks: Vec<xim::Feedback>,
    ) -> Result<(), ClientError> {
        // XIMReverse: 1, XIMPrimary: 8, XIMTertiary: 32: selected text
        // XIMUnderline: 2, XIMSecondary: 16: underlined text
        // XIMHighlight: 4: normal text
        // XIMVisibleToForward: 64, XIMVisibleToBackward: 128, XIMVisibleCenter: 256: text align position
        // XIMPrimary, XIMHighlight, XIMSecondary, XIMTertiary are not specified,
        // but interchangeable as above
        // Currently there's no way to support these.
        self.apply_preedit_draw(
            input_context_id,
            caret,
            chg_first,
            chg_len,
            status,
            preedit_string,
        );
        Ok(())
    }
}

fn char_byte_offset(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte_offset, _)| byte_offset)
}

/// XIM counts the caret in characters, input handlers count in UTF-16 code units.
fn preedit_caret(text: &str, caret: i32) -> Option<Range<usize>> {
    let caret = usize::try_from(caret).ok()?;
    let offset = text.chars().take(caret).map(char::len_utf16).sum();
    Some(offset..offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler_for(input_contexts: &[(xproto::Window, u16)]) -> XimHandler {
        let mut handler = XimHandler::new();
        for &(window, input_context_id) in input_contexts {
            handler.requested_window = Some(window);
            assert_eq!(handler.add_input_context(input_context_id), None);
        }
        handler
    }

    fn assert_preedit_event(
        handler: &mut XimHandler,
        expected_window: xproto::Window,
        expected_text: &str,
        expected_caret: Option<Range<usize>>,
    ) {
        match handler.last_callback_event.take() {
            Some(XimCallbackEvent::XimPreeditEvent(window, text, caret)) => {
                assert_eq!(window, expected_window);
                assert_eq!(text, expected_text);
                assert_eq!(caret, expected_caret);
            }
            _ => panic!("expected XimPreeditEvent"),
        }
    }

    #[test]
    fn each_window_keeps_its_input_context() {
        let mut handler = XimHandler::new();
        handler.window = 11;
        // The server takes no requests before the end of the handshake.
        assert!(!handler.request_input_context());
        handler.connected = true;
        assert!(handler.request_input_context());

        // The focus moves on before the answer, which doesn't name the window.
        handler.window = 22;
        assert!(!handler.request_input_context());
        assert_eq!(handler.add_input_context(1), None);
        assert!(handler.request_input_context());
        assert_eq!(handler.add_input_context(2), None);
        assert_eq!(handler.input_context(11), Some(1));
        assert_eq!(handler.input_context(22), Some(2));

        assert_eq!(handler.remove_window(11), Some(1));
        assert_eq!(handler.input_context(11), None);

        // This window closes before the answer.
        handler.window = 33;
        assert!(handler.request_input_context());
        assert_eq!(handler.remove_window(33), None);
        assert_eq!(handler.add_input_context(3), Some(3));
    }

    #[test]
    fn text_goes_to_the_window_of_its_input_context() {
        let mut handler = handler_for(&[(11, 1), (22, 2)]);
        // The input method ends the composition of the first window after the focus has moved.
        handler.window = 22;
        handler.apply_commit(1, "한");
        assert!(matches!(
            handler.last_callback_event.take(),
            Some(XimCallbackEvent::XimCommitEvent(11, text)) if text == "한"
        ));

        handler.remove_window(11);
        handler.apply_commit(1, "한");
        assert!(handler.last_callback_event.is_none());
    }

    #[test]
    fn preedit_caret_is_converted_from_characters_to_utf16() {
        assert_eq!(preedit_caret("にほん", 1), Some(1..1));
        assert_eq!(preedit_caret("𠮷野", 1), Some(2..2));
        assert_eq!(preedit_caret("ni", 5), Some(2..2));
        assert_eq!(preedit_caret("ni", -1), None);
    }

    #[test]
    fn preedit_draw_preserves_caret_only_no_string_updates_and_utf16_caret() {
        let mut handler = handler_for(&[(42, 1)]);

        handler.apply_preedit_draw(1, 3, 0, 0, xim::PreeditDrawStatus::empty(), "A😀界");
        assert_preedit_event(&mut handler, 42, "A😀界", Some(4..4));

        handler.apply_preedit_draw(1, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 42, "A😀界", Some(3..3));
    }

    #[test]
    fn preedit_draw_applies_partial_replacement_and_deletion() {
        let mut handler = handler_for(&[(7, 1)]);

        handler.apply_preedit_draw(1, 6, 0, 0, xim::PreeditDrawStatus::empty(), "abcdef");
        assert_preedit_event(&mut handler, 7, "abcdef", Some(6..6));

        handler.apply_preedit_draw(1, 4, 2, 2, xim::PreeditDrawStatus::empty(), "XY");
        assert_preedit_event(&mut handler, 7, "abXYef", Some(4..4));

        handler.apply_preedit_draw(1, 1, 1, 3, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 7, "aef", Some(1..1));

        handler.apply_preedit_draw(1, 3, 0, 3, xim::PreeditDrawStatus::empty(), "A😀界");
        assert_preedit_event(&mut handler, 7, "A😀界", Some(4..4));

        handler.apply_preedit_draw(1, 2, 1, 1, xim::PreeditDrawStatus::empty(), "B");
        assert_preedit_event(&mut handler, 7, "AB界", Some(2..2));
    }

    #[test]
    fn preedit_draw_clamps_negative_and_out_of_range_indices() {
        let mut handler = handler_for(&[(9, 1)]);

        handler.apply_preedit_draw(1, -1, -10, -2, xim::PreeditDrawStatus::empty(), "😀");
        assert_preedit_event(&mut handler, 9, "😀", None);

        handler.apply_preedit_draw(1, 100, 100, 100, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 9, "😀", Some(2..2));

        handler.apply_preedit_draw(1, 100, 100, 100, xim::PreeditDrawStatus::empty(), "界");
        assert_preedit_event(&mut handler, 9, "😀界", Some(3..3));

        handler.apply_preedit_draw(1, 1, -5, i32::MAX, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 9, "", Some(0..0));
    }

    #[test]
    fn preedit_draw_scopes_buffer_to_window_and_input_context() {
        let mut handler = handler_for(&[(11, 7), (22, 8)]);

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "abc");
        assert_preedit_event(&mut handler, 11, "abc", Some(3..3));

        handler.apply_preedit_draw(8, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 22, "", Some(0..0));

        handler.apply_preedit_draw(8, 3, 0, 0, xim::PreeditDrawStatus::empty(), "old");
        assert_preedit_event(&mut handler, 22, "old", Some(3..3));

        handler.apply_preedit_draw(7, 4, 3, 0, xim::PreeditDrawStatus::empty(), "d");
        assert_preedit_event(&mut handler, 11, "abcd", Some(4..4));

        // Nor do the last messages about a window that has lost the focus change another one's text.
        handler.apply_commit(8, "old");
        handler.apply_preedit_draw(8, 0, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 22, "", Some(0..0));
        handler.apply_preedit_draw(7, 5, 4, 0, xim::PreeditDrawStatus::empty(), "e");
        assert_preedit_event(&mut handler, 11, "abcde", Some(5..5));
        handler.remove_window(22);
        handler.apply_preedit_draw(7, 1, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "abcde", Some(1..1));
    }

    #[test]
    fn preedit_buffer_clears_on_lifecycle_and_context_resets() {
        let mut handler = handler_for(&[(11, 7)]);
        handler.window = 11;

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "abc");
        assert_preedit_event(&mut handler, 11, "abc", Some(3..3));
        handler.clear_preedit();
        handler.apply_preedit_draw(7, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "", Some(0..0));

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "old");
        handler.clear_preedit();
        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "new");
        assert_preedit_event(&mut handler, 11, "new", Some(3..3));

        handler.clear_preedit_for_ic(1);
        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "new", Some(3..3));

        handler.clear_preedit_for_ic(7);
        handler.apply_preedit_draw(7, 0, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "", Some(0..0));
    }

    type TestXimClient = xim::x11rb::X11rbClient<std::rc::Rc<x11rb::xcb_ffi::XCBConnection>>;

    #[test]
    fn reset_connection_clears_connection_state_and_allows_reconnect() {
        let mut handler = handler_for(&[(11, 7), (22, 8)]);
        handler.connected = true;
        handler.focused_ic = Some(7);
        handler.window = 33;
        handler.client_window = Some(99);
        assert!(handler.request_input_context());
        assert_eq!(handler.requested_window, Some(33));

        handler.reset_connection();

        assert_eq!(handler.input_context(11), None);
        assert_eq!(handler.input_context(22), None);
        assert!(!handler.connected);
        assert_eq!(handler.focused_ic, None);
        assert_eq!(handler.requested_window, None);
        assert!(!handler.request_input_context());
        assert_eq!(handler.window, 33);
        assert_eq!(handler.client_window, Some(99));

        handler.connected = true;
        assert!(handler.request_input_context());
        assert_eq!(handler.requested_window, Some(33));
    }

    #[test]
    fn disconnect_resets_connection_state() {
        let mut handler = handler_for(&[(11, 7), (22, 8)]);
        handler.connected = true;
        handler.focused_ic = Some(7);
        handler.window = 33;
        handler.client_window = Some(99);
        assert!(handler.request_input_context());
        assert_eq!(handler.requested_window, Some(33));

        <XimHandler as ClientHandler<TestXimClient>>::handle_disconnect(&mut handler);

        assert_eq!(handler.input_context(11), None);
        assert_eq!(handler.input_context(22), None);
        assert!(!handler.connected);
        assert_eq!(handler.focused_ic, None);
        assert_eq!(handler.requested_window, None);
        assert!(!handler.request_input_context());
        assert_eq!(handler.window, 33);
        assert_eq!(handler.client_window, Some(99));
    }
}
