use crate::{
    Action, App, Bounds, Entity, FocusHandle, FocusId, Pixels, Subscription, WeakFocusHandle,
    Window, window::AnyObserver,
};
use smallvec::SmallVec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusGeneration(u64);

impl FocusGeneration {
    pub(super) const INITIAL: Self = Self(0);

    pub(super) fn advance(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// The tab stop that [`Window::focus_next`] or [`Window::focus_prev`] moved to, on its way into
/// view.
#[derive(Clone, Copy)]
pub(crate) enum TabStopReveal {
    Idle,
    /// The next frame looks for the tab stop.
    Requested,
    /// This frame looks for it, and has drawn it at these bounds.
    Drawing(Option<Bounds<Pixels>>),
}

impl TabStopReveal {
    pub(super) fn begin_frame(&mut self) {
        *self = match self {
            Self::Requested => Self::Drawing(None),
            Self::Idle | Self::Drawing(_) => Self::Idle,
        };
    }
}

pub(super) type AnyWindowFocusListener =
    Box<dyn FnMut(&WindowFocusEvent, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct WindowFocusEvent {
    previous_focus_path: SmallVec<[FocusId; 8]>,
    current_focus_path: SmallVec<[FocusId; 8]>,
}

impl WindowFocusEvent {
    pub(crate) fn gained_focus(&self, id: FocusId) -> bool {
        self.previous_focus_path.last() != Some(&id) && self.current_focus_path.last() == Some(&id)
    }

    pub(crate) fn lost_focus(&self, id: FocusId) -> bool {
        self.previous_focus_path.last() == Some(&id) && self.current_focus_path.last() != Some(&id)
    }

    pub(crate) fn is_focus_in(&self, focus_id: FocusId) -> bool {
        !self.previous_focus_path.contains(&focus_id) && self.current_focus_path.contains(&focus_id)
    }

    pub(crate) fn focus_out(&self, id: FocusId, cx: &App) -> Option<FocusOutEvent> {
        if !self.previous_focus_path.contains(&id) || self.current_focus_path.contains(&id) {
            return None;
        }
        Some(FocusOutEvent {
            blurred: cx.weak_focus_handle(*self.previous_focus_path.last()?),
        })
    }
}

/// This is provided when subscribing for `Context::on_focus_out` events.
pub struct FocusOutEvent {
    /// A weak focus handle representing what was blurred.
    pub blurred: WeakFocusHandle,
}

impl FocusId {
    pub(crate) fn containers(self, window: &Window) -> impl Iterator<Item = FocusId> + '_ {
        window.rendered_frame.dispatch_tree.focus_containers(self)
    }

    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus == Some(*self)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|focused| self.contains(focused.id, window))
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &App) -> bool {
        let focused = window.focused(cx);
        focused.is_some_and(|focused| focused.id.contains(*self, window))
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub(crate) fn contains(&self, other: Self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focus_contains(*self, other)
    }
}

impl FocusHandle {
    /// Moves the focus to the element associated with this handle.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(self, cx)
    }

    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.id.is_focused(window)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.id.contains_focused(window, cx)
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &mut App) -> bool {
        self.id.within_focused(window, cx)
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub fn contains(&self, other: &Self, window: &Window) -> bool {
        self.id.contains(other.id, window)
    }

    /// Obtains whether the element associated with this handle is part of the most recently rendered frame.
    pub fn is_rendered(&self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
            .is_some()
    }

    /// Dispatch an action on the element that rendered this focus handle
    pub fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        if let Some(node_id) = window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
        {
            let was_propagating = cx.is_propagating();
            window.dispatch_action_on_node(Some(node_id), action, cx);
            if was_propagating {
                cx.propagate();
            } else {
                cx.stop_propagation();
            }
        }
    }
}

/// Focusable allows users of your view to easily
/// focus it (using window.focus_view(cx, view))
pub trait Focusable: 'static {
    /// Returns the focus handle associated with this view.
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}

impl<V: Focusable> Focusable for Entity<V> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

impl Window {
    pub(crate) fn has_focus_in(&self, ids: &[FocusId]) -> bool {
        self.focus.is_some_and(|id| ids.contains(&id))
    }

    pub(crate) fn focus_generation(&self) -> FocusGeneration {
        self.focus_generation
    }

    pub(crate) fn new_focus_lost_listener(
        &self,
        listener: AnyObserver,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_lost_listeners.insert_pending(listener)
    }

