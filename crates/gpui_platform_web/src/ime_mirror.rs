//! The hidden `<textarea>` that connects browser IMEs to GPUI.
//!
//! IMEs (software keyboards, composition engines) decide what backspace,
//! autocorrect, and suggestions mean by inspecting the focused editable
//! element's value and selection. This module owns that element and keeps a
//! window of the document's text mirrored into it, so IME edits arrive as
//! interpretable events instead of operations against an empty field.
//!
//! The element's value and selection are only ever written by [`sync`],
//! reached through [`ImeMirror::schedule_sync`]: every write is observed by
//! the IME and makes the browser restart the IME's input connection, so
//! writes must be coalesced to at most one per browser event-loop turn,
//! landing only after the current gesture's events have all dispatched.
//! Keeping the element and its write path private to this module makes that
//! discipline a compile-time guarantee rather than a convention.

#[cfg(target_family = "wasm")]
use std::cell::{Cell, RefCell};
use std::ops::Range;
#[cfg(target_family = "wasm")]
use std::rc::Rc;

#[cfg(target_family = "wasm")]
use gpui::{
    Autocapitalize, Bounds, Pixels, PlatformInputHandler, Point, TextInputAction,
    TextInputConfiguration, px, size,
};
#[cfg(target_family = "wasm")]
use wasm_bindgen::JsCast;

#[cfg(target_family = "wasm")]
use crate::window::WebWindowInner;

/// UTF-16 code units of document text mirrored on each side of the
/// selection.
///
/// There is no demand-driven protocol to size this against: an IME's
/// context requests (e.g. Android's `getTextBeforeCursor`) are answered by
/// the browser from the element's current state, invisibly to the page, so
/// the window must be provisioned ahead of time. The lower bound is what
/// IMEs actually read — sentence-scale context, on the order of a hundred
/// units. The upper bound is that the window size is a per-keystroke cost,
/// not a one-time cost: every imported edit diffs the element's full value
/// against the stored mirror, and every rebuild writes the full window into
/// the element and re-snapshots it across the browser–IME boundary, all on
/// the main thread between frames. An IME that would read further than the
/// window simply sees text truncated at the window's edge — the same thing
/// it sees near the start of any short field — so oversizing buys nothing.
#[cfg(target_family = "wasm")]
const CONTEXT_CHARS: usize = 512;

/// The element is left alone until the selection gets this close to the
/// mirrored window's edge (unless it desynchronizes outright). Must exceed
/// the span an IME plausibly reads or edits around the caret within a
/// single gesture (a long word plus autocorrect lookback); beyond that,
/// recentering lazily is strictly better, because every recenter is an
/// element write and therefore an IME restart.
#[cfg(target_family = "wasm")]
const MIN_EDGE_CHARS: usize = 64;

/// The hidden `<textarea>` IMEs edit, plus the bookkeeping that relates it
/// to the document.
///
/// The element and every value/selection write on it are private to this
/// module; other code interacts through read accessors, focus and
/// virtual-keyboard control, and [`ImeMirror::schedule_sync`].
#[cfg(target_family = "wasm")]
pub(crate) struct ImeMirror {
    element: web_sys::HtmlTextAreaElement,
    /// The mirror text most recently synced to (or observed in) the hidden
    /// element. `input` events diff the element's new value against this to
    /// recover what edit the IME performed.
    text: RefCell<String>,
    /// The element's selection (in element-local UTF-16 offsets) as of the
    /// last sync or imported edit. Gives IME edits their position relative
    /// to the caret; deliberately element-local, never document
    /// coordinates, which go stale in a collaborative document.
    selection: Cell<(u32, u32)>,
    /// Document offset where the mirror window starts — as a *hint only*.
    /// It is never trusted for edits: every use first re-verifies the
    /// stored window text against the document at this alignment, so a
    /// stale hint costs a window rebuild instead of a misplaced edit.
    window_hint: Cell<usize>,
    /// Whether a coalesced sync is already scheduled for the next task.
    /// Multiple sync requests within one gesture must collapse into a
    /// single element write after the gesture: keyboards sample the field
    /// between writes, and a mid-gesture barrage desynchronizes their word
    /// model.
    sync_scheduled: Cell<bool>,
    /// Whether the `selectionchange` import saw an element selection move
    /// it could not apply (the app selection changed underneath). Sync
    /// normally defers to a pending import when the element's live
    /// selection has moved; a rejected import means no import is coming,
    /// so the next sync must reassert the app's state instead of waiting.
    selection_import_rejected: Cell<bool>,
}

