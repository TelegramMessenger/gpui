use gpui::{PlatformKeyboardLayout, SharedString};

#[cfg(any(feature = "wayland", feature = "x11"))]
pub(crate) enum ImeInput {
    InsertText(String),
    CommitOnPointerPress(String),
    SetMarkedText(String, Option<std::ops::Range<usize>>),
    UnmarkText,
    DeleteText,
    #[cfg(feature = "wayland")]
    ReplaceSurrounding {
        before: usize,
        after: usize,
        text: String,
    },
}

#[cfg(any(feature = "wayland", feature = "x11"))]
impl ImeInput {
    pub(crate) fn dispatch(self, handler: &mut gpui::PlatformInputHandler) {
        match self {
            Self::InsertText(text) => handler.replace_text_in_range(None, &text),
            Self::CommitOnPointerPress(text) => handler.commit_text_on_pointer_press(&text),
            Self::SetMarkedText(text, selection) => {
                // Without marked text, an empty one would replace the selection.
                if !text.is_empty() || handler.marked_text_range().is_some() {
                    handler.replace_and_mark_text_in_range(None, &text, selection);
                }
            }
            Self::UnmarkText => handler.unmark_text(),
            Self::DeleteText => {
                if let Some(marked) = handler.marked_text_range() {
                    handler.replace_text_in_range(Some(marked), "");
                }
            }
            #[cfg(feature = "wayland")]
            Self::ReplaceSurrounding {
                before,
                after,
                text,
            } => handler.replace_surrounding_text(before, after, &text),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LinuxKeyboardLayout {
    name: SharedString,
}

impl PlatformKeyboardLayout for LinuxKeyboardLayout {
    fn id(&self) -> &str {
        &self.name
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl LinuxKeyboardLayout {
    pub(crate) fn new(name: SharedString) -> Self {
        Self { name }
    }
}

#[cfg(all(test, any(feature = "wayland", feature = "x11")))]
mod tests {
    use super::ImeInput;
    use gpui::{
        App, Bounds, Empty, InputHandler, Pixels, PlatformInputHandler, Point, TestAppContext,
        UTF16Selection, Window,
    };
    use std::{cell::RefCell, ops::Range, rc::Rc};

    /// The text is ASCII, so bytes and UTF-16 units agree.
    #[derive(Clone, Default)]
    struct TextField(Rc<RefCell<State>>);

    #[derive(Default)]
    struct State {
        text: String,
        selected: Range<usize>,
        marked: Option<Range<usize>>,
    }

    impl TextField {
        /// Replaces the marked text, or else the selection, unless there is a range.
        fn replace(&self, range: Option<Range<usize>>, text: &str, mark: bool) {
            let mut state = self.0.borrow_mut();
            let marked = state.marked.take();
            let range = range.or(marked).unwrap_or(state.selected.clone());
            state.text.replace_range(range.clone(), text);
            let end = range.start + text.len();
            state.selected = end..end;
            state.marked = (mark && !text.is_empty()).then_some(range.start..end);
        }
    }

    impl InputHandler for TextField {
        fn selected_text_range(
            &mut self,
            _: bool,
            _: &mut Window,
            _: &mut App,
        ) -> Option<UTF16Selection> {
            Some(UTF16Selection {
                range: self.0.borrow().selected.clone(),
                reversed: false,
            })
        }

        fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
            self.0.borrow().marked.clone()
        }

        fn text_for_range(
            &mut self,
            range: Range<usize>,
            _: &mut Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) -> Option<String> {
            self.0.borrow().text.get(range).map(Into::into)
        }

        fn replace_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: &mut Window,
            _: &mut App,
        ) {
            self.replace(range, text, false);
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            range: Option<Range<usize>>,
            text: &str,
            _: Option<Range<usize>>,
            _: &mut Window,
            _: &mut App,
        ) {
            self.replace(range, text, true);
        }

        fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
            self.0.borrow_mut().marked = None;
        }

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

    #[gpui::test]
    fn an_empty_preedit_removes_the_composition_but_not_the_selection(cx: &mut TestAppContext) {
        let field = TextField::default();
        field.0.borrow_mut().text = "ABCDE".into();
        let mut handler = cx
            .add_window(|_, _| Empty)
            .update(cx, |_, window, cx| {
                PlatformInputHandler::new(window.to_async(cx), Box::new(field.clone()))
            })
            .unwrap();
        let preedit = |text: &str| ImeInput::SetMarkedText(text.into(), None);

        preedit("kana").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "kanaABCDE");
        preedit("").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "ABCDE");

        // Shift-click after the text while composing. The press ends the composition and the
        // click selects text before the input method clears its preedit.
        preedit("kana").dispatch(&mut handler);
        ImeInput::UnmarkText.dispatch(&mut handler);
        field.0.borrow_mut().selected = 4..9;
        preedit("").dispatch(&mut handler);
        assert_eq!(field.0.borrow().text, "kanaABCDE");
        assert_eq!(field.0.borrow().selected, 4..9);
    }
}
