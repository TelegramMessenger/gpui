#![cfg_attr(target_family = "wasm", no_main)]

#[path = "example_support/fonts.rs"]
mod example_support;

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, GlobalElementId, KeyBinding, Keystroke, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, WindowBounds,
    WindowOptions, actions, black, div, fill, hsla, opaque_grey, prelude::*, px, relative, rgb,
    rgba, size, white, yellow,
};
use gpui_platform::application;
use unicode_segmentation::*;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Cut,
        Copy,
        Quit,
    ]
);

#[cfg(target_os = "macos")]
actions!(text_input, [ShowCharacterPalette]);

struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

impl TextInput {
    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx)
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !event.dragging() {
            self.is_selecting = false;
        } else if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    #[cfg(target_os = "macos")]
    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace("\n", " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }
    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;

        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }

        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;

        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }

        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn reset(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.content = "".into();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout = None;
        self.last_bounds = None;
        self.is_selecting = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_length_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;

        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.content.is_empty() {
            // The last layout is the placeholder's, and the caret is in front of it.
            return Some(Bounds::new(
                bounds.origin,
                size(Pixels::ZERO, bounds.size.height),
            ));
        }
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        if range.is_empty() {
            return caret_bounds(last_layout, range.start, bounds);
        }
        // The IME uses the first visual fragment in document order.
        selection_bounds(last_layout, range, bounds)
            .into_iter()
            .next()
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let last_layout = match self.last_layout.as_ref() {
            Some(last_layout) if last_layout.text == self.content => last_layout,
            _ => return Vec::new(),
        };
        let range = self.range_from_utf16(&range_utf16);
        selection_bounds(last_layout, range, bounds)
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;

        if last_layout.text != self.content {
            return None;
        }
        let utf8_index = last_layout.closest_index_for_x(line_point.x);
        Some(self.offset_to_utf16(utf8_index))
    }

    fn writing_direction_for_offset(
        &mut self,
        offset_utf16: usize,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::WritingDirection> {
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        last_layout.run_direction_for_index(self.offset_from_utf16(offset_utf16))
    }

    fn offset_for_visual_move(
        &mut self,
        offset_utf16: usize,
        direction: gpui::VisualCaretDirection,
        count: usize,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        let utf8 = last_layout.visual_index_from(
            self.offset_from_utf16(offset_utf16),
            direction,
            count,
        )?;
        Some(self.offset_to_utf16(utf8))
    }
}

fn selection_bounds(
    line: &ShapedLine,
    range: Range<usize>,
    bounds: Bounds<Pixels>,
) -> Vec<Bounds<Pixels>> {
    line.selection_bounds_for_range(range, bounds.size.height)
        .into_iter()
        .map(|fragment| fragment + bounds.origin)
        .collect()
}

fn caret_bounds(line: &ShapedLine, index: usize, bounds: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let mut caret = line.caret_bounds_for_index(index, bounds.size.height)?;
    // At a bidi boundary, prefer the trailing edge if a click there selects the end.
    if index == line.len()
        && caret.origin.x != line.width()
        && line.closest_index_for_x(line.width()) == index
    {
        caret.origin.x = line.width();
    }
    Some(caret + bounds.origin)
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Vec<Bounds<Pixels>>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), hsla(0., 0., 0., 0.2))
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let (selection, cursor) = if selected_range.is_empty() {
            let cursor = caret_bounds(&line, cursor, bounds).map(|mut caret| {
                caret.size.width = px(2.);
                fill(caret, gpui::blue())
            });
            (Vec::new(), cursor)
        } else {
            (selection_bounds(&line, selected_range, bounds), None)
        };
        PrepaintState {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for &fragment in &prepaint.selection {
            window.paint_quad(fill(fragment, rgba(0x3311ff30)));
        }
        let line = prepaint.line.take().unwrap();
        line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        )
        .unwrap();

        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let input = div()
            .flex()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end));
        #[cfg(target_os = "macos")]
        let input = input.on_action(cx.listener(Self::show_character_palette));
        input
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .bg(rgb(0xeeeeee))
            .line_height(px(30.))
            .text_size(px(24.))
            .child(
                div()
                    .h(px(30. + 4. * 2.))
                    .w_full()
                    .p(px(4.))
                    .bg(white())
                    .child(TextElement { input: cx.entity() }),
            )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