#[cfg(target_family = "wasm")]
impl ImeMirror {
    pub(crate) fn new(
        document: &web_sys::Document,
        body: &web_sys::HtmlElement,
        touch_input: bool,
    ) -> anyhow::Result<Self> {
        // A textarea rather than an input: single-line inputs silently strip
        // newlines from assigned values, which would make the mirror text
        // disagree with what was written into it.
        let element: web_sys::HtmlTextAreaElement = document
            .create_element("textarea")
            .map_err(|e| anyhow::anyhow!("Failed to create textarea element: {e:?}"))?
            .dyn_into()
            .map_err(|e| anyhow::anyhow!("Created element is not a textarea: {e:?}"))?;
        let style = element.style();
        style.set_property("position", "fixed").ok();
        style.set_property("top", "0").ok();
        style.set_property("left", "0").ok();
        style.set_property("width", "1px").ok();
        style.set_property("height", "1px").ok();
        style.set_property("opacity", "0").ok();
        // Android Chrome zooms the visual viewport onto a focused text input
        // whose font is smaller than 16px; with page zoom disabled the user
        // can never zoom back out, so keep the hidden IME input at 16px.
        style.set_property("font-size", "16px").ok();
        // A desktop input method shows its candidates at the element's caret, so the element
        // follows the app's caret during a composition. It must not wrap the composition onto
        // several lines there, nor take clicks or make room for scrollbars.
        if !touch_input {
            element
                .set_attribute("wrap", "off")
                .map_err(|error| anyhow::anyhow!("Failed to configure wrapping: {error:?}"))?;
            style.set_property("overflow", "hidden").ok();
            style.set_property("pointer-events", "none").ok();
        }
        body.append_child(&element)
            .map_err(|e| anyhow::anyhow!("Failed to append input to body: {e:?}"))?;
        Self::focus_element(&element);
        // The element must stay focused to receive hardware-key and IME
        // events, but on touch-first devices a focused *editable* element
        // invites the browser to summon the virtual keyboard on the next
        // user gesture — including a scroll. Suppress the virtual keyboard
        // until an editable tap, without disabling hardware IME composition.
        if touch_input {
            element
                .set_attribute("inputmode", "none")
                .map_err(|error| anyhow::anyhow!("Failed to configure input mode: {error:?}"))?;
        }

        let this = Self {
            element,
            text: RefCell::new(String::new()),
            selection: Cell::new((0, 0)),
            window_hint: Cell::new(0),
            sync_scheduled: Cell::new(false),
            selection_import_rejected: Cell::new(false),
        };
        // Until an input handler asks otherwise, the element is an IME
        // conduit, not a form field: browser-side text assistance would
        // mutate it behind the app's back.
        this.apply_configuration(&TextInputConfiguration::default());
        Ok(this)
    }

    /// Maps a [`TextInputConfiguration`] onto the element's text-assistance
    /// attributes. Callers must only invoke this on actual configuration
    /// changes (GPUI diffs before forwarding): mutating the focused element
    /// can restart the IME's input connection.
    pub(crate) fn apply_configuration(&self, configuration: &TextInputConfiguration) {
        let element: &web_sys::Element = self.element.as_ref();
        self.element.set_spellcheck(configuration.suggestions);
        let on_off = |enabled: bool| if enabled { "on" } else { "off" };
        element
            .set_attribute("autocomplete", on_off(configuration.suggestions))
            .ok();
        element
            .set_attribute("autocorrect", on_off(configuration.autocorrect))
            .ok();
        element
            .set_attribute(
                "autocapitalize",
                match configuration.autocapitalize {
                    Autocapitalize::None => "off",
                    Autocapitalize::Words => "words",
                    Autocapitalize::Sentences => "sentences",
                    Autocapitalize::Characters => "characters",
                },
            )
            .ok();
        let enter_key_hint = match configuration.input_action {
            TextInputAction::Unspecified => None,
            TextInputAction::Enter => Some("enter"),
            TextInputAction::Done => Some("done"),
            TextInputAction::Go => Some("go"),
            TextInputAction::Next => Some("next"),
            TextInputAction::Previous => Some("previous"),
            TextInputAction::Search => Some("search"),
            TextInputAction::Send => Some("send"),
        };
        match enter_key_hint {
            Some(hint) => element.set_attribute("enterkeyhint", hint).ok(),
            None => element.remove_attribute("enterkeyhint").ok(),
        };
    }

    pub(crate) fn event_target(&self) -> &web_sys::EventTarget {
        self.element.as_ref()
    }

    pub(crate) fn focus(&self) {
        Self::focus_element(&self.element);
    }

    fn focus_element(element: &web_sys::HtmlTextAreaElement) {
        // The hidden mirror is not a scroll target: revealing its caret can
        // pan Android Chrome's visual viewport when the keyboard opens.
        let options = web_sys::FocusOptions::new();
        options.set_prevent_scroll(true);
        if let Err(error) = element.focus_with_options(&options) {
            log::warn!("Failed to focus IME mirror: {error:?}");
        }
    }