    pub(crate) fn new_focus_listener(
        &self,
        value: AnyWindowFocusListener,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_listeners.insert_pending(value)
    }

    /// Obtain the currently focused [`FocusHandle`]. If no elements are focused, returns `None`.
    pub fn focused(&self, cx: &App) -> Option<FocusHandle> {
        self.focus.and_then(|id| cx.focus_handle_for_id(id))
    }

    /// Whether the element being drawn with `handle` is focused or inside the focused element.
    pub(crate) fn draws_within_focused(&self, handle: &FocusHandle, cx: &App) -> bool {
        // Painting can see elements that the last frame did not have.
        if self.invalidator.is_paint() {
            self.focus.is_some_and(|focused| {
                self.rendered_frame
                    .dispatch_tree
                    .active_path_contains_focus(focused)
            })
        } else {
            handle.id.within_focused(self, cx)
        }
    }

    /// While focus-lost listeners are being dispatched, returns the closest ancestor of the
    /// previously focused element that can still receive focus, making it a suitable target
    /// for focus restoration. Returns `None` at all other times, or when no such ancestor exists.
    pub fn focus_lost_restore_target(&self, cx: &App) -> Option<FocusHandle> {
        let (_leaf, ancestors) = self.focus_lost_path.split_last()?;
        ancestors.iter().rev().find_map(|id| {
            self.rendered_frame.dispatch_tree.focusable_node_id(*id)?;
            cx.focus_handle_for_id(*id)
        })
    }

    /// Move focus to the element associated with the given [`FocusHandle`].
    pub fn focus(&mut self, handle: &FocusHandle, cx: &mut App) {
        if !self.focus_enabled || self.focus == Some(handle.id) {
            return;
        }

        self.end_composition_when_focus_leaves(cx);
        self.focus = Some(handle.id);
        self.tab_stop_reveal = TabStopReveal::Idle;
        self.sync_native_view_focus();
        self.focus_generation.advance();
        self.clear_pending_keystrokes(cx);

        self.refresh_after_focus_change();
    }

    /// Remove focus from all elements within this context's window.
    pub fn blur(&mut self, cx: &mut App) {
        self.clear_pending_keystrokes(cx);

        if !self.focus_enabled {
            return;
        }

        if self.focus.is_some() {
            self.focus_generation.advance();
        }
        self.end_composition_when_focus_leaves(cx);
        self.focus = None;
        self.sync_native_view_focus();
        self.refresh_after_focus_change();
    }

    /// While a draw is in progress, it checks at its end whether the new focus needs another frame.
    fn refresh_after_focus_change(&mut self) {
        if self.invalidator.not_drawing() {
            self.refresh();
        }
    }

    /// Ends an unfinished composition in a text input that keyboard input is
    /// about to leave, so that later typing doesn't replace the marked text.
    ///
    /// Focus can move from inside an update of the entity that holds the
    /// composition, so this waits for the update to end.
    fn end_composition_when_focus_leaves(&mut self, cx: &mut App) {
        self.defer(cx, |window, cx| {
            if let Some(mut input_handler) = window.platform_window.take_input_handler() {
                if input_handler.focus_id() != window.focus {
                    input_handler.unmark_text_during_update(window, cx);
                } else {
                    window.platform_window.set_input_handler(input_handler);
                }
            }
        });
    }

    /// Blur the window and don't allow anything in it to be focused again.
    pub fn disable_focus(&mut self, cx: &mut App) {
        self.blur(cx);
        self.focus_enabled = false;
    }

    /// Move focus to next tab stop. Elements that scroll bring it into view.
    pub fn focus_next(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.next(self.focus.as_ref()) {
            self.focus_tab_stop(&handle, cx)
        }
    }

    /// Move focus to previous tab stop. Elements that scroll bring it into view.
    pub fn focus_prev(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.prev(self.focus.as_ref()) {
            self.focus_tab_stop(&handle, cx)
        }
    }

    fn focus_tab_stop(&mut self, handle: &FocusHandle, cx: &mut App) {
        if self.focus != Some(handle.id) {
            self.focus(handle, cx);
            self.tab_stop_reveal = TabStopReveal::Requested;
        }
    }

