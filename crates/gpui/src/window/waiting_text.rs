use crate::{
    App, Bounds, InputHandler, Pixels, PlatformInputHandler, Point, UTF16Selection, Window,
};
use std::{cell::RefCell, ops::Range, rc::Rc};

impl Window {
    /// Ends a pending multi-key binding as its timeout does and returns the
    /// characters to type. The platform must hold the input handler.
    pub(crate) fn take_waiting_text(&mut self, cx: &mut App) -> String {
        let pending = self.pending_input.as_ref();
        if pending.is_none_or(|pending| pending.timeout.is_none()) {
            return String::new();
        }
        let text = Rc::<RefCell<String>>::default();
        let mut handler =
            PlatformInputHandler::new(self.to_async(cx), Box::new(WaitingText(text.clone())));
        if let Some(focus) = self.focus {
            handler = handler.with_focus(focus);
        }
        self.platform_window.set_input_handler(handler);
        self.flush_pending_input(cx);
        self.platform_window.take_input_handler();
        text.take()
    }
}

/// Collects typed characters while the platform holds the window's input handler.
struct WaitingText(Rc<RefCell<String>>);

impl InputHandler for WaitingText {
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        self.0.borrow_mut().push_str(text);
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}