    pub(crate) fn is_focused(&self) -> bool {
        let element: &web_sys::Element = self.element.as_ref();
        web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| &active == element)
    }

    pub(crate) fn blur(&self) {
        self.element.blur().ok();
    }

    /// Moves the element to `bounds` in the page's viewport.
    pub(crate) fn place(&self, bounds: Bounds<Pixels>) {
        let style = self.element.style();
        for (property, value) in [
            ("left", bounds.origin.x),
            ("top", bounds.origin.y),
            ("height", bounds.size.height),
        ] {
            style
                .set_property(property, &format!("{}px", f32::from(value)))
                .ok();
        }
    }

    /// Returns the element to the corner of the page.
    pub(crate) fn reset_placement(&self) {
        self.place(Bounds::new(Point::default(), size(px(1.), px(1.))));
    }

    pub(crate) fn virtual_keyboard_enabled(&self) -> bool {
        self.element.get_attribute("inputmode").as_deref() != Some("none")
    }

    pub(crate) fn set_read_only(&self, read_only: bool) {
        self.element.set_read_only(read_only);
    }

    pub(crate) fn set_virtual_keyboard_enabled(&self, enabled: bool) {
        if let Err(error) = self
            .element
            .set_attribute("inputmode", if enabled { "text" } else { "none" })
        {
            log::warn!("Failed to configure input mode: {error:?}");
        }
    }

    pub(crate) fn remove(&self) {
        let element: &web_sys::Element = self.element.as_ref();
        element.remove();
    }

    pub(crate) fn value(&self) -> String {
        self.element.value()
    }

    pub(crate) fn selection_start(&self) -> Option<u32> {
        self.element.selection_start().ok().flatten()
    }

    pub(crate) fn element_selection_end(&self) -> Option<u32> {
        self.element.selection_end().ok().flatten()
    }

    pub(crate) fn stored_text(&self) -> String {
        self.text.borrow().clone()
    }

    pub(crate) fn stored_selection(&self) -> (u32, u32) {
        self.selection.get()
    }

    /// The app's text that a new composition replaces, if that is not the app's selection.
    ///
    /// An input method can compose over text that is already there: a software keyboard takes
    /// the word at the caret, and a Japanese one converts committed text again. The browser
    /// selects that text in the element before it reports the first update.
    pub(crate) fn composition_target(
        &self,
        handler: &mut PlatformInputHandler,
    ) -> Option<Range<usize>> {
        let text = self.text.borrow();
        let element_selection = (self.selection_start()?, self.element_selection_end()?);
        if element_selection == self.selection.get() || *text != self.element.value() {
            return None;
        }
        let app_selection = handler.selected_text_range(false)?.range;
        app_range_of_element_selection(
            &text,
            element_selection.0 as usize..element_selection.1 as usize,
            self.selection.get().0 as usize,
            app_selection.start,
            |range| handler.text_for_range(range, &mut None),
        )
    }

    /// Adopts the element's current value and selection as the mirror
    /// baseline without writing to the element. Used when the browser
    /// itself applied an edit (an imported IME edit, a composition commit):
    /// the element is already what the IME expects, and echoing a write
    /// back would restart the IME mid-gesture.
    pub(crate) fn adopt_element_state(&self) {
        *self.text.borrow_mut() = self.element.value();
        let selection_start = self.selection_start().unwrap_or(0);
        let selection_end = self
            .element
            .selection_end()
            .ok()
            .flatten()
            .unwrap_or(selection_start);
        self.selection.set((selection_start, selection_end));
    }

    /// Records that an element selection move could not be imported, so
    /// the next sync reasserts the app's state rather than deferring to an
    /// import that is no longer coming.
    pub(crate) fn reject_selection_import(&self) {
        self.selection_import_rejected.set(true);
    }

    /// Schedules a coalesced sync of the mirror for the next task.
    ///
    /// Event handlers must not write to the mirror element mid-gesture:
    /// every write (value, selection) is observed by the IME, and a
    /// sequence of writes inside one gesture desynchronizes its model of
    /// the field (every native-behaving reference — a plain textarea —
    /// performs at most one such change per gesture). Deferring to a
    /// zero-delay timeout coalesces all sync requests from one gesture into
    /// a single write that lands after the browser has finished processing
    /// the gesture's events.
    ///
    /// `sync` is deliberately nested here so that scheduling is the only
    /// way to reach it: a direct synchronous call would reintroduce the
    /// mid-gesture writes this indirection exists to prevent.
    pub(crate) fn schedule_sync(window: &Rc<WebWindowInner>) {
        if window.ime_mirror.sync_scheduled.replace(true) {
            return;
        }
        let closure = wasm_bindgen::closure::Closure::once_into_js({
            let window = Rc::clone(window);
            move || {
                window.ime_mirror.sync_scheduled.set(false);
                sync(&window);
            }
        });
        window
            .browser_window
            .set_timeout_with_callback(closure.unchecked_ref())
            .ok();

        /// Mirrors the text surrounding the selection into the hidden
        /// element.
        ///
        /// With an empty element, Gboard deletes against its private buffer
        /// (the keypress reaches the page only as an `"Unidentified"`
        /// placeholder) and its suggestion strip has no context. Mirroring
        /// a window of real text makes those operations arrive as
        /// interpretable `beforeinput` events.
        ///
        /// All offsets are UTF-16 code units on both sides: GPUI's
        /// input-handler protocol and JavaScript string indexing agree by
        /// construction.
        ///
        /// Writing to the element is a last resort: any rewrite of its
        /// value or selection makes the browser restart the IME's input
        /// connection, which resets the keyboard's state — fatal in the
        /// middle of a keyboard's multi-step edit sequence (suggestion
        /// picks arrive as delete-then-insert pairs). After an imported
        /// edit, the element already *is* a faithful — if off-center —
        /// window of the document, so this first verifies the element
        /// against the document at its current alignment and skips every
        /// write while that holds. The window is rebuilt only when the app
        /// changed independently (caret moved by tap or keybinding, remote
        /// edit inside the window) or the selection drifted too close to
        /// the window's edge to give the IME context.
        fn sync(window: &WebWindowInner) {
            if window.is_composing.get() {
                return;
            }
            let mirror = &window.ime_mirror;
            // A live element selection that differs from the stored baseline
            // while the value still matches is an IME-driven selection move
            // whose `selectionchange` import hasn't dispatched yet (the event
            // is asynchronous, and this sync may run first). The element owns
            // the selection until that import runs: writing now would clobber
            // an in-progress gesture, e.g. Android's slide-on-backspace
            // growing its selection. The import reconciles the two sides and
            // schedules a fresh sync when it cannot adopt the move.
            if !mirror.selection_import_rejected.replace(false)
                && *mirror.text.borrow() == mirror.element.value()
            {
                let live_start = mirror.selection_start().unwrap_or(0);
                let live_end = mirror.element_selection_end().unwrap_or(live_start);
                if (live_start, live_end) != mirror.selection.get() {
                    return;
                }
            }
            let selection = window
                .with_input_handler(|handler| handler.selected_text_range(false))
                .flatten();
            let Some(selection) = selection else {
                // The element can hold text that was typed while nothing took it.
                if !mirror.element.value().is_empty() {
                    mirror.element.set_value("");
                }
                mirror.text.borrow_mut().clear();
                mirror.selection.set((0, 0));
                return;
            };
            // The mirrored window never crosses the handler's editable
            // range: everything in the element is reachable by multi-step
            // IME edit gestures (word deletion, autocorrect rewrites), so
            // text outside the range must not be mirrored at all. The IME
            // sees the range's edges as the field's edges.
            let editable_range = window
                .with_input_handler(|handler| handler.text_input_editable_range())
                .flatten();

            if is_consistent(
                window,
                &selection.range,
                editable_range.as_ref(),
                MIN_EDGE_CHARS,
            ) {
                return;
            }

            // A caret move within the existing window (a tap into nearby
            // text) must update only the element's selection, like a native
            // tap in a plain textarea. Rewriting the value restarts the IME
            // connection, which desynchronizes the keyboard's word model
            // right when it is about to act on the tapped word.
            if move_selection_within_window(
                window,
                &selection.range,
                editable_range.as_ref(),
                MIN_EDGE_CHARS,
            ) {
                return;
            }

            let mut window_range = selection.range.start.saturating_sub(CONTEXT_CHARS)
                ..selection.range.end + CONTEXT_CHARS;
            if let Some(editable_range) = &editable_range {
                window_range.start = window_range.start.max(editable_range.start);
                window_range.end = window_range
                    .end
                    .min(editable_range.end)
                    .max(window_range.start);
            }
            let mut adjusted = None;
            let text = window
                .with_input_handler(|handler| {
                    handler.text_for_range(window_range.clone(), &mut adjusted)
                })
                .flatten()
                .unwrap_or_default();
            let window_start = adjusted.unwrap_or(window_range).start;

            if *mirror.text.borrow() != text || mirror.element.value() != text {
                mirror.element.set_value(&text);
                *mirror.text.borrow_mut() = text;
            }

            mirror.window_hint.set(window_start);
            let selection_start = selection.range.start.saturating_sub(window_start) as u32;
            let selection_end = selection.range.end.saturating_sub(window_start) as u32;
            if mirror.element.selection_start().ok().flatten() != Some(selection_start)
                || mirror.element.selection_end().ok().flatten() != Some(selection_end)
            {
                mirror
                    .element
                    .set_selection_range(selection_start, selection_end)
                    .ok();
            }
            // Read the selection back rather than trusting the computed
            // values: the browser clamps out-of-bounds positions, and a
            // stored selection the element doesn't actually have would
            // corrupt the next diff.
            let actual_start = mirror.element.selection_start().ok().flatten();
            let actual_end = mirror.element.selection_end().ok().flatten();
            mirror.selection.set((
                actual_start.unwrap_or(selection_start),
                actual_end.unwrap_or(selection_end),
            ));
        }
    }
}

