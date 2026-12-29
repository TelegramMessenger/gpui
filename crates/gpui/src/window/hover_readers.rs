use super::{InputModality, Window};
use crate::{App, EntityId};
use gpui_util::collections::FxHashSet;
use std::{
    cell::{Cell, RefCell},
    mem,
};

/// The views whose last drawing depends on whether the keyboard is in use, which hides hover:
/// something in them is under the pointer, or they asked for the last input.
#[derive(Default)]
pub(super) struct HoverReaders {
    views: RefCell<FxHashSet<EntityId>>,
    /// Whether the last frame can have an `on_hover` listener or a tooltip. The next frame ends
    /// them after a key press, even in a view that it doesn't draw again.
    followed: Cell<bool>,
    /// Whether the last input changed since these views were drawn.
    outdated: bool,
}

impl HoverReaders {
    pub(super) fn clear_hidden(&mut self) {
        *self.views.get_mut() = FxHashSet::default();
        self.followed.set(false);
        self.outdated = false;
    }
}

impl Window {
    /// Remembers that the view being drawn depends on whether the keyboard is in use.
    pub(super) fn record_hover_reader(&self) {
        if let Some(view) = self.rendered_entity_stack.last() {
            self.hover_readers.views.borrow_mut().insert(*view);
        }
    }

    /// Remembers that something follows hover from one frame to the next without being drawn
    /// differently.
    pub(super) fn record_hover_follower(&self) {
        self.hover_readers.followed.set(true);
    }

    /// Draws a frame after a key press hid hover, or a mouse move showed it again, unless nothing
    /// on screen depends on it. Elements that the move reaches for the first time notify their
    /// views themselves.
    pub(super) fn refresh_hover_readers(&mut self, previous: InputModality, cx: &App) {
        if previous == InputModality::Touch || cx.has_active_drag() {
            self.refresh();
        } else if self.has_hover_readers() {
            self.hover_readers.outdated = true;
            self.mark_dirty();
        }
    }

    /// Draws a frame after the pointer left or entered the window, unless nothing on screen
    /// depends on it.
    pub(super) fn refresh_pointer_presence(&mut self, cx: &App) {
        if cx.has_active_drag() || self.shows_hover_status.get() || self.has_hover_readers() {
            self.refresh();
        }
    }

    fn has_hover_readers(&mut self) -> bool {
        self.hover_readers.followed.get() || !self.hover_readers.views.get_mut().is_empty()
    }

    /// Called at the start of a draw. Views that are drawn again record themselves again.
    pub(super) fn invalidate_hover_readers(&mut self) {
        let views = self.hover_readers.views.get_mut();
        if mem::take(&mut self.hover_readers.outdated) {
            for view in views.iter() {
                self.dirty_views
                    .extend(self.rendered_frame.dispatch_tree.view_path_reversed(*view));
            }
        }
        if self.refreshing {
            self.hover_readers.followed.set(false);
            views.clear();
        } else {
            let shown = &self.rendered_frame.dispatch_tree;
            views.retain(|view| {
                !self.dirty_views.contains(view) && shown.view_path_reversed(*view).next().is_some()
            });
        }
    }
}