struct InputExample {
    text_input: Entity<TextInput>,
    recent_keystrokes: Vec<Keystroke>,
    focus_handle: FocusHandle,
}

impl Focusable for InputExample {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl InputExample {
    fn on_reset_click(&mut self, _: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.recent_keystrokes.clear();
        self.text_input
            .update(cx, |text_input, cx| text_input.reset(window, cx));
        cx.notify();
    }
}

impl Render for InputExample {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(rgb(0xaaaaaa))
            .track_focus(&self.focus_handle(cx))
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .bg(white())
                    .border_b_1()
                    .border_color(black())
                    .flex()
                    .flex_row()
                    .justify_between()
                    .child(format!("Keyboard {}", cx.keyboard_layout().name()))
                    .child(
                        div()
                            .border_1()
                            .border_color(black())
                            .px_2()
                            .bg(yellow())
                            .child("Reset")
                            .hover(|style| {
                                style
                                    .bg(yellow().blend(opaque_grey(0.5, 0.5)))
                                    .cursor_pointer()
                            })
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_reset_click)),
                    ),
            )
            .child(self.text_input.clone())
            .children(self.recent_keystrokes.iter().rev().map(|ks| {
                format!(
                    "{:} {}",
                    ks.unparse(cx.platform_info().os),
                    if let Some(key_char) = ks.key_char.as_ref() {
                        format!("-> {:?}", key_char)
                    } else {
                        "".to_owned()
                    }
                )
            }))
    }
}

fn bind_keys(cx: &mut App) {
    let shortcut = |keys, action: Box<dyn gpui::Action>| {
        KeyBinding::load(keys, action, None, false, None, cx).expect("valid shortcut")
    };
    let editing = [
        KeyBinding::new("backspace", Backspace, None),
        KeyBinding::new("delete", Delete, None),
        KeyBinding::new("left", Left, None),
        KeyBinding::new("right", Right, None),
        KeyBinding::new("shift-left", SelectLeft, None),
        KeyBinding::new("shift-right", SelectRight, None),
        shortcut("secondary-a", Box::new(SelectAll)),
        shortcut("secondary-c", Box::new(Copy)),
        shortcut("secondary-x", Box::new(Cut)),
        KeyBinding::new("home", Home, None),
        KeyBinding::new("end", End, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, None),
    ];
    if cx.platform_info().target == gpui::PlatformTarget::Native {
        cx.bind_keys([
            shortcut("secondary-v", Box::new(Paste)),
            shortcut("secondary-q", Box::new(Quit)),
        ]);
    }
    cx.bind_keys(editing);
}

fn run_example() {
    application().run(|cx: &mut App| {
        if !example_support::load_fonts(cx) {
            return;
        }
        let bounds = Bounds::centered(None, size(px(300.0), px(300.0)), cx);
        bind_keys(cx);

        let opening = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                let text_input = cx.new(|cx| TextInput {
                    focus_handle: cx.focus_handle(),
                    content: "".into(),
                    placeholder: "Type here...".into(),
                    selected_range: 0..0,
                    selection_reversed: false,
                    marked_range: None,
                    last_layout: None,
                    last_bounds: None,
                    is_selecting: false,
                });
                cx.new(|cx| InputExample {
                    text_input,
                    recent_keystrokes: vec![],
                    focus_handle: cx.focus_handle(),
                })
            },
        );
        cx.spawn(async move |cx| {
            let window = opening.await?;
            cx.update(|cx| {
                let view = window.update(cx, |_, _, cx| cx.entity())?;
                cx.observe_keystrokes(move |ev, _, cx| {
                    view.update(cx, |view, cx| {
                        view.recent_keystrokes.push(ev.keystroke.clone());
                        cx.notify();
                    })
                })
                .detach();
                cx.on_keyboard_layout_change(move |cx| {
                    if let Err(error) = window.update(cx, |_, _, cx| cx.notify()) {
                        log::error!(
                            "Failed to notify window after keyboard layout change: {error:#}"
                        );
                    }
                })
                .detach();

                window.update(cx, |view, window, cx| {
                    window.focus(&view.text_input.focus_handle(cx), cx);
                    cx.activate(true);
                })?;
                anyhow::Ok(())
            })
        })
        .detach_and_log_err(cx);
        cx.on_action(|_: &Quit, cx| cx.quit());
    });
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    run_example();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    run_example();
}