/// Attempts to represent a changed app selection as a pure element
/// selection move within the existing mirror window.
///
/// The stored window-start hint is re-verified textually against the
/// document before use, so a stale hint (remote edit, any drift) fails
/// verification and falls through to a full window rebuild rather than
/// mispositioning the selection.
#[cfg(target_family = "wasm")]
fn move_selection_within_window(
    window: &WebWindowInner,
    app_selection: &std::ops::Range<usize>,
    editable_range: Option<&std::ops::Range<usize>>,
    min_edge: usize,
) -> bool {
    let mirror = &window.ime_mirror;
    let stored_text = mirror.text.borrow().clone();
    if stored_text.is_empty() || mirror.element.value() != stored_text {
        return false;
    }
    let Some((selection_start, selection_end)) = selection_within_window(
        &stored_text,
        mirror.window_hint.get(),
        app_selection,
        editable_range,
        min_edge,
        |range, adjusted| {
            window
                .with_input_handler(|handler| handler.text_for_range(range, adjusted))
                .flatten()
        },
    ) else {
        return false;
    };

    mirror
        .element
        .set_selection_range(selection_start, selection_end)
        .ok();
    let actual_start = mirror.element.selection_start().ok().flatten();
    let actual_end = mirror.element.selection_end().ok().flatten();
    if actual_start != Some(selection_start) || actual_end != Some(selection_end) {
        return false;
    }
    mirror.selection.set((selection_start, selection_end));
    true
}

