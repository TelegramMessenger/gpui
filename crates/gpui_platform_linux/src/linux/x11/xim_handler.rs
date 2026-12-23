use std::{default::Default, ops::Range};

use x11rb::protocol::{Event, xproto};
use xim::{AHashMap, AttributeName, Client, ClientError, ClientHandler, InputStyle};

pub(crate) enum XimCallbackEvent {
    XimXEvent(x11rb::protocol::Event),
    XimPreeditEvent(xproto::Window, String, Option<Range<usize>>),
    XimCommitEvent(xproto::Window, String),
}

pub(crate) struct XimHandler {
    pub(super) im_id: u16,
    pub(super) ic_id: u16,
    pub(super) connected: bool,
    pub(super) window: xproto::Window,
    pub(super) last_callback_event: Option<XimCallbackEvent>,
    preedit: String,
    /// The text of a composition that a click has ended, with its input context. The window keeps
    /// it, and the server may still send it.
    kept_preedit: Option<(u16, String)>,
    preedit_context: Option<(xproto::Window, u16)>,
}

impl XimHandler {
    pub(crate) fn new() -> Self {
        Self {
            im_id: Default::default(),
            ic_id: Default::default(),
            connected: false,
            window: Default::default(),
            last_callback_event: None,
            preedit: String::new(),
            kept_preedit: None,
            preedit_context: None,
        }
    }

    /// Switches to a new input context and returns the one the server can destroy.
    fn replace_input_context(&mut self, input_context_id: u16) -> Option<u16> {
        self.clear_preedit();
        let had_context = std::mem::replace(&mut self.connected, true);
        let previous = std::mem::replace(&mut self.ic_id, input_context_id);
        had_context.then_some(previous)
    }

    /// Call this when a click in the window ends its composition and leaves the text there.
    pub(super) fn keep_preedit(&mut self, window: xproto::Window) {
        if let Some((shown, ic_id)) = self.preedit_context
            && shown == window
        {
            self.kept_preedit = Some((ic_id, std::mem::take(&mut self.preedit)));
        }
    }

    fn take_kept_preedit(&mut self, input_context_id: u16) -> Option<String> {
        let kept = self
            .kept_preedit
            .take_if(|(ic_id, _)| *ic_id == input_context_id);
        kept.map(|(_, text)| text)
    }

    pub(super) fn clear_preedit(&mut self) {
        self.preedit.clear();
        self.preedit_context = None;
    }

    fn clear_preedit_for_ic(&mut self, input_context_id: u16) {
        if !self.connected
            || self.ic_id == input_context_id
            || self
                .preedit_context
                .is_some_and(|(_, ic_id)| ic_id == input_context_id)
        {
            self.clear_preedit();
        }
    }

    fn apply_commit(&mut self, input_context_id: u16, text: &str) {
        self.clear_preedit();
        if self.take_kept_preedit(input_context_id).as_deref() != Some(text) {
            self.last_callback_event = Some(XimCallbackEvent::XimCommitEvent(
                self.window,
                String::from(text),
            ));
        }
    }