    /// Register a listener to be called when the given focus handle or one of its descendants receives focus.
    /// This does not fire if the given focus handle - or one of its descendants - was previously focused.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_in(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if event.is_focus_in(focus_id) {
                    listener(window, cx);
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    /// Register a listener to be called when the given focus handle or one of its descendants loses focus.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_out(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(FocusOutEvent, &mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if let Some(event) = event.focus_out(focus_id, cx) {
                    listener(event, window, cx)
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    pub(super) fn dispatch_focus_events(
        &mut self,
        previous_focus_path: SmallVec<[FocusId; 8]>,
        previous_window_active: bool,
        cx: &mut App,
    ) -> Option<FocusId> {
        let current_focus_path = self.rendered_frame.focus_path();
        let current_window_active = self.rendered_frame.window_active;
        let mut focus_before_listeners = self.focus;

        if previous_focus_path != current_focus_path
            || previous_window_active != current_window_active
        {
            if !previous_focus_path.is_empty() && current_focus_path.is_empty() {
                self.focus_lost_path = previous_focus_path.clone();
                self.focus_lost_listeners
                    .clone()
                    .retain(|listener| listener(self, cx));
                self.focus_lost_path = SmallVec::new();
                // An explicit blur can hand focus to another visible element. It needs a
                // frame even if the old element is still present. Don't keep redrawing
                // when a fallback blurs itself or forwards focus to a missing element.
                let tree = &self.rendered_frame.dispatch_tree;
                let is_rendered = |id| tree.focusable_node_id(id).is_some();
                let blurred = previous_focus_path.last().copied();
                let moved_after_blur = focus_before_listeners.is_none()
                    && self.focus != blurred
                    && self.focus.is_some_and(is_rendered);
                if !moved_after_blur && blurred.is_some_and(is_rendered) {
                    focus_before_listeners = self.focus;
                }
            }

            let event = WindowFocusEvent {
                previous_focus_path: if previous_window_active {
                    previous_focus_path
                } else {
                    Default::default()
                },
                current_focus_path: if current_window_active {
                    current_focus_path
                } else {
                    Default::default()
                },
            };
            self.focus_listeners
                .clone()
                .retain(|listener| listener(&event, self, cx));
        }
        focus_before_listeners
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AnyElement, Context, Div, Entity, FocusHandle, IntoElement, Pixels, Render, ScrollHandle,
        StyleRefinement, TestAppContext, UniformListScrollHandle, VisualTestContext, Window,
        canvas, div, point, prelude::*, px, uniform_list,
    };
    use std::{cell::Cell, rc::Rc};

    actions!(focus_dispatch_test, [Consume, PassOn, Unhandled, Handled]);

    struct ForwardingView {
        source: FocusHandle,
        target: FocusHandle,
        outer_consumes: Rc<Cell<usize>>,
        outer_pass_ons: Rc<Cell<usize>>,
    }