/// Whether the hidden element, at its current window alignment, is still
/// an accurate mirror of the document around the app selection with
/// enough context on both sides. When this holds, a sync must not touch
/// the element (see [`sync`] on why writes are harmful).
#[cfg(target_family = "wasm")]
fn is_consistent(
    window: &WebWindowInner,
    app_selection: &std::ops::Range<usize>,
    editable_range: Option<&std::ops::Range<usize>>,
    min_edge: usize,
) -> bool {
    let mirror = &window.ime_mirror;
    let (element_selection_start, element_selection_end) = mirror.selection.get();
    let stored_text = mirror.text.borrow().clone();
    if stored_text.is_empty() || mirror.element.value() != stored_text {
        return false;
    }
    // The element's real selection must match what we believe it is.
    if mirror.element.selection_start().ok().flatten() != Some(element_selection_start)
        || mirror.element.selection_end().ok().flatten() != Some(element_selection_end)
    {
        return false;
    }
    window_is_consistent(
        &stored_text,
        (
            element_selection_start as usize,
            element_selection_end as usize,
        ),
        app_selection,
        editable_range,
        min_edge,
        |range, adjusted| {
            window
                .with_input_handler(|handler| handler.text_for_range(range, adjusted))
                .flatten()
        },
    )
}

/// Where the text that is selected in the element is in the app.
///
/// `stored_start` and `app_start` are the start of the app's selection in the window and in the
/// app. The app may have changed since the window was synced, so its text must be the same.
fn app_range_of_element_selection(
    stored_text: &str,
    element_selection: Range<usize>,
    stored_start: usize,
    app_start: usize,
    text_for_range: impl FnOnce(Range<usize>) -> Option<String>,
) -> Option<Range<usize>> {
    let window_start = app_start.checked_sub(stored_start)?;
    let range = window_start + element_selection.start..window_start + element_selection.end;
    let selected_text = stored_text
        .encode_utf16()
        .skip(element_selection.start)
        .take(element_selection.len());
    text_for_range(range.clone())?
        .encode_utf16()
        .eq(selected_text)
        .then_some(range)
}

fn selection_within_window(
    stored_text: &str,
    window_start: usize,
    app_selection: &Range<usize>,
    editable_range: Option<&Range<usize>>,
    min_edge: usize,
    text_for_range: impl FnMut(Range<usize>, &mut Option<Range<usize>>) -> Option<String>,
) -> Option<(u32, u32)> {
    let selection_start = app_selection.start.checked_sub(window_start)?;
    let selection_end = app_selection.end.checked_sub(window_start)?;
    if selection_end < selection_start {
        return None;
    }
    let selection = (
        u32::try_from(selection_start).ok()?,
        u32::try_from(selection_end).ok()?,
    );
    verify_mirror_window(
        stored_text,
        window_start,
        selection_start..selection_end,
        editable_range,
        min_edge,
        text_for_range,
    )
    .then_some(selection)
}

