//! The text that an input method composes in a window.
use crate::linux::ImeInput;

#[derive(Default)]
pub(super) struct ComposedText {
    shown: String,
    /// The text of a composition that has ended without the input method. IBus and fcitx 4 still
    /// send that text when they are reset.
    kept: Option<String>,
}

impl ComposedText {
    /// Call this for everything that the window gets from the input method. Returns whether the
    /// window already has the text.
    pub(super) fn is_copy(&mut self, input: &ImeInput) -> bool {
        match input {
            ImeInput::SetMarkedText(text, _) => {
                self.shown.clone_from(text);
                if !text.is_empty() {
                    self.kept = None;
                }
            }
            ImeInput::UnmarkText => self.keep(),
            ImeInput::InsertText(text) => {
                self.shown.clear();
                return self.kept.take().as_ref() == Some(text);
            }
            _ => self.shown.clear(),
        }
        false
    }

    /// Call this when a composition ends without the input method, because its text stays in the
    /// window or the app has replaced it.
    pub(super) fn keep(&mut self) {
        let text = std::mem::take(&mut self.shown);
        self.kept = Some(text).filter(|text| !text.is_empty());
    }
}