    fn start_preedit(&mut self, input_context_id: u16) {
        self.clear_preedit();
        self.take_kept_preedit(input_context_id);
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
        let context = (self.window, input_context_id);
        if !preedit_string.is_empty() {
            self.take_kept_preedit(input_context_id);
        }
        if self.preedit_context != Some(context) {
            self.preedit.clear();
            self.preedit_context = Some(context);
        }
        let start_char = usize::try_from(chg_first).unwrap_or(0);
        let chg_len = usize::try_from(chg_len).unwrap_or(0);
        let start_byte = char_byte_offset(&self.preedit, start_char);
        let end_byte = start_byte + char_byte_offset(&self.preedit[start_byte..], chg_len);
        if status.contains(xim::PreeditDrawStatus::NO_STRING) {
            if start_byte < end_byte {
                self.preedit.replace_range(start_byte..end_byte, "");
            }
        } else {
            self.preedit
                .replace_range(start_byte..end_byte, preedit_string);
        }
        let caret = preedit_caret(&self.preedit, caret);
        self.last_callback_event = Some(XimCallbackEvent::XimPreeditEvent(
            self.window,
            self.preedit.clone(),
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

        client.get_im_values(input_method_id, &[AttributeName::QueryInputStyle])
    }

    fn handle_get_im_values(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        _attributes: AHashMap<AttributeName, Vec<u8>>,
    ) -> Result<(), ClientError> {
        let ic_attributes = client
            .build_ic_attributes()
            .push(AttributeName::InputStyle, InputStyle::PREEDIT_CALLBACKS)
            .push(AttributeName::ClientWindow, self.window)
            .push(AttributeName::FocusWindow, self.window)
            .build();
        client.create_ic(input_method_id, ic_attributes)
    }

    fn handle_create_ic(
        &mut self,
        client: &mut C,
        input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        if let Some(previous) = self.replace_input_context(input_context_id) {
            client.destroy_ic(input_method_id, previous)?;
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
        match xev.response_type {
            x11rb::protocol::xproto::KEY_PRESS_EVENT => {
                self.last_callback_event = Some(XimCallbackEvent::XimXEvent(Event::KeyPress(xev)));
            }
            x11rb::protocol::xproto::KEY_RELEASE_EVENT => {
                self.last_callback_event =
                    Some(XimCallbackEvent::XimXEvent(Event::KeyRelease(xev)));
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_close(&mut self, client: &mut C, _input_method_id: u16) -> Result<(), ClientError> {
        self.clear_preedit();
        client.disconnect()
    }

    fn handle_disconnect(&mut self) {
        self.clear_preedit();
    }

    fn handle_preedit_start(
        &mut self,
        _client: &mut C,
        _input_method_id: u16,
        input_context_id: u16,
    ) -> Result<(), ClientError> {
        self.start_preedit(input_context_id);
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
    fn a_new_input_context_releases_the_previous_one() {
        let mut handler = XimHandler::new();
        assert_eq!(handler.replace_input_context(1), None);
        assert_eq!(handler.replace_input_context(2), Some(1));
        assert_eq!(handler.replace_input_context(3), Some(2));
        assert_eq!(handler.ic_id, 3);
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
        let mut handler = XimHandler::new();
        handler.window = 42;

        handler.apply_preedit_draw(1, 3, 0, 0, xim::PreeditDrawStatus::empty(), "A😀界");
        assert_preedit_event(&mut handler, 42, "A😀界", Some(4..4));

        handler.apply_preedit_draw(1, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 42, "A😀界", Some(3..3));
    }

    #[test]
    fn preedit_draw_applies_partial_replacement_and_deletion() {
        let mut handler = XimHandler::new();
        handler.window = 7;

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
        let mut handler = XimHandler::new();
        handler.window = 9;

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
        let mut handler = XimHandler::new();
        handler.window = 11;

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "abc");
        assert_preedit_event(&mut handler, 11, "abc", Some(3..3));

        handler.window = 22;
        handler.apply_preedit_draw(7, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 22, "", Some(0..0));

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "old");
        assert_preedit_event(&mut handler, 22, "old", Some(3..3));

        handler.apply_preedit_draw(8, 1, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 22, "", Some(0..0));
    }

    #[test]
    fn a_click_during_a_composition_does_not_double_its_text() {
        let mut handler = XimHandler::new();
        handler.window = 11;
        let compose = |handler: &mut XimHandler| {
            handler.apply_preedit_draw(1, 1, 0, 0, xim::PreeditDrawStatus::empty(), "한");
        };
        let commit = |handler: &mut XimHandler, input_context_id, text| {
            handler.last_callback_event = None;
            handler.apply_commit(input_context_id, text);
            handler.last_callback_event.is_some()
        };

        compose(&mut handler);
        handler.keep_preedit(11);
        handler.apply_preedit_draw(1, 0, 0, 1, xim::PreeditDrawStatus::NO_STRING, "");
        assert!(!commit(&mut handler, 1, "한"));
        assert!(commit(&mut handler, 1, "한"));

        // This server drops the text, and the user composes the same again.
        compose(&mut handler);
        handler.keep_preedit(11);
        compose(&mut handler);
        assert!(commit(&mut handler, 1, "한"));

        // This one starts a composition and then commits without showing it.
        compose(&mut handler);
        handler.keep_preedit(11);
        handler.start_preedit(1);
        assert!(commit(&mut handler, 1, "한"));

        // The same text in another input context isn't a copy.
        compose(&mut handler);
        handler.keep_preedit(11);
        assert!(commit(&mut handler, 2, "한"));
        assert!(!commit(&mut handler, 1, "한"));

        // Neither is another text.
        compose(&mut handler);
        handler.keep_preedit(11);
        assert!(commit(&mut handler, 1, "글"));

        // A click in a menu leaves the composition of the window below alone.
        compose(&mut handler);
        handler.keep_preedit(22);
        assert!(commit(&mut handler, 1, "한"));
    }

    #[test]
    fn preedit_buffer_clears_on_lifecycle_and_context_resets() {
        let mut handler = XimHandler::new();
        handler.window = 11;

        handler.apply_preedit_draw(7, 3, 0, 0, xim::PreeditDrawStatus::empty(), "abc");
        assert_preedit_event(&mut handler, 11, "abc", Some(3..3));
        handler.clear_preedit();
        handler.apply_preedit_draw(7, 2, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "", Some(0..0));

        handler.apply_preedit_draw(1, 3, 0, 0, xim::PreeditDrawStatus::empty(), "old");
        handler.clear_preedit();
        handler.apply_preedit_draw(1, 3, 0, 0, xim::PreeditDrawStatus::empty(), "new");
        assert_preedit_event(&mut handler, 11, "new", Some(3..3));

        assert_eq!(handler.replace_input_context(1), None);
        handler.apply_preedit_draw(1, 3, 0, 0, xim::PreeditDrawStatus::empty(), "ic1");
        assert_eq!(handler.replace_input_context(2), Some(1));
        handler.apply_preedit_draw(2, 3, 0, 0, xim::PreeditDrawStatus::empty(), "ic2");
        assert_preedit_event(&mut handler, 11, "ic2", Some(3..3));

        handler.clear_preedit_for_ic(1);
        handler.apply_preedit_draw(2, 3, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "ic2", Some(3..3));

        handler.clear_preedit_for_ic(2);
        handler.apply_preedit_draw(2, 0, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "", Some(0..0));

        handler.apply_preedit_draw(9, 3, 0, 0, xim::PreeditDrawStatus::empty(), "ic9");
        handler.clear_preedit_for_ic(9);
        handler.apply_preedit_draw(9, 0, 0, 0, xim::PreeditDrawStatus::NO_STRING, "");
        assert_preedit_event(&mut handler, 11, "", Some(0..0));
    }
}