#[cfg(test)]
#[cfg(feature = "test-support")]
mod tests {
    use super::*;
    use gpui::{OperatingSystem, PlatformInfo, PlatformTarget, TestAppContext, point};

    fn input(content: &'static str, cx: &mut Context<TextInput>) -> TextInput {
        TextInput {
            focus_handle: cx.focus_handle(),
            content: content.into(),
            placeholder: "".into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
        }
    }

    #[gpui::test]
    fn native_editing_shortcuts_follow_the_host_os(cx: &mut TestAppContext) {
        for (os, modifier) in [
            (OperatingSystem::Linux, "ctrl"),
            (OperatingSystem::Windows, "ctrl"),
            (OperatingSystem::Mac, "cmd"),
        ] {
            cx.set_platform_info(PlatformInfo {
                os,
                target: PlatformTarget::Native,
            });
            cx.update(|cx| {
                cx.clear_key_bindings();
                bind_keys(cx);
            });
            let (field, cx) = cx.add_window_view(|_, cx| input("GPUI", cx));
            field.update_in(cx, |field, window, cx| {
                window.focus(&field.focus_handle, cx);
                window.activate_window();
            });
            cx.run_until_parked();
            cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
            cx.simulate_keystrokes(&format!("{modifier}-a"));
            field.read_with(cx, |field, _| {
                assert_eq!(field.selected_range, 0..4, "{os:?}")
            });
            cx.simulate_keystrokes(&format!("{modifier}-c"));
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("GPUI"), "{os:?}");

            cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
            cx.simulate_keystrokes(&format!("{modifier}-x"));
            field.read_with(cx, |field, _| assert!(field.content.is_empty(), "{os:?}"));
            cx.simulate_keystrokes(&format!("{modifier}-v"));
            field.read_with(cx, |field, _| assert_eq!(field.content, "GPUI", "{os:?}"));
        }
    }

    #[gpui::test]
    fn web_leaves_paste_and_quit_to_the_browser(cx: &mut TestAppContext) {
        cx.set_platform_info(PlatformInfo {
            os: OperatingSystem::Mac,
            target: PlatformTarget::Web,
        });
        cx.update(|cx| {
            bind_keys(cx);
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            assert!(keymap.bindings_for_action(&Paste).next().is_none());
            assert!(keymap.bindings_for_action(&Quit).next().is_none());
        });
    }

    struct TwoFields {
        first: Entity<TextInput>,
        second: Entity<TextInput>,
    }

    impl Render for TwoFields {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child(self.first.clone()).child(self.second.clone())
        }
    }

    enum FocusChange {
        BetweenKeys,
        BeforeDraw,
        Interceptor,
    }

    fn check_composition_after_focus_change(cx: &mut TestAppContext, change: FocusChange) {
        let (fields, cx) = cx.add_window_view(|_, cx| TwoFields {
            first: cx.new(|cx| input("", cx)),
            second: cx.new(|cx| input("", cx)),
        });
        let (first, second) = fields.read_with(cx, |fields, _| {
            (fields.first.clone(), fields.second.clone())
        });
        let first_focus = first.read_with(cx, |field, _| field.focus_handle.clone());
        let second_focus = second.read_with(cx, |field, _| field.focus_handle.clone());
        cx.update(|window, cx| {
            window.focus(&first_focus, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        first.update_in(cx, |field, window, cx| {
            assert!(field.focus_handle.is_focused(window));
            field.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
            assert_eq!(field.marked_range, Some(0..2));
            assert_eq!(field.selected_range, 2..2);
        });
        cx.run_until_parked();

        match change {
            FocusChange::BetweenKeys => cx.update(|window, cx| window.focus(&second_focus, cx)),
            FocusChange::BeforeDraw => cx.update(|window, cx| {
                window.focus(&second_focus, cx);
                window.draw(cx).clear(cx);
            }),
            FocusChange::Interceptor => {
                let next = second.clone();
                let _subscription = cx.update(|_, cx| {
                    cx.intercept_keystrokes(move |event, window, cx| {
                        if event.keystroke.key == "f2" {
                            window.focus(&second_focus, cx);
                            next.update(cx, |field, cx| {
                                field.replace_and_mark_text_in_range(
                                    None,
                                    "ka",
                                    Some(2..2),
                                    window,
                                    cx,
                                );
                            });
                        }
                    })
                });
                cx.simulate_keystrokes("f2");
                second.read_with(cx, |field, _| {
                    assert_eq!(field.marked_range, Some(0..2));
                    assert_eq!(field.content, "ka");
                });
            }
        }
        cx.run_until_parked();
        cx.simulate_input("b");
        second.read_with(cx, |field, _| assert_eq!(field.content, "b"));
        let marked_before_return = first.read_with(cx, |field, _| {
            assert_eq!(field.content, "ni");
            field.marked_range.clone()
        });

        cx.update(|window, cx| window.focus(&first_focus, cx));
        cx.simulate_input("c");
        first.read_with(cx, |field, _| {
            assert_eq!(
                field.content, "nic",
                "before returning to A: marked={marked_before_return:?}"
            );
        });
        assert_eq!(marked_before_return, None);
        second.read_with(cx, |field, _| assert_eq!(field.content, "b"));
    }

    #[gpui::test]
    fn focus_between_keys_preserves_composed_text(cx: &mut TestAppContext) {
        check_composition_after_focus_change(cx, FocusChange::BetweenKeys);
    }

    #[gpui::test]
    fn focus_before_draw_preserves_composed_text(cx: &mut TestAppContext) {
        check_composition_after_focus_change(cx, FocusChange::BeforeDraw);
    }

    #[gpui::test]
    fn focus_in_interceptor_preserves_composed_text(cx: &mut TestAppContext) {
        check_composition_after_focus_change(cx, FocusChange::Interceptor);
    }

    #[gpui::test]
    fn returning_before_cleanup_preserves_a_new_composition(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| input("", cx));
        let focus = field.read_with(cx, |field, _| field.focus_handle.clone());
        cx.update(|window, cx| {
            window.focus(&focus, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        field.update_in(cx, |field, window, cx| {
            field.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
        });
        cx.update(|window, cx| {
            window.blur(cx);
            window.draw(cx).clear(cx);
            window.focus(&focus, cx);
            field.update(cx, |field, cx| {
                field.replace_and_mark_text_in_range(Some(2..2), "ka", Some(2..2), window, cx);
            });
            window.draw(cx).clear(cx);
        });
        field.read_with(cx, |field, _| assert_eq!(field.marked_range, Some(2..4)));
        cx.simulate_input("b");
        field.read_with(cx, |field, _| assert_eq!(field.content, "nib"));
    }

    #[gpui::test]
    fn native_selection_and_length_use_utf16(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, cx| input("e🙂漢", cx));
        window
            .update(cx, |input, window, cx| {
                assert_eq!(input.text_length_utf16(window, cx), Some(4));
                input.set_selected_text_range(1..3, window, cx);
                assert_eq!(input.selected_range, 1..5);
                assert_eq!(
                    input.selected_text_range(false, window, cx).unwrap().range,
                    1..3
                );
                input.set_selected_text_range(3..99, window, cx);
                assert_eq!(input.selected_range, 5..8);
            })
            .unwrap();
    }

    #[gpui::test]
    fn marked_selection_is_relative_to_inserted_text(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, cx| input("A🙂Z", cx));
        window
            .update(cx, |input, window, cx| {
                input.replace_and_mark_text_in_range(Some(1..3), "é🙂", Some(1..3), window, cx);
                assert_eq!(input.content, "Aé🙂Z");
                assert_eq!(input.marked_range, Some(1..7));
                assert_eq!(input.selected_range, 3..7);

                input.replace_and_mark_text_in_range(None, "漢", Some(1..1), window, cx);
                assert_eq!(input.content, "A漢Z");
                assert_eq!(input.marked_range, Some(1..4));
                assert_eq!(input.selected_range, 4..4);

                input.replace_and_mark_text_in_range(None, "", Some(0..0), window, cx);
                assert_eq!(input.content, "AZ");
                assert_eq!(input.marked_range, None);
                assert_eq!(input.selected_range, 1..1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn ime_caret_and_selection_follow_visual_order(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, cx| input("", cx));
        window
            .update(cx, |input, window, cx| {
                let bounds = Bounds::new(point(px(12.), px(8.)), size(px(200.), px(24.)));
                for (text, indices, end_x, selection, starts) in [
                    ("אבג", &[4, 2, 0][..], px(0.), 0..1, &[20.][..]),
                    (
                        "abcאב",
                        &[0, 1, 2, 5, 3][..],
                        px(50.),
                        2..4,
                        &[20., 40.][..],
                    ),
                ] {
                    input.content = text.into();
                    let mut line = ShapedLine::default();
                    line.text = input.content.clone();
                    let layout = std::sync::Arc::get_mut(&mut line).unwrap();
                    layout.len = text.len();
                    layout.width = px(10. * indices.len() as f32);
                    layout.runs.push(gpui::ShapedRun {
                        font_id: gpui::FontId(0),
                        glyphs: indices
                            .iter()
                            .enumerate()
                            .map(|(i, &index)| gpui::ShapedGlyph {
                                id: gpui::GlyphId(0),
                                position: point(px(10. * i as f32), px(0.)),
                                index,
                                is_emoji: false,
                            })
                            .collect(),
                    });
                    input.last_layout = Some(line);
                    input.last_bounds = Some(bounds);
                    input.end(&End, window, cx);
                    let range = input.selected_text_range(false, window, cx).unwrap().range;
                    let caret = input
                        .bounds_for_range(range.clone(), bounds, window, cx)
                        .unwrap();
                    assert_eq!(caret.origin, bounds.origin + point(end_x, px(0.)), "{text}");
                    assert_eq!(
                        input.character_index_for_point(caret.origin, window, cx),
                        Some(range.start)
                    );

                    input.set_selected_text_range(selection, window, cx);
                    let selection = input.selected_text_range(false, window, cx).unwrap().range;
                    let expected: Vec<_> = starts
                        .iter()
                        .map(|&x| {
                            Bounds::new(
                                bounds.origin + point(px(x), px(0.)),
                                size(px(10.), bounds.size.height),
                            )
                        })
                        .collect();
                    assert_eq!(
                        input.selection_bounds_for_range(selection.clone(), bounds, window, cx),
                        expected,
                        "{text}"
                    );
                    assert_eq!(
                        input.bounds_for_range(selection, bounds, window, cx),
                        expected.first().copied(),
                        "{text}"
                    );
                }
            })
            .unwrap();
    }

    #[gpui::test]
    fn ime_caret_of_an_empty_field_is_in_front_of_the_placeholder(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| TextInput {
            placeholder: "Type here...".into(),
            ..input("", cx)
        });
        view.update_in(cx, |input, window, cx| {
            let bounds = input.last_bounds.expect("input was painted");
            let range = input.selected_text_range(false, window, cx).unwrap().range;
            assert_eq!(
                input.bounds_for_range(range, bounds, window, cx),
                Some(Bounds::new(
                    bounds.origin,
                    size(Pixels::ZERO, bounds.size.height)
                ))
            );
        });
    }

    #[gpui::test]
    fn selection_stops_when_the_left_button_is_no_longer_down(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| input("abcdef", cx));
        cx.run_until_parked();
        let bounds = view.update_in(cx, |input, _, _| {
            input.last_bounds.expect("input was painted")
        });
        let start = point(bounds.left() + px(1.), bounds.center().y);
        let end = point(bounds.right() - px(1.), start.y);
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        view.update_in(cx, |input, _, _| assert_eq!(input.selected_range, 0..6));

        // The window lost capture and never received the release.
        cx.simulate_mouse_move(start, None, Default::default());
        view.update_in(cx, |input, _, _| {
            assert_eq!(input.selected_range, 0..6);
            assert!(!input.is_selecting);
        });
    }

    #[gpui::test]
    fn long_single_line_selection_uses_one_geometry_fragment(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| input("", cx));
        view.update(cx, |input, cx| {
            input.content = "a".repeat(10_000).into();
            cx.notify();
        });
        cx.run_until_parked();
        view.update_in(cx, |input, window, cx| {
            let bounds = input.last_bounds.expect("input was painted");
            let rectangles = input.selection_bounds_for_range(0..10_000, bounds, window, cx);
            assert_eq!(rectangles.len(), 1);
            assert!(rectangles[0].size.width > px(0.));
        });
    }
}