    impl Render for ForwardingView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let outer_consumes = self.outer_consumes.clone();
            let outer_pass_ons = self.outer_pass_ons.clone();
            let consume_target = self.target.clone();
            let pass_on_target = self.target.clone();
            div()
                .on_action(move |_: &Consume, _, _| outer_consumes.set(outer_consumes.get() + 1))
                .on_action(move |_: &PassOn, _, _| outer_pass_ons.set(outer_pass_ons.get() + 1))
                .child(
                    div()
                        .track_focus(&self.source)
                        .on_action(move |_: &Consume, window, cx| {
                            consume_target.dispatch_action(&Unhandled, window, cx);
                        })
                        .on_action(move |_: &PassOn, window, cx| {
                            cx.propagate();
                            pass_on_target.dispatch_action(&Handled, window, cx);
                        }),
                )
                .child(
                    div()
                        .track_focus(&self.target)
                        .on_action(|_: &Handled, _, _| {}),
                )
        }
    }

    struct FocusInPaint {
        target: FocusHandle,
        focused_once: Rc<Cell<bool>>,
    }

    impl Render for FocusInPaint {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let target = self.target.clone();
            let focused_once = self.focused_once.clone();
            div().child(div().track_focus(&self.target)).child(canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    if !focused_once.replace(true) {
                        window.focus(&target, cx);
                    }
                },
            ))
        }
    }

    #[gpui::test]
    fn test_focus_moved_while_painting_reaches_listeners(cx: &mut TestAppContext) {
        let focus_count = Rc::new(Cell::new(0));
        let focused_once = Rc::new(Cell::new(true));
        let (view, cx) = cx.add_window_view({
            let focus_count = focus_count.clone();
            let focused_once = focused_once.clone();
            move |window, cx| {
                let target = cx.focus_handle();
                cx.on_focus(&target, window, move |_, _, _| {
                    focus_count.set(focus_count.get() + 1)
                })
                .detach();
                FocusInPaint {
                    target,
                    focused_once,
                }
            }
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        focused_once.set(false);
        view.update(cx, |_, cx| cx.notify());
        // Tests have no frame loop: the next update draws whatever is still dirty.
        cx.update(|_, _| {});

        assert_eq!(focus_count.get(), 1);
    }

    #[gpui::test]
    fn test_focus_handle_dispatch_keeps_the_callers_propagation(cx: &mut TestAppContext) {
        let outer_consumes = Rc::new(Cell::new(0));
        let outer_pass_ons = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let source = cx.focus_handle();
            window.focus(&source, cx);
            ForwardingView {
                source,
                target: cx.focus_handle(),
                outer_consumes: outer_consumes.clone(),
                outer_pass_ons: outer_pass_ons.clone(),
            }
        });
        cx.run_until_parked();

        cx.dispatch_action(Consume);
        cx.dispatch_action(PassOn);

        assert_eq!((outer_consumes.get(), outer_pass_ons.get()), (0, 1));
    }

    #[gpui::test]
    fn refreshing_from_a_focus_listener_redraws_cached_views(cx: &mut TestAppContext) {
        struct Label {
            text: Rc<Cell<&'static str>>,
            drawn: Rc<Cell<&'static str>>,
        }

        impl Render for Label {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.drawn.set(self.text.get());
                div()
            }
        }

        struct Form {
            focus_handle: FocusHandle,
            label: Entity<Label>,
        }

        impl Render for Form {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().track_focus(&self.focus_handle).child(
                    self.label
                        .clone()
                        .cached(StyleRefinement::default().size_full()),
                )
            }
        }

        let text = Rc::new(Cell::new("blurred"));
        let drawn = Rc::new(Cell::new(""));
        let (form, cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            let focus_handle = cx.focus_handle();
            for (is_focused, new_text) in [(true, "focused"), (false, "blurred")] {
                let text = text.clone();
                let listener = move |_: &mut Form, window: &mut Window, _: &mut Context<Form>| {
                    text.set(new_text);
                    window.refresh();
                };
                if is_focused {
                    cx.on_focus(&focus_handle, window, listener).detach();
                } else {
                    cx.on_blur(&focus_handle, window, listener).detach();
                }
            }
            Form {
                focus_handle,
                label: cx.new(|_| Label {
                    text: text.clone(),
                    drawn: drawn.clone(),
                }),
            }
        });
        cx.run_until_parked();
        assert_eq!(drawn.get(), "blurred");

        form.update_in(cx, |form, window, cx| window.focus(&form.focus_handle, cx));
        // Tests have no frame loop: the next update draws whatever is still dirty.
        cx.update(|_, _| {});
        assert_eq!(drawn.get(), "focused");

        cx.update(|window, cx| window.blur(cx));
        cx.update(|_, _| {});
        assert_eq!(drawn.get(), "blurred");
    }

    #[gpui::test]
    fn changing_the_rem_size_from_a_focus_listener_redraws_the_window(cx: &mut TestAppContext) {
        struct SizeField {
            focus_handle: FocusHandle,
            drawn_rem_size: Rc<Cell<Pixels>>,
        }

        impl Render for SizeField {
            fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.drawn_rem_size.set(window.rem_size());
                div().track_focus(&self.focus_handle)
            }
        }

        let drawn_rem_size = Rc::new(Cell::new(px(0.)));
        let (field, cx) = cx.add_window_view(|window, cx| {
            window.activate_window();
            let focus_handle = cx.focus_handle();
            // Applies the new size when the user leaves the field.
            cx.on_blur(&focus_handle, window, |_, window, _| {
                window.set_rem_size(px(20.))
            })
            .detach();
            SizeField {
                focus_handle,
                drawn_rem_size: drawn_rem_size.clone(),
            }
        });
        cx.run_until_parked();
        field.update_in(cx, |field, window, cx| {
            window.focus(&field.focus_handle, cx)
        });
        assert_eq!(drawn_rem_size.get(), px(16.));

        cx.update(|window, cx| window.blur(cx));
        // Tests have no frame loop: the next update draws whatever is still dirty.
        cx.update(|_, _| {});
        assert_eq!(drawn_rem_size.get(), px(20.));
    }

    #[gpui::test]
    fn notifying_from_a_focus_listener_redraws_the_view(cx: &mut TestAppContext) {
        struct Field {
            focus_handle: FocusHandle,
            focused: bool,
            drawn_focused: Rc<Cell<bool>>,
        }

        impl Render for Field {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.drawn_focused.set(self.focused);
                div().track_focus(&self.focus_handle)
            }
        }

        struct Form(Option<Entity<Field>>);

        impl Render for Form {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().children(self.0.clone())
            }
        }

        let drawn_focused = Rc::new(Cell::new(false));
        let observed_focused = Rc::new(Cell::new(false));
        let (form, cx) = cx.add_window_view(|window, _| {
            window.activate_window();
            Form(None)
        });
        cx.run_until_parked();

        // The field is focused in the first frame that draws it.
        let field = cx.update(|window, cx| {
            let field = cx.new(|cx| {
                let focus_handle = cx.focus_handle();
                cx.on_focus(&focus_handle, window, |field: &mut Field, _, cx| {
                    field.focused = true;
                    cx.notify();
                })
                .detach();
                cx.on_blur(&focus_handle, window, |field: &mut Field, _, cx| {
                    field.focused = false;
                    cx.notify();
                })
                .detach();
                Field {
                    focus_handle,
                    focused: false,
                    drawn_focused: drawn_focused.clone(),
                }
            });
            let observed_focused = observed_focused.clone();
            cx.observe(&field, move |field, cx| {
                observed_focused.set(field.read(cx).focused)
            })
            .detach();
            field.read(cx).focus_handle.clone().focus(window, cx);
            form.update(cx, |form, cx| {
                form.0 = Some(field.clone());
                cx.notify();
            });
            field
        });
        cx.run_until_parked();
        assert_eq!((drawn_focused.get(), observed_focused.get()), (true, true));

        cx.update(|window, cx| window.blur(cx));
        cx.run_until_parked();
        assert_eq!(
            (drawn_focused.get(), observed_focused.get()),
            (false, false)
        );

        cx.update(|window, cx| field.read(cx).focus_handle.clone().focus(window, cx));
        cx.run_until_parked();
        assert_eq!((drawn_focused.get(), observed_focused.get()), (true, true));
    }

    struct ScrolledTabStops {
        stops: Vec<FocusHandle>,
        outer: ScrollHandle,
        inner: ScrollHandle,
        rows: UniformListScrollHandle,
        frames: usize,
        content: fn(&Self) -> AnyElement,
    }

    impl ScrolledTabStops {
        fn window(
            stops: usize,
            cx: &mut TestAppContext,
            content: fn(&Self) -> AnyElement,
        ) -> (Entity<Self>, &mut VisualTestContext) {
            let (root, cx) = cx.add_window_view(|_, cx| {
                CachedTabStops(cx.new(|cx| {
                    Self {
                        stops: (0..stops)
                            .map(|_| cx.focus_handle().tab_stop(true))
                            .collect(),
                        outer: ScrollHandle::new(),
                        inner: ScrollHandle::new(),
                        rows: UniformListScrollHandle::new(),
                        frames: 0,
                        content,
                    }
                }))
            });
            (root.read_with(cx, |root, _| root.0.clone()), cx)
        }

        fn column(&self, heights: impl IntoIterator<Item = f32>) -> Div {
            let rows = self.stops.iter().zip(heights);
            div().flex().flex_col().children(
                rows.map(|(stop, height)| div().flex_none().h(px(height)).track_focus(stop)),
            )
        }
    }

    struct CachedTabStops(Entity<ScrolledTabStops>);

    impl Render for CachedTabStops {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0
                .clone()
                .cached(StyleRefinement::default().size_full())
        }
    }

    impl Render for ScrolledTabStops {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.frames += 1;
            (self.content)(self)
        }
    }

    #[gpui::test]
    fn tab_scrolls_to_the_element_that_it_focuses(cx: &mut TestAppContext) {
        let (view, cx) = ScrolledTabStops::window(24, cx, |view| {
            div()
                .id("outer")
                .size(px(210.))
                .border_5()
                .overflow_y_scroll()
                .track_scroll(&view.outer)
                .child(view.column([40.; 24]))
                .into_any_element()
        });
        let mut check = |move_focus: fn(&mut Window, &mut crate::App), row: usize, top: f32| {
            let (before, frames) =
                view.read_with(cx, |view, _| (view.outer.offset().y, view.frames));
            cx.update(|window, cx| move_focus(window, cx));
            cx.run_until_parked();
            cx.update(|window, cx| {
                let view = view.read(cx);
                assert!(view.stops[row].is_focused(window));
                assert_eq!(view.outer.offset().y, px(-top), "row {row}");
                // Another frame is only needed to scroll.
                let scrolled = view.outer.offset().y != before;
                assert_eq!(view.frames - frames, 1 + scrolled as usize, "row {row}");
            });
        };
        let next: fn(&mut Window, &mut crate::App) = Window::focus_next;
        let prev: fn(&mut Window, &mut crate::App) = Window::focus_prev;
        // Five rows are on screen.
        for row in 0..24 {
            check(next, row, 40. * row.saturating_sub(4) as f32);
        }
        for row in (0..23).rev() {
            check(prev, row, 40. * row.min(19) as f32);
        }
        check(prev, 23, 760.);
        check(next, 0, 0.);
    }

    #[gpui::test]
    fn tab_scrolls_a_uniform_list_to_a_row_that_is_cut_off(cx: &mut TestAppContext) {
        let (view, cx) = ScrolledTabStops::window(8, cx, |view| {
            let stops = view.stops.clone();
            uniform_list("rows", stops.len(), move |rows, _, _| {
                rows.map(|row| div().h(px(40.)).track_focus(&stops[row]))
                    .collect()
            })
            .size(px(100.))
            .track_scroll(&view.rows)
            .into_any_element()
        });
        for top in [0., 0., 20.] {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            let offset = view.read_with(cx, |view, _| view.rows.0.borrow().base_handle.offset());
            assert_eq!(offset.y, px(-top));
        }
    }

    #[gpui::test]
    fn tab_scrolls_every_container_around_the_focused_element(cx: &mut TestAppContext) {
        let (view, cx) = ScrolledTabStops::window(1, cx, |view| {
            // Its end sticks out of what the inner container can scroll to.
            let field = div()
                .absolute()
                .top(px(380.))
                .left(px(300.))
                .size(px(40.))
                .track_focus(&view.stops[0]);
            div()
                .id("outer")
                .size(px(200.))
                .overflow_y_scroll()
                .track_scroll(&view.outer)
                .child(div().h(px(300.)))
                .child(
                    div()
                        .id("inner")
                        .size(px(100.))
                        .overflow_scroll()
                        .track_scroll(&view.inner)
                        .child(div().relative().size(px(400.)).child(field)),
                )
                .child(div().h(px(300.)))
                .into_any_element()
        });
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.inner.offset(), point(px(-240.), px(-300.)));
            assert_eq!(view.outer.offset(), point(px(0.), px(-220.)));
        });

        // The user can scroll away from the only tab stop, also after another Tab.
        cx.update(|window, cx| window.focus_next(cx));
        let outer = view.read_with(cx, |view, _| view.outer.clone());
        outer.set_offset(point(px(0.), px(0.)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert_eq!(outer.offset().y, px(0.));
    }

    #[gpui::test]
    fn tab_leaves_other_scroll_positions_alone(cx: &mut TestAppContext) {
        let (view, cx) = ScrolledTabStops::window(4, cx, |view| {
            div()
                .child(
                    div()
                        .id("outer")
                        .size(px(100.))
                        .overflow_y_scroll()
                        .track_scroll(&view.outer)
                        .child(view.column([40., 300., 40., 40.])),
                )
                .child(
                    div()
                        .id("inner")
                        .size(px(100.))
                        .overflow_y_scroll()
                        .track_scroll(&view.inner)
                        .child(div().h(px(500.))),
                )
                .into_any_element()
        });
        let outer = view.read_with(cx, |view, _| {
            view.inner.set_offset(point(px(0.), px(-150.)));
            view.outer.clone()
        });
        let next = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            outer.offset().y
        };
        assert_eq!(next(cx), px(0.));
        // The start of a row that is higher than the container.
        assert_eq!(next(cx), px(-40.));
        assert_eq!(next(cx), px(-280.));

        // The user can scroll away from the focused row.
        outer.set_offset(point(px(0.), px(-10.)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert_eq!(outer.offset().y, px(-10.));

        // It stays when the row fills the container.
        let stops = view.read_with(cx, |view, _| view.stops.clone());
        cx.update(|window, cx| window.focus(&stops[0], cx));
        outer.set_offset(point(px(0.), px(-100.)));
        assert_eq!(next(cx), px(-100.));

        // Only Tab scrolls.
        cx.update(|window, cx| {
            window.focus_next(cx);
            window.focus(&stops[3], cx);
        });
        cx.run_until_parked();
        assert_eq!(outer.offset().y, px(-100.));

        view.read_with(cx, |view, _| assert_eq!(view.inner.offset().y, px(-150.)));
    }
}