fn window_is_consistent(
    stored_text: &str,
    element_selection: (usize, usize),
    app_selection: &Range<usize>,
    editable_range: Option<&Range<usize>>,
    min_edge: usize,
    text_for_range: impl FnMut(Range<usize>, &mut Option<Range<usize>>) -> Option<String>,
) -> bool {
    let (selection_start, selection_end) = element_selection;
    if selection_end < selection_start {
        return false;
    }
    let Some(app_window_start) = app_selection.start.checked_sub(selection_start) else {
        return false;
    };
    if app_selection.end.checked_sub(app_window_start) != Some(selection_end) {
        return false;
    }
    verify_mirror_window(
        stored_text,
        app_window_start,
        selection_start..selection_end,
        editable_range,
        min_edge,
        text_for_range,
    )
}

fn verify_mirror_window(
    stored_text: &str,
    window_start: usize,
    element_selection: Range<usize>,
    editable_range: Option<&Range<usize>>,
    min_edge: usize,
    mut text_for_range: impl FnMut(Range<usize>, &mut Option<Range<usize>>) -> Option<String>,
) -> bool {
    let stored_length = stored_text.encode_utf16().count();
    if stored_length == 0 || element_selection.end > stored_length {
        return false;
    }
    let Some(window_end) = window_start.checked_add(stored_length) else {
        return false;
    };
    // A window that leaks outside the editable range mirrors text the IME
    // must not reach, however consistent it is.
    if let Some(range) = editable_range
        && (window_start < range.start || window_end > range.end)
    {
        return false;
    }
    let left_boundary = editable_range.map_or(0, |range| range.start);
    if element_selection.start < min_edge && window_start > left_boundary {
        return false;
    }

    let right_context = stored_length - element_selection.end;
    let check_document_end = if right_context < min_edge {
        if let Some(range) = editable_range {
            if window_end < range.end {
                return false;
            }
            false
        } else {
            true
        }
    } else {
        false
    };

    // Probe two UTF-16 code units past `window_end` when verifying the end of
    // the document so a trailing non-BMP scalar (a two-unit surrogate pair)
    // is included whether the handler rounds partial ranges upward or downward.
    let query_end = if check_document_end {
        let Some(probe_end) = window_end.checked_add(2) else {
            return false;
        };
        probe_end
    } else {
        window_end
    };

    let mut adjusted = None;
    let Some(document_text) = text_for_range(window_start..query_end, &mut adjusted) else {
        return false;
    };
    if let Some(actual) = adjusted
        && actual != (window_start..window_end)
    {
        return false;
    }
    document_text == stored_text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_selected_in_the_element_is_found_in_the_app() {
        // The window starts after the emoji, and the caret is at the end of "hello".
        let document = "😀say hello";
        let window = "say hello";
        let find = |element_selection, app_start| {
            app_range_of_element_selection(window, element_selection, 9, app_start, |range| {
                let units: Vec<u16> = document.encode_utf16().collect();
                String::from_utf16(units.get(range)?).ok()
            })
        };
        assert_eq!(find(4..9, 11), Some(6..11));
        assert_eq!(find(4..4, 11), Some(6..6));
        // The app's caret moved, and the window doesn't show that yet.
        assert_eq!(find(4..9, 10), None);
        assert_eq!(find(4..9, 2), None);
    }

    #[test]
    fn non_bmp_character_after_window_preserves_alignment_and_detects_non_eof() {
        let stored = "a".repeat(128);
        let with_emoji = format!("{stored}😀");

        let ceil_handler = |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
            Range { start: 0, end: 128 } => {
                *adjusted = Some(0..128);
                Some(stored.clone())
            }
            Range { start: 0, end: 129 } | Range { start: 0, end: 130 } => {
                *adjusted = Some(0..130);
                Some(with_emoji.clone())
            }
            Range {
                start: 128,
                end: 129,
            } => {
                *adjusted = Some(128..130);
                Some("😀".to_string())
            }
            other => panic!("unexpected range query: {other:?}"),
        };

        assert_eq!(
            selection_within_window(&stored, 0, &(64..64), None, 64, ceil_handler),
            Some((64, 64))
        );
        assert_eq!(
            selection_within_window(&stored, 0, &(0..0), None, 64, ceil_handler),
            Some((0, 0))
        );
        assert!(window_is_consistent(
            &stored,
            (64, 64),
            &(64..64),
            None,
            64,
            ceil_handler,
        ));

        // Pinned to editable_range end right before a non-BMP character.
        assert_eq!(
            selection_within_window(&stored, 0, &(128..128), Some(&(0..128)), 64, ceil_handler),
            Some((128, 128))
        );
        assert!(window_is_consistent(
            &stored,
            (128, 128),
            &(128..128),
            Some(&(0..128)),
            64,
            ceil_handler,
        ));

        // Caret near right edge with non-BMP char following: not at document end.
        assert_eq!(
            selection_within_window(&stored, 0, &(100..100), None, 64, ceil_handler),
            None
        );
        assert!(!window_is_consistent(
            &stored,
            (100, 100),
            &(100..100),
            None,
            64,
            ceil_handler,
        ));

        // A handler that rounds partial surrogate boundaries downward shrinks a
        // +1 probe (0..129 or 128..129) back to 128, while +2 (0..130) includes
        // the full non-BMP scalar.
        let floor_handler = |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
            Range { start: 0, end: 128 } | Range { start: 0, end: 129 } => {
                *adjusted = Some(0..128);
                Some(stored.clone())
            }
            Range {
                start: 128,
                end: 129,
            } => {
                *adjusted = Some(128..128);
                Some(String::new())
            }
            Range { start: 0, end: 130 } => {
                *adjusted = Some(0..130);
                Some(with_emoji.clone())
            }
            other => panic!("unexpected range query: {other:?}"),
        };

        assert_eq!(
            selection_within_window(&stored, 0, &(100..100), None, 64, floor_handler),
            None
        );
        assert!(!window_is_consistent(
            &stored,
            (100, 100),
            &(100..100),
            None,
            64,
            floor_handler,
        ));
    }

    #[test]
    fn shifted_adjusted_range_inside_surrogate_pair_is_rejected() {
        let pad = "a".repeat(64);
        let stored = format!("{pad}x{pad}😀");

        // In document "😀{stored}" (len 133), element caret is after 'x' (65)
        // and app caret is before 'x' (66), so inferred window start is 1
        // (inside leading emoji) and window end is 132 (inside trailing emoji).
        // Rounding upward shifts 1..132 (or 1..133) to 2..133 and returns text
        // identical to `stored`.
        let shifted_mid = |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
            Range { start: 1, end: 132 } | Range { start: 1, end: 133 } => {
                *adjusted = Some(2..133);
                Some(stored.clone())
            }
            other => panic!("unexpected range query: {other:?}"),
        };

        assert!(!window_is_consistent(
            &stored,
            (65, 65),
            &(66..66),
            None,
            64,
            shifted_mid,
        ));
        assert_eq!(
            selection_within_window(&stored, 1, &(66..66), None, 64, shifted_mid),
            None
        );

        // Same forward shift with right_context < min_edge where `window_end`
        // (130) splits the trailing surrogate pair in "😀{stored_near_end}".
        let stored_near_end = format!("{}😀", "a".repeat(127));
        let shifted_near_end =
            |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
                Range { start: 1, end: 130 }
                | Range { start: 1, end: 131 }
                | Range { start: 1, end: 132 } => {
                    *adjusted = Some(2..131);
                    Some(stored_near_end.clone())
                }
                Range {
                    start: 130,
                    end: 131,
                } => {
                    *adjusted = Some(131..131);
                    Some(String::new())
                }
                other => panic!("unexpected range query: {other:?}"),
            };

        assert!(!window_is_consistent(
            &stored_near_end,
            (127, 127),
            &(128..128),
            None,
            64,
            shifted_near_end,
        ));
        assert_eq!(
            selection_within_window(&stored_near_end, 1, &(128..128), None, 64, shifted_near_end),
            None
        );

        // Outward-expanding handler: window_start = 1 inside leading emoji of
        // `stored_enclosing` (len 66) expands backward to 0..66 and returns
        // identical text.
        let stored_enclosing = format!("😀{}", "a".repeat(64));
        let shifted_backward =
            |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
                Range { start: 1, end: 67 }
                | Range { start: 1, end: 68 }
                | Range { start: 1, end: 69 } => {
                    *adjusted = Some(0..66);
                    Some(stored_enclosing.clone())
                }
                Range { start: 67, end: 68 } => {
                    *adjusted = Some(66..66);
                    Some(String::new())
                }
                other => panic!("unexpected range query: {other:?}"),
            };

        assert!(!window_is_consistent(
            &stored_enclosing,
            (65, 65),
            &(66..66),
            None,
            64,
            shifted_backward,
        ));
        assert_eq!(
            selection_within_window(&stored_enclosing, 1, &(66..66), None, 64, shifted_backward),
            None
        );
    }

    #[test]
    fn bmp_windows_document_end_and_missing_handler_behave_correctly() {
        let stored = "a".repeat(128);
        let with_bmp = format!("{stored}b");

        let bmp_handler = |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
            Range { start: 0, end: 128 } => {
                *adjusted = Some(0..128);
                Some(stored.clone())
            }
            Range { start: 0, end: 129 } | Range { start: 0, end: 130 } => {
                *adjusted = Some(0..129);
                Some(with_bmp.clone())
            }
            Range {
                start: 128,
                end: 129,
            } => {
                *adjusted = Some(128..129);
                Some("b".to_string())
            }
            other => panic!("unexpected range query: {other:?}"),
        };

        // Interior BMP window with enough context.
        assert_eq!(
            selection_within_window(&stored, 0, &(64..64), None, 64, bmp_handler),
            Some((64, 64))
        );
        assert!(window_is_consistent(
            &stored,
            (64, 64),
            &(64..64),
            None,
            64,
            bmp_handler,
        ));

        // Near right edge with BMP character after window: must recalculate.
        assert_eq!(
            selection_within_window(&stored, 0, &(100..100), None, 64, bmp_handler),
            None
        );
        assert!(!window_is_consistent(
            &stored,
            (100, 100),
            &(100..100),
            None,
            64,
            bmp_handler,
        ));

        // At document end ("hello") with adjusted = Some and adjusted = None.
        let eof_with_adjusted =
            |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
                Range { start: 0, end: 5 }
                | Range { start: 0, end: 6 }
                | Range { start: 0, end: 7 } => {
                    *adjusted = Some(0..5);
                    Some("hello".to_string())
                }
                Range { start: 5, end: 6 } => {
                    *adjusted = Some(5..5);
                    Some(String::new())
                }
                other => panic!("unexpected range query: {other:?}"),
            };
        let eof_without_adjusted =
            |range: Range<usize>, _adjusted: &mut Option<Range<usize>>| match range {
                Range { start: 0, end: 5 }
                | Range { start: 0, end: 6 }
                | Range { start: 0, end: 7 } => Some("hello".to_string()),
                Range { start: 5, end: 6 } => Some(String::new()),
                other => panic!("unexpected range query: {other:?}"),
            };

        assert_eq!(
            selection_within_window("hello", 0, &(5..5), None, 64, eof_with_adjusted),
            Some((5, 5))
        );
        assert!(window_is_consistent(
            "hello",
            (5, 5),
            &(5..5),
            None,
            64,
            eof_with_adjusted,
        ));
        assert_eq!(
            selection_within_window("hello", 0, &(5..5), None, 64, eof_without_adjusted),
            Some((5, 5))
        );
        assert!(window_is_consistent(
            "hello",
            (5, 5),
            &(5..5),
            None,
            64,
            eof_without_adjusted,
        ));

        // Document end terminating with a non-BMP character ("hello😀", len 7).
        let emoji_eof = |range: Range<usize>, adjusted: &mut Option<Range<usize>>| match range {
            Range { start: 0, end: 7 }
            | Range { start: 0, end: 8 }
            | Range { start: 0, end: 9 } => {
                *adjusted = Some(0..7);
                Some("hello😀".to_string())
            }
            Range { start: 7, end: 8 } => {
                *adjusted = Some(7..7);
                Some(String::new())
            }
            other => panic!("unexpected range query: {other:?}"),
        };

        assert_eq!(
            selection_within_window("hello😀", 0, &(7..7), None, 64, emoji_eof),
            Some((7, 7))
        );
        assert!(window_is_consistent(
            "hello😀",
            (7, 7),
            &(7..7),
            None,
            64,
            emoji_eof,
        ));

        // Empty stored text, empty document, and handler returning None.
        assert_eq!(
            selection_within_window("", 0, &(0..0), None, 64, |_, _| unreachable!()),
            None
        );
        assert!(!window_is_consistent(
            "",
            (0, 0),
            &(0..0),
            None,
            64,
            |_, _| unreachable!(),
        ));
        let empty_document = |_: Range<usize>, adjusted: &mut Option<Range<usize>>| {
            *adjusted = Some(0..0);
            Some(String::new())
        };
        assert_eq!(
            selection_within_window("hello", 0, &(5..5), None, 64, empty_document),
            None
        );
        assert!(!window_is_consistent(
            "hello",
            (5, 5),
            &(5..5),
            None,
            64,
            empty_document,
        ));
        assert_eq!(
            selection_within_window("hello", 0, &(5..5), None, 64, |_, _| None),
            None
        );
        assert!(!window_is_consistent(
            "hello",
            (5, 5),
            &(5..5),
            None,
            64,
            |_, _| None,
        ));
        // Probe returning None must not be treated as document end.
        assert!(!window_is_consistent(
            "hello",
            (5, 5),
            &(5..5),
            None,
            64,
            |range, _| (range == (0..5)).then(|| "hello".to_string()),
        ));
    }
}
