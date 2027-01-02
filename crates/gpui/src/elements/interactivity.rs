use crate::elements::interactivity::tooltip::{
    ActiveTooltip, register_tooltip_mouse_handlers, set_tooltip_on_window,
};
use crate::{
    AbsoluteLength, Action, AnyDrag, AnyElement, AnyView, App, BackGestureEvent, Bounds,
    ClickEvent, CursorStyle, DispatchPhase, Display, Edges, Element, ElementId, Entity,
    ExternalDragPayload, ExternalDragPayloadSource, FileDropEvent, FocusHandle, Global,
    GlobalElementId, Hitbox, HitboxBehavior, HitboxId, InspectorElementId, IsZero, KeyContext,
    KeyDownEvent, KeyUpEvent, KeyboardButton, KeyboardClickEvent, LayoutId, ModifiersChangedEvent,
    MouseButton, MouseClickEvent, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MousePressureEvent, MouseUpEvent, OngoingScroll, Overflow, ParentElement, PinchEvent, Pixels,
    Point, Render, ScrollDelta, ScrollEvent, ScrollSource, SharedString, Size, Style,
    StyleRefinement, Styled, TextStyleRefinement, TooltipId, Visibility, Window, WindowControlArea,
    element::ElementBox,
    geometry::PrecisePixels,
    point, size,
    window::{ClipBounds, DeferredOpacityScope, ElementMouseListener},
};
use gpui_util::{ResultExt, collections::FxHashMap};
use refineable::Refineable;
use smallvec::SmallVec;
use std::{
    any::{Any, TypeId},
    cell::{Cell, RefCell},
    marker::PhantomData,
    mem,
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

pub(super) mod tooltip;
mod unpainted_hover;

const DRAG_THRESHOLD: f64 = 2.;
/// Enough for an element that scrolls under a still pointer in one frame and away in the next.
const MAX_HOVER_CORRECTIONS: u8 = 2;

pub(crate) struct GroupStyle {
    group: SharedString,
    style: ConditionalStyle,
}

type ConditionalStyle = ElementBox<StyleRefinement>;

impl Style {
    // Conditional styles are applied in order. A decoration-only hover takes
    // its width from the preceding state, which may have removed the line.
    fn refine(&mut self, refinement: &StyleRefinement) {
        let previous = self.text.underline;
        Refineable::refine(self, refinement);
        if let Some(line) = &mut self.text.underline
            && line.thickness.0.to_bits() == (-0.0_f32).to_bits()
        {
            line.thickness = previous.map_or(Pixels::ZERO, |line| line.thickness);
        }
    }
}

fn conditional_style(f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> ConditionalStyle {
    let style = f(StyleRefinement::default());
    ElementBox::new_with(|| style)
}

/// Which of an element's conditional styles apply, other than those for an active drag.
#[derive(Clone, Copy, Default, PartialEq)]
struct StyleConditions {
    in_focus: bool,
    focus: bool,
    focus_visible: bool,
    group_hover: bool,
    hover: bool,
    group_active: bool,
    active: bool,
}

impl StyleConditions {
    #[inline]
    fn is_empty(self) -> bool {
        !(self.in_focus
            || self.focus
            || self.focus_visible
            || self.group_hover
            || self.hover
            || self.group_active
            || self.active)
    }
}

/// Zero-sized marker selecting `Interactivity::base_style` directly when no conditional
/// or drag-over styles apply, avoiding allocating and refining a 1 KB `Style`.
struct BaseStyle;

trait StyleSource {
    fn display(&self, base: &StyleRefinement) -> Display;
    fn visibility(&self, base: &StyleRefinement) -> Visibility;
    fn overflow(&self, base: &StyleRefinement) -> Point<Overflow>;
    fn opacity(&self, base: &StyleRefinement) -> Option<f32>;
    fn mouse_cursor(&self, base: &StyleRefinement) -> Option<CursorStyle>;
    fn border_widths(&self, base: &StyleRefinement) -> Edges<AbsoluteLength>;
    fn allow_concurrent_scroll(&self, base: &StyleRefinement) -> bool;
    fn restrict_scroll_to_axis(&self, base: &StyleRefinement) -> bool;
    #[cfg(debug_assertions)]
    fn debug(&self, base: &StyleRefinement) -> bool;
    #[cfg(debug_assertions)]
    fn debug_below(&self, base: &StyleRefinement) -> bool;
    fn take_text(&mut self, base: &mut StyleRefinement) -> TextStyleRefinement;
    fn restore_text(&mut self, base: &mut StyleRefinement, text: TextStyleRefinement);
    fn clone_text(&self, base: &StyleRefinement) -> TextStyleRefinement;
    fn overflow_clip(
        &self,
        base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &Window,
    ) -> Option<ClipBounds>;
    fn paint_before_children(
        &self,
        base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> crate::window::PendingStylePaint;
}

impl StyleSource for Style {
    #[inline]
    fn display(&self, _base: &StyleRefinement) -> Display {
        self.display
    }

    #[inline]
    fn visibility(&self, _base: &StyleRefinement) -> Visibility {
        self.visibility
    }

    #[inline]
    fn overflow(&self, _base: &StyleRefinement) -> Point<Overflow> {
        self.overflow
    }

    #[inline]
    fn opacity(&self, _base: &StyleRefinement) -> Option<f32> {
        self.opacity
    }

    #[inline]
    fn mouse_cursor(&self, _base: &StyleRefinement) -> Option<CursorStyle> {
        self.mouse_cursor
    }

    #[inline]
    fn border_widths(&self, _base: &StyleRefinement) -> Edges<AbsoluteLength> {
        self.border_widths
    }

    #[inline]
    fn allow_concurrent_scroll(&self, _base: &StyleRefinement) -> bool {
        self.allow_concurrent_scroll
    }

    #[inline]
    fn restrict_scroll_to_axis(&self, _base: &StyleRefinement) -> bool {
        self.restrict_scroll_to_axis
    }

    #[cfg(debug_assertions)]
    #[inline]
    fn debug(&self, _base: &StyleRefinement) -> bool {
        self.debug
    }

    #[cfg(debug_assertions)]
    #[inline]
    fn debug_below(&self, _base: &StyleRefinement) -> bool {
        self.debug_below
    }

    #[inline]
    fn take_text(&mut self, _base: &mut StyleRefinement) -> TextStyleRefinement {
        mem::take(&mut self.text)
    }

    #[inline]
    fn restore_text(&mut self, _base: &mut StyleRefinement, text: TextStyleRefinement) {
        self.text = text;
    }

    #[inline]
    fn clone_text(&self, _base: &StyleRefinement) -> TextStyleRefinement {
        self.text.clone()
    }

    #[inline]
    fn overflow_clip(
        &self,
        _base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &Window,
    ) -> Option<ClipBounds> {
        window.overflow_clip(bounds, self)
    }

    #[inline]
    fn paint_before_children(
        &self,
        _base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> crate::window::PendingStylePaint {
        self.paint_before_children(bounds, window, cx)
    }
}

#[inline]
fn normalize_base_text_underline(text: &mut TextStyleRefinement) {
    if let Some(line) = &mut text.underline
        && line.thickness.0.to_bits() == (-0.0_f32).to_bits()
    {
        line.thickness = Pixels::ZERO;
    }
}

impl StyleSource for BaseStyle {
    #[inline]
    fn display(&self, base: &StyleRefinement) -> Display {
        base.display.unwrap_or(Display::Block)
    }

    #[inline]
    fn visibility(&self, base: &StyleRefinement) -> Visibility {
        base.visibility.unwrap_or(Visibility::Visible)
    }

    #[inline]
    fn overflow(&self, base: &StyleRefinement) -> Point<Overflow> {
        Point {
            x: base.overflow.x.unwrap_or(Overflow::Visible),
            y: base.overflow.y.unwrap_or(Overflow::Visible),
        }
    }

    #[inline]
    fn opacity(&self, base: &StyleRefinement) -> Option<f32> {
        base.opacity
    }

    #[inline]
    fn mouse_cursor(&self, base: &StyleRefinement) -> Option<CursorStyle> {
        base.mouse_cursor
    }

    #[inline]
    fn border_widths(&self, base: &StyleRefinement) -> Edges<AbsoluteLength> {
        Edges {
            top: base.border_widths.top.unwrap_or_default(),
            right: base.border_widths.right.unwrap_or_default(),
            bottom: base.border_widths.bottom.unwrap_or_default(),
            left: base.border_widths.left.unwrap_or_default(),
        }
    }

    #[inline]
    fn allow_concurrent_scroll(&self, base: &StyleRefinement) -> bool {
        base.allow_concurrent_scroll.unwrap_or(false)
    }

    #[inline]
    fn restrict_scroll_to_axis(&self, base: &StyleRefinement) -> bool {
        base.restrict_scroll_to_axis.unwrap_or(false)
    }

    #[cfg(debug_assertions)]
    #[inline]
    fn debug(&self, base: &StyleRefinement) -> bool {
        base.debug.unwrap_or(false)
    }

    #[cfg(debug_assertions)]
    #[inline]
    fn debug_below(&self, base: &StyleRefinement) -> bool {
        base.debug_below.unwrap_or(false)
    }

    #[inline]
    fn take_text(&mut self, base: &mut StyleRefinement) -> TextStyleRefinement {
        normalize_base_text_underline(&mut base.text);
        mem::take(&mut base.text)
    }

    #[inline]
    fn restore_text(&mut self, base: &mut StyleRefinement, text: TextStyleRefinement) {
        base.text = text;
    }

    #[inline]
    fn clone_text(&self, base: &StyleRefinement) -> TextStyleRefinement {
        let mut text = base.text.clone();
        normalize_base_text_underline(&mut text);
        text
    }

    #[inline]
    fn overflow_clip(
        &self,
        base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &Window,
    ) -> Option<ClipBounds> {
        window.overflow_clip_for_refinement(bounds, base)
    }

    #[inline]
    fn paint_before_children(
        &self,
        base: &StyleRefinement,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> crate::window::PendingStylePaint {
        base.paint_before_children(bounds, window, cx)
    }
}

/// A style resolved in an earlier phase of the frame, and the conditions it was resolved for.
struct ResolvedStyle {
    style: Style,
    conditions: StyleConditions,
    has_text_style: bool,
}

fn dispatch_drop_listeners(
    drop_listeners: &[(TypeId, DropListener)],
    can_drop_predicate: Option<&CanDropPredicate>,
    event: &MouseUpEvent,
    hitbox: &Hitbox,
    window: &mut Window,
    cx: &mut App,
) {
    if !hitbox.is_hovered(window) || !window.releases_drag(event.button) {
        return;
    }
    let Some(value) = cx.active_drag_value() else {
        return;
    };
    let drag_state_type = value.as_ref().type_id();
    let mut listeners = drop_listeners
        .iter()
        .filter(|(drop_state_type, _)| *drop_state_type == drag_state_type)
        .peekable();
    if listeners.peek().is_none() {
        return;
    }
    // A rejected drag stays active for the elements behind this one, until the release ends it.
    if let Some(predicate) = can_drop_predicate
        && cx.with_active_drag_hidden(|drag, cx| predicate(drag.value.as_ref(), window, cx))
            != Some(true)
    {
        return;
    }
    cx.dispatch_drag_drop(window, |value, window, cx| {
        for (_, listener) in listeners {
            listener(value, window, cx);
        }
        cx.stop_propagation();
    });
}

fn record_active_press(
    active_press: &Cell<Option<ActivePress>>,
    event: &MouseDownEvent,
    group_hovered: bool,
    element_hovered: bool,
    window: &mut Window,
) {
    active_press.set(Some(ActivePress {
        generation: window.mouse_press_generation,
        button: event.button,
        button_generation: window.button_press_generation(event.button),
        clicked: ElementClickedState {
            group: group_hovered,
            element: element_hovered,
        },
    }));
    window.refresh();
}

fn record_pending_mouse_down(
    pending_mouse_down: &RefCell<Option<PendingMouseDown>>,
    event: &MouseDownEvent,
    window: &mut Window,
) {
    let mut pending_mouse_down = pending_mouse_down.borrow_mut();
    let left_is_pending = pending_mouse_down.as_ref().is_some_and(|press| {
        press.event.button == MouseButton::Left
            && press.generation.is_some()
            && press.is_current(window)
    });
    if event.button == MouseButton::Left || !left_is_pending {
        *pending_mouse_down = Some(PendingMouseDown {
            event: event.clone(),
            generation: window.button_press_generation(event.button),
        });
        window.refresh();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_click_and_active_mouse_up(
    event: &MouseUpEvent,
    phase: DispatchPhase,
    hitbox: &Hitbox,
    pending_mouse_down: &RefCell<Option<PendingMouseDown>>,
    active_press: &Cell<Option<ActivePress>>,
    captured_mouse_down: &mut Option<MouseDownEvent>,
    click_listeners: &[ClickListener],
    aux_click_listeners: &[ClickListener],
    window: &mut Window,
    cx: &mut App,
) {
    match phase {
        // Clear pending press and active state during the capture phase,
        // so that it happens even if another event handler stops propagation.
        DispatchPhase::Capture => {
            if active_press.take().is_some() {
                window.refresh();
            }
            // A stopped release never reaches the bubble phase to take this.
            *captured_mouse_down = None;
            let mut pending_mouse_down = pending_mouse_down.borrow_mut();
            let Some(press) = pending_mouse_down.as_ref() else {
                return;
            };
            let is_current = press.is_current(window);
            if is_current
                && press.event.button != event.button
                && window.is_mouse_button_pressed(event.button)
            {
                return;
            }
            let press = pending_mouse_down.take();
            // Clear pending press outside hitbox so a moved element does not start a drag.
            // See https://github.com/zed-industries/zed/issues/24600
            // Drawing a frame ends the press once a drag starts, but the release
            // can come before that frame.
            if is_current && !cx.has_active_drag() && hitbox.is_hovered(window) {
                *captured_mouse_down = press.map(|press| press.event);
            }
            window.refresh();
        }
        // Fire click handlers during the bubble phase.
        DispatchPhase::Bubble => {
            if let Some(mouse_down) = captured_mouse_down.take() {
                let btn = mouse_down.button;

                let mouse_click = ClickEvent::Mouse(MouseClickEvent {
                    down: mouse_down,
                    up: event.clone(),
                });

                match btn {
                    MouseButton::Left => {
                        for listener in click_listeners {
                            listener(&mouse_click, window, cx);
                        }
                    }
                    MouseButton::Right | MouseButton::Middle | MouseButton::Navigate(_) => {
                        for listener in aux_click_listeners {
                            listener(&mouse_click, window, cx);
                        }
                    }
                }
            }
        }
    }
}

/// An event for when a drag is moving over this element, with the given state type.
pub struct DragMoveEvent<T> {
    /// The mouse move event that triggered this drag move event.
    pub event: MouseMoveEvent,

    /// The bounds of this element.
    pub bounds: Bounds<Pixels>,
    drag: PhantomData<T>,
    dragged_item: Arc<dyn Any>,
}

impl<T: 'static> DragMoveEvent<T> {
    /// Returns the drag state for this event.
    pub fn drag<'b>(&self, cx: &'b App) -> &'b T {
        cx.active_drag_value()
            .and_then(|value| value.downcast_ref::<T>())
            .expect("DragMoveEvent is only valid when the stored active drag is of the same type.")
    }

    /// An item that is about to be dropped.
    pub fn dragged_item(&self) -> &dyn Any {
        self.dragged_item.as_ref()
    }
}

impl Interactivity {
    #[track_caller]
    pub(crate) fn boxed() -> ElementBox<Self> {
        #[allow(unused_mut)]
        let mut interactivity = ElementBox::new_with(Self::default);
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            interactivity.source_location = Some(core::panic::Location::caller());
        }
        interactivity
    }

    #[inline]
    pub(super) fn is_plain(&self) -> bool {
        self.element_id.is_none()
            && self
                .interactive
                .as_deref()
                .is_none_or(InteractiveFields::is_plain)
    }

    #[inline]
    pub(super) fn has_conditional_styles(&self) -> bool {
        self.interactive().is_some_and(|interactive| {
            interactive.hover_style.is_some()
                || interactive.extra.as_deref().is_some_and(|extra| {
                    extra.focus_style.is_some()
                        || extra.in_focus_style.is_some()
                        || extra.focus_visible_style.is_some()
                        || extra.group_hover_style.is_some()
                        || extra.active_style.is_some()
                        || extra.group_active_style.is_some()
                })
        })
    }

    #[inline]
    pub(crate) fn take_a11y_synthetic_children(
        &mut self,
    ) -> Option<Box<dyn FnOnce(&mut crate::A11ySubtreeBuilder)>> {
        self.interactive
            .as_deref_mut()
            .and_then(|interactive| interactive.aria.as_deref_mut())
            .and_then(|aria| aria.synthetic_children.take())
    }

    #[inline]
    pub(crate) fn scroll_offset(&self) -> Option<&Rc<RefCell<Point<PrecisePixels>>>> {
        self.extra().and_then(|extra| extra.scroll_offset.as_ref())
    }

    #[inline]
    pub(crate) fn scroll_max(&self) -> Point<PrecisePixels> {
        self.extra()
            .map_or(Point::default(), |extra| extra.scroll_max)
    }

    #[inline]
    pub(crate) fn tracked_scroll_handle(&self) -> Option<&ScrollHandle> {
        self.extra()
            .and_then(|extra| extra.tracked_scroll_handle.as_ref())
    }

    #[inline]
    pub(crate) fn set_tracked_scroll_handle(&mut self, handle: ScrollHandle) {
        self.extra_mut().tracked_scroll_handle = Some(handle);
    }

    #[inline]
    pub(super) fn set_uniform_scroll_max_y(&mut self, max_y: PrecisePixels) {
        self.extra_mut().uniform_scroll_max_y = Some(max_y);
    }

    #[inline]
    pub(super) fn has_hover_listener(&self) -> bool {
        self.extra()
            .is_some_and(|extra| extra.hover_listener.is_some())
    }

    #[inline]
    pub(super) fn take_hover_listener(
        &mut self,
    ) -> Option<Box<dyn Fn(&bool, &mut Window, &mut App)>> {
        self.extra_opt_mut()
            .and_then(|extra| extra.hover_listener.take())
    }

    #[inline]
    pub(super) fn set_hover_listener(
        &mut self,
        listener: Box<dyn Fn(&bool, &mut Window, &mut App)>,
    ) {
        self.extra_mut().hover_listener = Some(listener);
    }

    /// Create an `Interactivity`, capturing the caller location in debug mode.
    #[cfg(any(feature = "inspector", debug_assertions))]
    #[track_caller]
    pub fn new() -> Interactivity {
        Interactivity {
            source_location: Some(core::panic::Location::caller()),
            ..Default::default()
        }
    }

    /// Create an `Interactivity`, capturing the caller location in debug mode.
    #[cfg(not(any(feature = "inspector", debug_assertions)))]
    pub fn new() -> Interactivity {
        Interactivity::default()
    }

    /// Gets the source location of construction. Returns `None` when not in debug mode.
    pub fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        #[cfg(any(feature = "inspector", debug_assertions))]
        {
            self.source_location
        }

        #[cfg(not(any(feature = "inspector", debug_assertions)))]
        {
            None
        }
    }

    /// Bind the given callback to the mouse down event for the given mouse button, during the bubble phase.
    /// The imperative API equivalent of [`InteractiveElement::on_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to the view state from this callback.
    pub fn on_mouse_down(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseDownEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == button
                        && hitbox.id.is_hovered(window)
                    {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The imperative API equivalent of [`InteractiveElement::capture_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_any_mouse_down(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseDownEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture && hitbox.id.is_hovered(window) {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse down event for any button, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_any_mouse_down(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseDownEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble && hitbox.id.is_hovered(window) {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse pressure event, during the bubble phase
    /// the imperative API equivalent to [`InteractiveElement::on_mouse_pressure`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_pressure(
        &mut self,
        listener: impl Fn(&MousePressureEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut().mouse_listeners.push(
            ElementMouseListener::new::<MousePressureEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx)
                    }
                },
            ),
        );
    }

    /// Bind the given callback to the mouse pressure event, during the capture phase
    /// the imperative API equivalent to [`InteractiveElement::on_mouse_pressure`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_mouse_pressure(
        &mut self,
        listener: impl Fn(&MousePressureEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut().mouse_listeners.push(
            ElementMouseListener::new::<MousePressureEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx)
                    }
                },
            ),
        );
    }

    /// Bind the given callback to the mouse up event for the given button, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_up(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseUpEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == button
                        && hitbox.id.is_hovered(window)
                    {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse up event for any button, during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_any_mouse_up(
        &mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseUpEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture && hitbox.id.is_hovered(window) {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse up event for any button, during the bubble phase.
    /// The imperative API equivalent to [`Interactivity::on_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_any_mouse_up(
        &mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseUpEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble && hitbox.id.is_hovered(window) {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse down event, on any button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_down_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_down_out(
        &mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseDownEvent>(
                move |event, phase, hitbox, window, cx| {
                    let position = window.mouse_position();
                    if phase == DispatchPhase::Capture
                        && !window.has_active_prompt()
                        && !hitbox.contains(position)
                    {
                        (listener)(event, window, cx)
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse up event, for the given button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_up_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_up_out(
        &mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseUpEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture
                        && event.button == button
                        && !hitbox.id.is_hovered(window)
                    {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse move event, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_move(
        &mut self,
        listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseMoveEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble && hitbox.id.is_hovered(window) {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse exit event, during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_mouse_exit`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_mouse_exit(
        &mut self,
        listener: impl Fn(&MouseExitEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseExitEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// Bind the given callback to [`FileDropEvent::Exited`] when a platform file drag
    /// leaves this element's window while the element is hovered.
    ///
    /// This is a window-local exit event, not notification that the platform drag session ended.
    /// The imperative API equivalent to [`InteractiveElement::on_file_drop_exit`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_file_drop_exit(
        &mut self,
        listener: impl Fn(&FileDropEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<FileDropEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && matches!(event, FileDropEvent::Exited)
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// Bind the given callback to the mouse drag event of the given type. Note that this
    /// will be called for all move events, inside or outside of this element, as long as the
    /// drag was started with this element under the mouse. Useful for implementing draggable
    /// UIs that don't conform to a drag and drop style interaction, like resizing.
    /// The imperative API equivalent to [`InteractiveElement::on_drag_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drag_move<T>(
        &mut self,
        listener: impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static,
    ) where
        T: 'static,
    {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<MouseMoveEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture
                        && let Some(value) = cx.active_drag_value()
                        && value.is::<T>()
                    {
                        (listener)(
                            &DragMoveEvent {
                                event: event.clone(),
                                bounds: hitbox.bounds,
                                drag: PhantomData,
                                dragged_item: Arc::clone(value),
                            },
                            window,
                            cx,
                        );
                    }
                },
            ));
    }

    /// Bind the given callback to scroll events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_scroll`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_scroll(&mut self, listener: impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<ScrollEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble && hitbox.id.should_handle_scroll(window) {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// The former name of [`Interactivity::on_scroll`].
    #[deprecated(since = "0.3.0", note = "renamed to `on_scroll`")]
    pub fn on_scroll_wheel(
        &mut self,
        listener: impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static,
    ) {
        self.on_scroll(listener);
    }

    /// Bind the given callback to pinch gesture events during the bubble phase.
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_pinch(&mut self, listener: impl Fn(&PinchEvent, &mut Window, &mut App) + 'static) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<PinchEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx);
                    }
                },
            ));
    }

    /// Bind the given callback to back-navigation gestures that start over this element.
    /// The imperative API equivalent to [`InteractiveElement::on_back_gesture`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_back_gesture(
        &mut self,
        listener: impl Fn(&BackGestureEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<BackGestureEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.id.is_hovered_ignoring_last_input(window)
                    {
                        (listener)(event, window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                },
            ));
    }

    /// Bind the given callback to pinch gesture events during the capture phase.
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_pinch(
        &mut self,
        listener: impl Fn(&PinchEvent, &mut Window, &mut App) + 'static,
    ) {
        self.interactive_mut()
            .mouse_listeners
            .push(ElementMouseListener::new::<PinchEvent>(
                move |event, phase, hitbox, window, cx| {
                    if phase == DispatchPhase::Capture {
                        if hitbox.id.is_hovered_ignoring_last_input(window) {
                            (listener)(event, window, cx);
                        }
                    } else {
                        cx.propagate();
                    }
                },
            ));
    }

    /// Bind the given callback to an action dispatch during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_action<A: Action>(
        &mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut().action_listeners.push((
            TypeId::of::<A>(),
            Box::new(move |action, phase, window, cx| {
                let action = action.as_any().downcast_ref().unwrap();
                if phase == DispatchPhase::Capture {
                    (listener)(action, window, cx)
                } else {
                    cx.propagate();
                }
            }),
        ));
    }

    /// Bind the given callback to an action dispatch during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    #[track_caller]
    #[inline(always)]
    pub fn on_action<A: Action>(&mut self, listener: impl Fn(&A, &mut Window, &mut App) + 'static) {
        self.keyboard_mut().action_listeners.push((
            TypeId::of::<A>(),
            Box::new(move |action, phase, window, cx| {
                let action = action.as_any().downcast_ref().unwrap();
                if phase == DispatchPhase::Bubble {
                    (listener)(action, window, cx)
                }
            }),
        ));
    }

    /// Bind the given callback to an action dispatch, based on a dynamic action parameter
    /// instead of a type parameter. Useful for component libraries that want to expose
    /// action bindings to their users. The parameter determines the action type;
    /// the listener receives the action that was dispatched.
    /// The imperative API equivalent to [`InteractiveElement::on_boxed_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_boxed_action(
        &mut self,
        action: &dyn Action,
        listener: impl Fn(&dyn Action, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut().action_listeners.push((
            action.as_any().type_id(),
            Box::new(move |action, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    (listener)(action, window, cx)
                }
            }),
        ));
    }

    /// Bind the given callback to key down events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_key_down(
        &mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut()
            .key_down_listeners
            .push(key_listener(DispatchPhase::Bubble, listener));
    }

    /// Bind the given callback to key down events during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::capture_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_key_down(
        &mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut()
            .key_down_listeners
            .push(key_listener(DispatchPhase::Capture, listener));
    }

    /// Bind the given callback to key up events during the bubble phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_key_up(&mut self, listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static) {
        self.keyboard_mut()
            .key_up_listeners
            .push(key_listener(DispatchPhase::Bubble, listener));
    }

    /// Bind the given callback to key up events during the capture phase.
    /// The imperative API equivalent to [`InteractiveElement::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn capture_key_up(
        &mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut()
            .key_up_listeners
            .push(key_listener(DispatchPhase::Capture, listener));
    }

    /// Bind the given callback to modifiers changing events.
    /// The imperative API equivalent to [`InteractiveElement::on_modifiers_changed`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_modifiers_changed(
        &mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) {
        self.keyboard_mut()
            .modifiers_changed_listeners
            .push(Box::new(listener));
    }

    /// Bind the given callback to drop events of the given type, whether or not the drag started on this element.
    /// The imperative API equivalent to [`InteractiveElement::on_drop`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drop<T: 'static>(&mut self, listener: impl Fn(&T, &mut Window, &mut App) + 'static) {
        self.drag_drop_mut().drop_listeners.push((
            TypeId::of::<T>(),
            Box::new(move |dragged_value, window, cx| {
                listener(dragged_value.downcast_ref().unwrap(), window, cx);
            }),
        ));
    }

    /// Use the given predicate to determine whether or not a drop event should be dispatched to this element.
    /// The imperative API equivalent to [`InteractiveElement::can_drop`].
    pub fn can_drop(
        &mut self,
        predicate: impl Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static,
    ) {
        self.drag_drop_mut().can_drop_predicate = Some(Box::new(predicate));
    }

    /// Bind the given callback to click events of this element.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    #[inline(always)]
    pub fn on_click(&mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static)
    where
        Self: Sized,
    {
        self.interactive_mut()
            .click_listeners
            .push(Rc::new(listener));
    }

    /// Bind the given callback to non-primary click events of this element.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_aux_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_aux_click(&mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static)
    where
        Self: Sized,
    {
        self.extra_mut().aux_click_listeners.push(Rc::new(listener));
    }

    /// On drag initiation, this callback will be used to create a new view to render the dragged value for a
    /// drag and drop operation. This API should also be used as the equivalent of 'on drag start' with
    /// the [`Self::on_drag_move`] API.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_drag`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_drag<T, W>(
        &mut self,
        value: T,
        constructor: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) where
        Self: Sized,
        T: 'static,
        W: 'static + Render,
    {
        let drag_drop = self.drag_drop_mut();
        debug_assert!(
            drag_drop.drag_listener.is_none(),
            "calling on_drag more than once on the same element is not supported"
        );
        drag_drop.drag_listener = Some(DragListener {
            value: Arc::new(value),
            render: Box::new(move |value, offset, window, cx| {
                constructor(value.downcast_ref().unwrap(), offset, window, cx).into()
            }),
            external_payload: None,
        });
    }

    /// Registers a callback resolving a payload to offer the platform if a drag started by this
    /// element leaves the window. It is invoked at most once per drag gesture, when the pointer
    /// exits the viewport. Must be called after [`Self::on_drag`], with the same dragged value
    /// type `T`.
    pub fn external_drag_payload<T>(
        &mut self,
        resolver: impl Fn(&T, &mut Window, &mut App) -> Option<ExternalDragPayload> + 'static,
    ) where
        Self: Sized,
        T: 'static,
    {
        let Some(drag_listener) = self
            .interactive
            .as_deref_mut()
            .and_then(|interactive| interactive.drag_drop.as_mut())
            .and_then(|drag| drag.drag_listener.as_mut())
        else {
            debug_assert!(false, "external_drag_payload must be called after on_drag");
            return;
        };
        debug_assert!(
            drag_listener.value.as_ref().type_id() == TypeId::of::<T>(),
            "external_drag_payload must use the same dragged value type as on_drag"
        );
        debug_assert!(
            drag_listener.external_payload.is_none(),
            "calling external_drag_payload more than once on the same element is not supported"
        );
        drag_listener.external_payload = Some(Box::new(move |value, window, cx| {
            resolver(value.downcast_ref::<T>()?, window, cx)
        }));
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    /// Transitions caused by layout changes under a stationary mouse also invoke the callback.
    /// Touch input doesn't hover elements.
    ///
    /// By default, keyboard input suppresses hover until the next mouse move or mouse down. Set
    /// [`HoverListenerMode::InputModalityIndependent`] with [`Self::hover_listener_mode`] to
    /// continue hit-testing hover after keyboard input. Touch input ends hover and never starts it.
    /// The imperative API equivalent to [`StatefulInteractiveElement::on_hover`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    pub fn on_hover(&mut self, listener: impl Fn(&bool, &mut Window, &mut App) + 'static)
    where
        Self: Sized,
    {
        let extra = self.extra_mut();
        debug_assert!(
            extra.hover_listener.is_none(),
            "calling on_hover more than once on the same element is not supported"
        );
        extra.hover_listener = Some(Box::new(listener));
    }

    /// Sets how [`Self::on_hover`] responds to key presses while the mouse is stationary.
    /// This affects only the hover listener, not hover styles or tooltips. The imperative API
    /// equivalent to [`StatefulInteractiveElement::hover_listener_mode`].
    pub fn hover_listener_mode(&mut self, mode: HoverListenerMode)
    where
        Self: Sized,
    {
        self.extra_mut().hover_listener_mode = mode;
    }

    /// Constructs a tooltip when the element is hovered or long-pressed.
    /// The imperative API equivalent to [`StatefulInteractiveElement::tooltip`].
    pub fn tooltip(&mut self, build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static)
    where
        Self: Sized,
    {
        let extra = self.extra_mut();
        debug_assert!(
            extra.tooltip_builder.is_none(),
            "calling tooltip more than once on the same element is not supported"
        );
        extra.tooltip_builder = Some(TooltipBuilder {
            build: Rc::new(build_tooltip),
            hoverable: false,
        });
    }

    /// Constructs a tooltip when the element is hovered or long-pressed.
    /// The tooltip itself is also hoverable and won't disappear when the user moves the mouse into
    /// the tooltip. The imperative API equivalent to [`StatefulInteractiveElement::hoverable_tooltip`].
    pub fn hoverable_tooltip(
        &mut self,
        build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) where
        Self: Sized,
    {
        let extra = self.extra_mut();
        debug_assert!(
            extra.tooltip_builder.is_none(),
            "calling tooltip more than once on the same element is not supported"
        );
        extra.tooltip_builder = Some(TooltipBuilder {
            build: Rc::new(build_tooltip),
            hoverable: true,
        });
    }

    /// Sets the delay before this element's tooltip is shown on hover.
    ///
    /// Touch long presses show the tooltip immediately once the gesture is recognized.
    /// The imperative API equivalent to [`StatefulInteractiveElement::tooltip_show_delay`].
    pub fn tooltip_show_delay(&mut self, delay: Duration) {
        self.extra_mut().tooltip_show_delay = Some(delay);
    }

    /// Block the mouse from all interactions with elements behind this element's hitbox. Typically
    /// `block_mouse_except_scroll` should be preferred.
    ///
    /// The imperative API equivalent to [`InteractiveElement::occlude`]
    pub fn occlude_mouse(&mut self) {
        self.interactive_mut().hitbox_behavior = HitboxBehavior::BlockMouse;
    }

    /// Set the bounds of this element as a window control area for the platform window.
    /// The imperative API equivalent to [`InteractiveElement::window_control_area`]
    pub fn window_control_area(&mut self, area: WindowControlArea) {
        self.extra_mut().window_control = Some(area);
    }

    /// Block non-scroll mouse interactions with elements behind this element's hitbox.
    /// The imperative API equivalent to [`InteractiveElement::block_mouse_except_scroll`].
    ///
    /// See [`Hitbox::is_hovered`] for details.
    pub fn block_mouse_except_scroll(&mut self) {
        self.interactive_mut().hitbox_behavior = HitboxBehavior::BlockMouseExceptScroll;
    }
}

/// A trait for elements that want to use the standard GPUI event handlers that don't
/// require any state.
pub trait InteractiveElement: Sized {
    /// Retrieve the interactivity state associated with this element
    fn interactivity(&mut self) -> &mut Interactivity;

    /// Assign this element to a group of elements that can be styled together
    fn group(mut self, group: impl Into<SharedString>) -> Self {
        self.interactivity().extra_mut().group = Some(group.into());
        self
    }

    /// Assign this element an ID, so that it can be used with interactivity
    fn id(mut self, id: impl Into<ElementId>) -> Stateful<Self> {
        self.interactivity().element_id = Some(id.into());

        Stateful { element: self }
    }

    /// Track a focus handle so this element can apply its focused styles.
    ///
    /// To configure tab navigation, set [`FocusHandle::tab_index`] and
    /// [`FocusHandle::tab_stop`] on the handle before passing it in.
    fn track_focus(mut self, focus_handle: &FocusHandle) -> Self {
        let interactivity = self.interactivity();
        interactivity.interactive_mut().focusable = true;
        interactivity.extra_mut().tracked_focus_handle = Some(focus_handle.clone());
        self
    }

    /// Sets whether Tab can reach this stateful, focusable element.
    ///
    /// A skipped element keeps its position in the tab order. For example, you can
    /// focus a skipped tab group container programmatically and call
    /// [`Window::focus_next`] to move focus to the first tab stop inside it.
    ///
    /// For an element using [`Self::track_focus`], use [`FocusHandle::tab_stop`].
    fn tab_stop(mut self, tab_stop: bool) -> Self {
        let interactive = self.interactivity().interactive_mut();
        interactive.tab_stop = tab_stop;
        interactive.skips_tab = !tab_stop;
        self
    }

    /// Sets the tab index and makes this stateful element a tab stop unless it
    /// tracks a focus handle or [`Self::tab_stop`] turned that off.
    ///
    /// With [`Self::track_focus`], use [`FocusHandle::tab_index`] to set the
    /// index and [`FocusHandle::tab_stop`] to enable tab navigation. This method
    /// still sets the group's index when paired with [`Self::tab_group`].
    fn tab_index(mut self, index: isize) -> Self {
        let interactive = self.interactivity().interactive_mut();
        interactive.focusable = true;
        interactive.tab_index = Some(index);
        interactive.tab_stop = !interactive.skips_tab;
        self
    }

    /// Designate this div as a "tab group". Tab groups have their own location in the tab-index order,
    /// but for children of the tab group, the tab index is reset to 0. This can be useful for swapping
    /// the order of tab stops within the group, without having to renumber all the tab stops in the whole
    /// application.
    fn tab_group(mut self) -> Self {
        let interactive = self.interactivity().interactive_mut();
        interactive.tab_group = true;
        if interactive.tab_index.is_none() {
            interactive.tab_index = Some(0);
        }
        self
    }

    /// Set the keymap context for this element. This will be used to determine
    /// which action to dispatch from the keymap.
    fn key_context<C, E>(mut self, key_context: C) -> Self
    where
        C: TryInto<KeyContext, Error = E>,
        E: std::fmt::Display,
    {
        if let Some(key_context) = key_context.try_into().log_err() {
            self.interactivity().keyboard_mut().key_context = Some(key_context);
        }
        self
    }

    /// Apply the given style to this element when the mouse hovers over it
    fn hover(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self {
        let interactivity = self.interactivity();
        debug_assert!(
            interactivity
                .interactive()
                .is_none_or(|interactive| interactive.hover_style.is_none()),
            "hover style already set"
        );
        let base = interactivity.base_style.text.underline;
        interactivity.interactive_mut().hover_style = Some(conditional_style(|mut style| {
            let Some(line) = base.filter(|line| line.thickness > Pixels::ZERO) else {
                return f(style);
            };
            // underline() upgrades either zero to 1px. Reserve negative zero
            // for a width omitted by the callback; explicit removal writes +0.
            let mut seed = line;
            seed.thickness = Pixels(-0.0);
            style.text.underline = Some(seed);
            let mut style = f(style);
            if style
                .text
                .underline
                .is_some_and(|hover| hover == seed && hover.thickness.0.is_sign_negative())
            {
                style.text.underline = None;
            }
            style
        }));
        self
    }

    /// Apply the given style to this element when the mouse hovers over a group member
    fn group_hover(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity().extra_mut().group_hover_style = Some(GroupStyle {
            group: group_name.into(),
            style: conditional_style(f),
        });
        self
    }

    /// Bind the given callback to the mouse down event for the given mouse button.
    /// The fluent API equivalent to [`Interactivity::on_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to the view state from this callback.
    #[inline(always)]
    fn on_mouse_down(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_down(button, listener);
        self
    }

    /// Set a key that can be used to look up this element's bounds
    /// in the [`crate::VisualTestContext::debug_bounds`] map.
    ///
    /// Selectors are only recorded in debug builds with the `test-support`
    /// feature. Elsewhere this is a no-op, so `test-support` can stay enabled
    /// in release builds without the per-frame cost.
    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    fn debug_selector(mut self, f: impl FnOnce() -> String) -> Self {
        self.interactivity().extra_mut().debug_selector = Some(f());
        self
    }

    /// Set a key that can be used to look up this element's bounds
    /// in the [`crate::VisualTestContext::debug_bounds`] map.
    ///
    /// Selectors are only recorded in debug builds with the `test-support`
    /// feature. Elsewhere this is a no-op, so `test-support` can stay enabled
    /// in release builds without the per-frame cost.
    #[cfg(not(any(test, all(debug_assertions, feature = "test-support"))))]
    #[inline]
    fn debug_selector(self, _: impl FnOnce() -> String) -> Self {
        self
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_any_mouse_down(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_any_mouse_down(listener);
        self
    }

    /// Bind the given callback to the mouse down event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::on_any_mouse_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_any_mouse_down(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_any_mouse_down(listener);
        self
    }

    /// Bind the given callback to the mouse up event for the given button, during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_up(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_up(button, listener);
        self
    }

    /// Bind the given callback to the mouse up event for any button, during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_any_mouse_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_any_mouse_up(
        mut self,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_any_mouse_up(listener);
        self
    }

    /// Bind the given callback to the mouse pressure event, during the bubble phase
    /// the fluent API equivalent to [`Interactivity::on_mouse_pressure`]
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_pressure(
        mut self,
        listener: impl Fn(&MousePressureEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_pressure(listener);
        self
    }

    /// Bind the given callback to the mouse pressure event, during the capture phase
    /// the fluent API equivalent to [`Interactivity::on_mouse_pressure`]
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_mouse_pressure(
        mut self,
        listener: impl Fn(&MousePressureEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_mouse_pressure(listener);
        self
    }

    /// Bind the given callback to the mouse down event, on any button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The fluent API equivalent to [`Interactivity::on_mouse_down_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_down_out(
        mut self,
        listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_down_out(listener);
        self
    }

    /// Bind the given callback to the mouse up event, for the given button, during the capture phase,
    /// when the mouse is outside of the bounds of this element.
    /// The fluent API equivalent to [`Interactivity::on_mouse_up_out`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_up_out(
        mut self,
        button: MouseButton,
        listener: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_up_out(button, listener);
        self
    }

    /// Bind the given callback to the mouse move event, during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_mouse_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_move(
        mut self,
        listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_move(listener);
        self
    }

    /// Bind the given callback to the mouse exit event, during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_mouse_exit`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_mouse_exit(
        mut self,
        listener: impl Fn(&MouseExitEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_mouse_exit(listener);
        self
    }

    /// Bind the given callback to [`FileDropEvent::Exited`] when a platform file drag
    /// leaves this element's window while the element is hovered.
    ///
    /// This is a window-local exit event, not notification that the platform drag session ended.
    /// The fluent API equivalent to [`Interactivity::on_file_drop_exit`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_file_drop_exit(
        mut self,
        listener: impl Fn(&FileDropEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_file_drop_exit(listener);
        self
    }

    /// Bind the given callback to the mouse drag event of the given type. Note that this
    /// will be called for all move events, inside or outside of this element, as long as the
    /// drag was started with this element under the mouse. Useful for implementing draggable
    /// UIs that don't conform to a drag and drop style interaction, like resizing.
    /// The fluent API equivalent to [`Interactivity::on_drag_move`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drag_move<T: 'static>(
        mut self,
        listener: impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_drag_move(listener);
        self
    }

    /// Bind the given callback to scroll events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_scroll`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_scroll(
        mut self,
        listener: impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_scroll(listener);
        self
    }

    /// The former name of [`InteractiveElement::on_scroll`].
    #[deprecated(since = "0.3.0", note = "renamed to `on_scroll`")]
    fn on_scroll_wheel(
        self,
        listener: impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_scroll(listener)
    }

    /// Bind the given callback to pinch gesture events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_pinch`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_pinch(mut self, listener: impl Fn(&PinchEvent, &mut Window, &mut App) + 'static) -> Self {
        self.interactivity().on_pinch(listener);
        self
    }

    /// Bind the given callback to back-navigation gestures that start over this
    /// element, such as the iOS swipe from the leading screen edge. The innermost
    /// element with a back listener claims the gesture and receives every phase.
    /// The fluent API equivalent to [`Interactivity::on_back_gesture`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_back_gesture(
        mut self,
        listener: impl Fn(&BackGestureEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_back_gesture(listener);
        self
    }

    /// Bind the given callback to pinch gesture events during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_pinch`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_pinch(
        mut self,
        listener: impl Fn(&PinchEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_pinch(listener);
        self
    }
    /// Capture the given action, before normal action dispatch can fire.
    /// The fluent API equivalent to [`Interactivity::capture_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_action<A: Action>(
        mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_action(listener);
        self
    }

    /// Bind the given callback to an action dispatch during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    #[track_caller]
    #[inline(always)]
    fn on_action<A: Action>(
        mut self,
        listener: impl Fn(&A, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_action(listener);
        self
    }

    /// Bind the given callback to an action dispatch, based on a dynamic action parameter
    /// instead of a type parameter. Useful for component libraries that want to expose
    /// action bindings to their users. The parameter determines the action type;
    /// the listener receives the action that was dispatched.
    /// The fluent API equivalent to [`Interactivity::on_boxed_action`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_boxed_action(
        mut self,
        action: &dyn Action,
        listener: impl Fn(&dyn Action, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_boxed_action(action, listener);
        self
    }

    /// Bind the given callback to key down events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_key_down(
        mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_key_down(listener);
        self
    }

    /// Bind the given callback to key down events during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_key_down`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_key_down(
        mut self,
        listener: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_key_down(listener);
        self
    }

    /// Bind the given callback to key up events during the bubble phase.
    /// The fluent API equivalent to [`Interactivity::on_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_key_up(
        mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_key_up(listener);
        self
    }

    /// Bind the given callback to key up events during the capture phase.
    /// The fluent API equivalent to [`Interactivity::capture_key_up`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn capture_key_up(
        mut self,
        listener: impl Fn(&KeyUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().capture_key_up(listener);
        self
    }

    /// Bind the given callback to modifiers changing events.
    /// The fluent API equivalent to [`Interactivity::on_modifiers_changed`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    #[inline(always)]
    fn on_modifiers_changed(
        mut self,
        listener: impl Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_modifiers_changed(listener);
        self
    }

    /// Apply the given style when the given data type is dragged over this element
    fn drag_over<S: 'static>(
        mut self,
        f: impl 'static + Fn(StyleRefinement, &S, &mut Window, &mut App) -> StyleRefinement,
    ) -> Self {
        self.interactivity().drag_drop_mut().drag_over_styles.push((
            TypeId::of::<S>(),
            Box::new(move |currently_dragged: &dyn Any, window, cx| {
                f(
                    StyleRefinement::default(),
                    currently_dragged.downcast_ref::<S>().unwrap(),
                    window,
                    cx,
                )
            }),
        ));
        self
    }

    /// Apply the given style when the given data type is dragged over this element's group
    fn group_drag_over<S: 'static>(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self {
        self.interactivity()
            .drag_drop_mut()
            .group_drag_over_styles
            .push((
                TypeId::of::<S>(),
                GroupStyle {
                    group: group_name.into(),
                    style: conditional_style(f),
                },
            ));
        self
    }

    /// Bind the given callback to drop events of the given type, whether or not the drag started on this element.
    /// The fluent API equivalent to [`Interactivity::on_drop`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drop<T: 'static>(
        mut self,
        listener: impl Fn(&T, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.interactivity().on_drop(listener);
        self
    }

    /// Use the given predicate to determine whether or not a drop event should be dispatched to this element.
    /// The fluent API equivalent to [`Interactivity::can_drop`].
    fn can_drop(
        mut self,
        predicate: impl Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static,
    ) -> Self {
        self.interactivity().can_drop(predicate);
        self
    }

    /// Block the mouse from all interactions with elements behind this element's hitbox. Typically
    /// `block_mouse_except_scroll` should be preferred.
    /// The fluent API equivalent to [`Interactivity::occlude_mouse`].
    fn occlude(mut self) -> Self {
        self.interactivity().occlude_mouse();
        self
    }

    /// Set the bounds of this element as a window control area for the platform window.
    /// The fluent API equivalent to [`Interactivity::window_control_area`].
    fn window_control_area(mut self, area: WindowControlArea) -> Self {
        self.interactivity().window_control_area(area);
        self
    }

    /// Block non-scroll mouse interactions with elements behind this element's hitbox.
    /// The fluent API equivalent to [`Interactivity::block_mouse_except_scroll`].
    ///
    /// See [`Hitbox::is_hovered`] for details.
    fn block_mouse_except_scroll(mut self) -> Self {
        self.interactivity().block_mouse_except_scroll();
        self
    }

    /// Set the given styles to be applied when this element, specifically, is focused.
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn focus(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().extra_mut().focus_style = Some(conditional_style(f));
        self
    }

    /// Set the given styles to be applied when this element is inside another element that is focused.
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn in_focus(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().extra_mut().in_focus_style = Some(conditional_style(f));
        self
    }

    /// Set the given styles to be applied when this element is focused via keyboard navigation.
    /// This is similar to CSS's `:focus-visible` pseudo-class - it only applies when the element
    /// is focused AND the user is navigating via keyboard (not mouse clicks).
    /// Requires that the element is focusable. Elements can be made focusable using [`InteractiveElement::track_focus`].
    fn focus_visible(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().extra_mut().focus_visible_style = Some(conditional_style(f));
        self
    }
}

/// A trait for elements that want to use the standard GPUI interactivity features
/// that require state.
pub trait StatefulInteractiveElement: InteractiveElement {
    /// Set the accessible role for this element.
    ///
    /// See the [accessibility guide](https://gpui.rs/docs/app/accessibility/) for an overview.
    fn role(mut self, role: accesskit::Role) -> Self {
        debug_assert!(
            role != accesskit::Role::GenericContainer,
            "GenericContainer is filtered out of the a11y tree and has no effect"
        );
        self.interactivity().aria_mut().override_role = Some(role);
        self
    }

    /// Set the author-provided identifier exposed to accessibility clients.
    ///
    /// Unlike the GPUI element ID, this value is visible outside the process.
    /// Keep it stable and unique within its accessibility tree.
    /// AccessKit maps it to platform identifiers where supported, including
    /// UIA `AutomationId` on Windows, `AXIdentifier` on macOS, and AT-SPI
    /// `AccessibleId` on Linux stacks whose deployed adapter exposes it.
    fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().author_id = Some(id.into());
        self
    }

    /// Set the accessible label for this element.
    fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().label = Some(label.into());
        self
    }

    /// Set the accessible description for this element. Unlike the label (which
    /// names the element), the description provides supplementary information
    /// that assistive technology announces after the name, role, and value -
    /// for example a settings subtitle or a hint.
    fn aria_description(mut self, description: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().description = Some(description.into());
        self
    }

    /// Set the keyboard shortcut(s) that activate this element, announced by
    /// assistive technology (maps to AccessKit's `keyboard_shortcut`).
    ///
    /// Note that this does not create a keymap. It simply instructs assistive
    /// technology what the keymap is.
    fn aria_keyshortcuts(mut self, keyshortcuts: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().keyshortcuts = Some(keyshortcuts.into());
        self
    }

    /// Report this element as the focused node in the accessibility tree,
    /// overriding the element that holds real keyboard focus — but only while
    /// one of its ancestors actually holds focus.
    ///
    /// This implements the `aria-activedescendant` pattern for composite
    /// widgets that keep keyboard focus on a container (e.g. a menu or
    /// listbox) while a child is "selected": set this on the selected child so
    /// assistive technology announces and highlights it as focused.
    ///
    /// The element must also have a [`role`][Self::role] (and an id) so it
    /// produces an accessibility node. Unlike the web's container-side
    /// `aria-activedescendant`, this is set on the descendant; GPUI honors it
    /// only when a focused ancestor is present in the tree, so it is safe to
    /// set unconditionally on the selected child — if the container isn't
    /// focused, the claim is ignored.
    fn aria_active_descendant(mut self) -> Self {
        self.interactivity()
            .aria_mut()
            .report_active_descendant_focus = true;
        self
    }

    /// Contribute synthetic accessibility nodes — nodes that don't correspond
    /// to any element — as children of this element's a11y node. For example,
    /// text runs describing an editor's text content.
    ///
    /// The closure is called after this element is prepainted, and only if it
    /// contributed a node to the accessibility tree (i.e. it has an id and a
    /// [`role`][StatefulInteractiveElement::role]).
    ///
    /// See [`Element::a11y_synthetic_children`] for details.
    fn a11y_synthetic_children(
        mut self,
        f: impl FnOnce(&mut crate::A11ySubtreeBuilder) + 'static,
    ) -> Self {
        self.interactivity().aria_mut().synthetic_children = Some(Box::new(f));
        self
    }

    /// Set the selected state for this element.
    fn aria_selected(mut self, selected: bool) -> Self {
        self.interactivity().aria_mut().selected = Some(selected);
        self
    }

    /// Mark this element as disabled for assistive technology.
    ///
    /// Note that this does not block input events or focus on its own; it only
    /// reports the disabled state in the accessibility tree.
    fn aria_disabled(mut self, disabled: bool) -> Self {
        self.interactivity().aria_mut().disabled = disabled;
        self
    }

    /// Set the expanded state for this element.
    fn aria_expanded(mut self, expanded: bool) -> Self {
        self.interactivity().aria_mut().expanded = Some(expanded);
        self
    }

    /// Set the toggled state for this element.
    fn aria_toggled(mut self, toggled: accesskit::Toggled) -> Self {
        self.interactivity().aria_mut().toggled = Some(toggled);
        self
    }

    /// Set the numeric value for this element.
    fn aria_numeric_value(mut self, value: f64) -> Self {
        self.interactivity().aria_mut().numeric_value = Some(value);
        self
    }

    /// Set the step by which assistive technology should expect the numeric
    /// value of this element to change (e.g. when incrementing a spin button).
    fn aria_numeric_value_step(mut self, step: f64) -> Self {
        self.interactivity().aria_mut().numeric_value_step = Some(step);
        self
    }

    /// Set the string value of this element, e.g. the text content of a simple
    /// text input.
    fn aria_value(mut self, value: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().value = Some(value.into());
        self
    }

    /// Set the placeholder text reported to assistive technology for this
    /// element, shown when a text input is empty.
    fn aria_placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.interactivity().aria_mut().placeholder = Some(placeholder.into());
        self
    }

    /// Set the minimum numeric value for this element.
    fn aria_min_numeric_value(mut self, value: f64) -> Self {
        self.interactivity().aria_mut().min_numeric_value = Some(value);
        self
    }

    /// Set the maximum numeric value for this element.
    fn aria_max_numeric_value(mut self, value: f64) -> Self {
        self.interactivity().aria_mut().max_numeric_value = Some(value);
        self
    }

    /// Set the orientation of this element.
    fn aria_orientation(mut self, orientation: accesskit::Orientation) -> Self {
        self.interactivity().aria_mut().orientation = Some(orientation);
        self
    }

    /// Set the 1-based heading or nesting level of this element (WAI-ARIA
    /// `aria-level`: `1` is the top level; `0` is ignored), converted to
    /// AccessKit's 0-based `level`.
    fn aria_level(mut self, level: usize) -> Self {
        self.interactivity().aria_mut().level = Some(level);
        self
    }

    /// Set the 1-based position in set of this element (WAI-ARIA `aria-posinset`:
    /// `1` is the first item; `0` is ignored), converted to AccessKit's 0-based
    /// `position_in_set`.
    fn aria_position_in_set(mut self, position: usize) -> Self {
        self.interactivity().aria_mut().position_in_set = Some(position);
        self
    }

    /// Set the total number of items in the set held by this container element
    /// (maps to AccessKit's container-scoped `size_of_set`).
    fn aria_size_of_set(mut self, size: usize) -> Self {
        self.interactivity().aria_mut().size_of_set = Some(size);
        self
    }

    /// Set the row index for this element.
    fn aria_row_index(mut self, index: usize) -> Self {
        self.interactivity().aria_mut().row_index = Some(index);
        self
    }

    /// Set the column index for this element.
    fn aria_column_index(mut self, index: usize) -> Self {
        self.interactivity().aria_mut().column_index = Some(index);
        self
    }

    /// Set the row count for this element.
    fn aria_row_count(mut self, count: usize) -> Self {
        self.interactivity().aria_mut().row_count = Some(count);
        self
    }

    /// Set the column count for this element.
    fn aria_column_count(mut self, count: usize) -> Self {
        self.interactivity().aria_mut().column_count = Some(count);
        self
    }

    /// Register a handler for an accessibility action on this element.
    /// The handler is called when a screen reader requests the given action.
    ///
    /// See the [accessibility guide](https://gpui.rs/docs/app/accessibility/) for an overview.
    #[inline(always)]
    fn on_a11y_action(
        mut self,
        action: accesskit::Action,
        listener: impl FnMut(Option<&accesskit::ActionData>, &mut crate::Window, &mut crate::App)
        + 'static,
    ) -> Self {
        self.interactivity()
            .aria_mut()
            .action_listeners
            .push((action, Box::new(listener)));
        self
    }

    /// Set this element to focusable.
    fn focusable(mut self) -> Self {
        self.interactivity().interactive_mut().focusable = true;
        self
    }

    /// Set the overflow x and y to scroll.
    fn overflow_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.x = Some(Overflow::Scroll);
        self.interactivity().base_style.overflow.y = Some(Overflow::Scroll);
        self
    }

    /// Set the overflow x to scroll.
    fn overflow_x_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.x = Some(Overflow::Scroll);
        self
    }

    /// Set the overflow y to scroll.
    fn overflow_y_scroll(mut self) -> Self {
        self.interactivity().base_style.overflow.y = Some(Overflow::Scroll);
        self
    }

    /// Restrict scrolling of this element to the axis of the input gesture.
    ///
    /// See [`Style::restrict_scroll_to_axis`](crate::Style::restrict_scroll_to_axis) for details.
    fn restrict_scroll_to_axis(mut self) -> Self {
        self.interactivity().base_style.restrict_scroll_to_axis = Some(true);
        self
    }

    /// Track the scroll state of this element with the given handle.
    fn track_scroll(mut self, scroll_handle: &ScrollHandle) -> Self {
        self.interactivity().extra_mut().tracked_scroll_handle = Some(scroll_handle.clone());
        self
    }

    /// Track the scroll state of this element with the given handle.
    fn anchor_scroll(mut self, scroll_anchor: Option<ScrollAnchor>) -> Self {
        self.interactivity().extra_mut().scroll_anchor = scroll_anchor;
        self
    }

    /// Set the given styles to be applied when this element is active.
    fn active(mut self, f: impl FnOnce(StyleRefinement) -> StyleRefinement) -> Self
    where
        Self: Sized,
    {
        self.interactivity().extra_mut().active_style = Some(conditional_style(f));
        self
    }

    /// Set the given styles to be applied when this element's group is active.
    fn group_active(
        mut self,
        group_name: impl Into<SharedString>,
        f: impl FnOnce(StyleRefinement) -> StyleRefinement,
    ) -> Self
    where
        Self: Sized,
    {
        self.interactivity().extra_mut().group_active_style = Some(GroupStyle {
            group: group_name.into(),
            style: conditional_style(f),
        });
        self
    }

    /// Bind the given callback to click events of this element.
    /// The fluent API equivalent to [`Interactivity::on_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    #[inline(always)]
    fn on_click(mut self, listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().on_click(listener);
        self
    }

    /// Bind the given callback to non-primary click events of this element.
    /// The fluent API equivalent to [`Interactivity::on_aux_click`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_aux_click(
        mut self,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self
    where
        Self: Sized,
    {
        self.interactivity().on_aux_click(listener);
        self
    }

    /// On drag initiation, this callback will be used to create a new view to render the dragged value for a
    /// drag and drop operation. This API should also be used as the equivalent of 'on drag start' with
    /// the [`InteractiveElement::on_drag_move`] API.
    /// The callback also has access to the offset of triggering click from the origin of parent element.
    /// The fluent API equivalent to [`Interactivity::on_drag`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_drag<T, W>(
        mut self,
        value: T,
        constructor: impl Fn(&T, Point<Pixels>, &mut Window, &mut App) -> Entity<W> + 'static,
    ) -> Self
    where
        Self: Sized,
        T: 'static,
        W: 'static + Render,
    {
        self.interactivity().on_drag(value, constructor);
        self
    }

    /// Registers a callback resolving a payload to offer the platform if a drag started by this
    /// element leaves the window. It is invoked at most once per drag gesture, when the pointer
    /// exits the viewport. Must be called after [`Self::on_drag`], with the same dragged value
    /// type `T`.
    /// The fluent API equivalent to [`Interactivity::external_drag_payload`].
    fn external_drag_payload<T>(
        mut self,
        resolver: impl Fn(&T, &mut Window, &mut App) -> Option<ExternalDragPayload> + 'static,
    ) -> Self
    where
        Self: Sized,
        T: 'static,
    {
        self.interactivity().external_drag_payload(resolver);
        self
    }

    /// Bind the given callback on the hover start and end events of this element. Note that the boolean
    /// passed to the callback is true when the hover starts and false when it ends.
    /// Transitions caused by layout changes under a stationary mouse also invoke the callback.
    /// Touch input doesn't hover elements.
    ///
    /// By default, keyboard input suppresses hover until the next mouse move or mouse down. Set
    /// [`HoverListenerMode::InputModalityIndependent`] with [`Self::hover_listener_mode`] to
    /// continue hit-testing hover after keyboard input. Touch input ends hover and never starts it.
    /// The fluent API equivalent to [`Interactivity::on_hover`].
    ///
    /// See [`Context::listener`](crate::Context::listener) to get access to a view's state from this callback.
    fn on_hover(mut self, listener: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().on_hover(listener);
        self
    }

    /// Sets how [`Self::on_hover`] responds to key presses while the mouse is stationary.
    /// This affects only the hover listener, not hover styles or tooltips. The fluent API
    /// equivalent to [`Interactivity::hover_listener_mode`].
    fn hover_listener_mode(mut self, mode: HoverListenerMode) -> Self
    where
        Self: Sized,
    {
        self.interactivity().hover_listener_mode(mode);
        self
    }

    /// Constructs a tooltip when the element is hovered or long-pressed.
    /// The fluent API equivalent to [`Interactivity::tooltip`].
    fn tooltip(mut self, build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self
    where
        Self: Sized,
    {
        self.interactivity().tooltip(build_tooltip);
        self
    }

    /// Constructs a tooltip when the element is hovered or long-pressed.
    /// The tooltip itself is also hoverable and won't disappear when the user moves the mouse into
    /// the tooltip. The fluent API equivalent to [`Interactivity::hoverable_tooltip`].
    fn hoverable_tooltip(
        mut self,
        build_tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    ) -> Self
    where
        Self: Sized,
    {
        self.interactivity().hoverable_tooltip(build_tooltip);
        self
    }

    /// Sets the delay before this element's tooltip is shown on hover.
    ///
    /// Touch long presses show the tooltip immediately once the gesture is recognized.
    /// The fluent API equivalent to [`Interactivity::tooltip_show_delay`].
    fn tooltip_show_delay(mut self, delay: Duration) -> Self
    where
        Self: Sized,
    {
        self.interactivity().tooltip_show_delay(delay);
        self
    }
}

pub(crate) type ClickListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Controls how [`StatefulInteractiveElement::on_hover`] responds to key presses while the mouse
/// is stationary.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HoverListenerMode {
    /// Use input-modality-aware hit testing. Keyboard input suppresses hover until the mouse moves
    /// again, unless pointer capture or an active mouse-down interaction keeps the listener hovered.
    #[default]
    InputModalityAware,
    /// Use hit testing even when the last input was from the keyboard. This changes only
    /// keyboard-modality filtering; all other [`StatefulInteractiveElement::on_hover`] behavior
    /// remains unchanged.
    InputModalityIndependent,
}

impl HoverListenerMode {
    fn is_hovered(self, hitbox: &Hitbox, window: &Window) -> bool {
        // The mouse position stays where the last touch was after the finger lifts.
        if window.last_input_was_touch() {
            return false;
        }
        match self {
            Self::InputModalityAware => hitbox.is_hovered(window),
            Self::InputModalityIndependent => hitbox.id.is_hovered_ignoring_last_input(window),
        }
    }
}

pub(crate) struct DragListener {
    value: Arc<dyn Any>,
    render: Box<dyn Fn(&dyn Any, Point<Pixels>, &mut Window, &mut App) -> AnyView + 'static>,
    external_payload: Option<ExternalDragPayloadResolver>,
}

type ExternalDragPayloadResolver =
    Box<dyn Fn(&dyn Any, &mut Window, &mut App) -> Option<ExternalDragPayload> + 'static>;

type DropListener = Box<dyn Fn(&dyn Any, &mut Window, &mut App) + 'static>;

type CanDropPredicate = Box<dyn Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct TooltipBuilder {
    build: Rc<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>,
    hoverable: bool,
}

type PhasedKeyListener<E> = Box<dyn Fn(&E, DispatchPhase, &mut Window, &mut App) + 'static>;

fn key_listener<E>(
    wanted: DispatchPhase,
    listener: impl Fn(&E, &mut Window, &mut App) + 'static,
) -> PhasedKeyListener<E> {
    Box::new(move |event, phase, window, cx| {
        if phase == wanted {
            listener(event, window, cx)
        }
    })
}

pub(crate) type ModifiersChangedListener =
    Box<dyn Fn(&ModifiersChangedEvent, &mut Window, &mut App) + 'static>;

pub(crate) type ActionListener =
    Box<dyn Fn(&dyn Action, DispatchPhase, &mut Window, &mut App) + 'static>;

/// Interactivity state displayed an manipulated in the inspector.
#[derive(Clone)]
pub struct DivInspectorState {
    /// The inspected element's base style. This is used for both inspecting and modifying the
    /// state. In the future it will make sense to separate the read and write, possibly tracking
    /// the modifications.
    #[cfg(any(feature = "inspector", debug_assertions))]
    pub base_style: Box<StyleRefinement>,
    /// Inspects the bounds of the element.
    pub bounds: Bounds<Pixels>,
    /// Size of the children of the element, or `bounds.size` if it has no children.
    pub content_size: Size<Pixels>,
}

#[derive(Default)]
pub(crate) struct AriaProperties {
    pub(crate) author_id: Option<SharedString>,
    pub(crate) label: Option<SharedString>,
    pub(crate) description: Option<SharedString>,
    pub(crate) keyshortcuts: Option<SharedString>,
    pub(crate) selected: Option<bool>,
    pub(crate) disabled: bool,
    pub(crate) expanded: Option<bool>,
    pub(crate) toggled: Option<accesskit::Toggled>,
    pub(crate) numeric_value: Option<f64>,
    pub(crate) min_numeric_value: Option<f64>,
    pub(crate) max_numeric_value: Option<f64>,
    pub(crate) numeric_value_step: Option<f64>,
    pub(crate) value: Option<SharedString>,
    pub(crate) placeholder: Option<SharedString>,
    pub(crate) orientation: Option<accesskit::Orientation>,
    pub(crate) level: Option<usize>,
    pub(crate) position_in_set: Option<usize>,
    pub(crate) size_of_set: Option<usize>,
    pub(crate) row_index: Option<usize>,
    pub(crate) column_index: Option<usize>,
    pub(crate) row_count: Option<usize>,
    pub(crate) column_count: Option<usize>,
    pub(crate) action_listeners: Vec<(accesskit::Action, crate::window::a11y::A11yActionListener)>,
    pub(crate) synthetic_children: Option<Box<dyn FnOnce(&mut crate::A11ySubtreeBuilder)>>,
    pub(crate) report_active_descendant_focus: bool,
    pub(crate) override_role: Option<accesskit::Role>,
}

#[derive(Default)]
struct KeyboardInteractivity {
    key_context: Option<KeyContext>,
    key_down_listeners: Vec<PhasedKeyListener<KeyDownEvent>>,
    key_up_listeners: Vec<PhasedKeyListener<KeyUpEvent>>,
    modifiers_changed_listeners: Vec<ModifiersChangedListener>,
    action_listeners: Vec<(TypeId, ActionListener)>,
}

#[derive(Default)]
struct DragDropInteractivity {
    drag_over_styles: Vec<(
        TypeId,
        Box<dyn Fn(&dyn Any, &mut Window, &mut App) -> StyleRefinement>,
    )>,
    group_drag_over_styles: Vec<(TypeId, GroupStyle)>,
    deferred_opacity_scope: Option<Rc<DeferredOpacityScope>>,
    drop_listeners: Vec<(TypeId, DropListener)>,
    can_drop_predicate: Option<CanDropPredicate>,
    drag_listener: Option<DragListener>,
}

/// Infrequently used interaction fields kept out of line to keep [`Interactivity`] compact
/// on plain and common interactive elements.
#[derive(Default)]
struct ExtraInteractivity {
    tooltip_id: Option<TooltipId>,
    uniform_scroll_max_y: Option<PrecisePixels>,
    tracked_focus_handle: Option<FocusHandle>,
    tracked_scroll_handle: Option<ScrollHandle>,
    scroll_anchor: Option<ScrollAnchor>,
    scroll_offset: Option<Rc<RefCell<Point<PrecisePixels>>>>,
    /// How far the content can scroll, as of this frame's prepaint.
    scroll_max: Point<PrecisePixels>,
    ongoing_scroll: Option<Rc<RefCell<OngoingScroll>>>,
    group: Option<SharedString>,
    focus_style: Option<ConditionalStyle>,
    in_focus_style: Option<ConditionalStyle>,
    focus_visible_style: Option<ConditionalStyle>,
    group_hover_style: Option<GroupStyle>,
    active_style: Option<ConditionalStyle>,
    group_active_style: Option<GroupStyle>,
    aux_click_listeners: SmallVec<[ClickListener; 1]>,
    hover_listener: Option<Box<dyn Fn(&bool, &mut Window, &mut App)>>,
    hover_listener_mode: HoverListenerMode,
    tooltip_builder: Option<TooltipBuilder>,
    tooltip_show_delay: Option<Duration>,
    window_control: Option<WindowControlArea>,
    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    debug_selector: Option<String>,
}

/// Interactive-only fields boxed out of line so plain layout [`Div`]s pay only one
/// pointer for all interactivity state and skip dropping unused listeners/maps.
#[derive(Default)]
struct InteractiveFields {
    keyboard: Option<ElementBox<KeyboardInteractivity>>,
    drag_drop: Option<ElementBox<DragDropInteractivity>>,
    aria: Option<ElementBox<AriaProperties>>,
    extra: Option<ElementBox<ExtraInteractivity>>,
    hover_style: Option<ConditionalStyle>,
    resolved_style: Option<ElementBox<ResolvedStyle>>,
    /// The hitbox inserted during `prepaint_contents` and whether it was completely outside
    /// its clip region when recorded.
    recorded_hitbox: Option<(HitboxId, bool)>,
    /// Whether layout applied the `in_focus` style. `None` if this wasn't laid out.
    laid_out_in_focus: Option<bool>,
    mouse_listeners: SmallVec<[Box<ElementMouseListener>; 1]>,
    click_listeners: SmallVec<[ClickListener; 1]>,
    tab_index: Option<isize>,
    hitbox_behavior: HitboxBehavior,
    focusable: bool,
    prepaint_group_contains_mouse: bool,
    tab_group: bool,
    tab_stop: bool,
    skips_tab: bool,
}

impl InteractiveFields {
    #[inline]
    fn is_plain(&self) -> bool {
        self.hover_style.is_none()
            && self.mouse_listeners.is_empty()
            && self.click_listeners.is_empty()
            && self.tab_index.is_none()
            && !self.focusable
            && !self.tab_group
            && !self.tab_stop
            && !self.skips_tab
            && self.hitbox_behavior == HitboxBehavior::Normal
            && self.keyboard.is_none()
            && self.drag_drop.is_none()
            && self.aria.is_none()
            && self.extra.is_none()
    }
}

/// General-purpose interaction and styling shared by elements.
#[derive(Default)]
pub struct Interactivity {
    /// The element ID of the element. In id is required to support a stateful subset of the interactivity such as on_click.
    pub element_id: Option<ElementId>,
    /// Whether the element was clicked. This will only be present after layout.
    pub active: Option<bool>,
    /// Whether the element was hovered. This will only be present after paint if an hitbox
    /// was created for the interactive element. After a key press it can stay `true`, because nothing
    /// is drawn again for this field alone. Draw hover with [`Hitbox::is_hovered`].
    pub hovered: Option<bool>,
    /// The base style of the element, before any modifications are applied
    /// by focus, active, etc.
    pub base_style: StyleRefinement,
    interactive: Option<ElementBox<InteractiveFields>>,

    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) source_location: Option<&'static core::panic::Location<'static>>,
}

#[derive(Clone, Copy)]
struct PrepaintTarget<'a> {
    global_id: Option<&'a GlobalElementId>,
    inspector_id: Option<&'a InspectorElementId>,
    bounds: Bounds<Pixels>,
    content_size: Size<Pixels>,
}

#[derive(Clone, Copy)]
struct PaintTarget<'a> {
    global_id: Option<&'a GlobalElementId>,
    inspector_id: Option<&'a InspectorElementId>,
    bounds: Bounds<Pixels>,
    hitbox: Option<&'a Hitbox>,
}

impl Interactivity {
    #[inline]
    fn interactive(&self) -> Option<&InteractiveFields> {
        self.interactive.as_deref()
    }

    #[inline]
    fn interactive_mut(&mut self) -> &mut InteractiveFields {
        self.interactive
            .get_or_insert_with(|| ElementBox::new_with(InteractiveFields::default))
    }

    #[inline]
    fn extra(&self) -> Option<&ExtraInteractivity> {
        self.interactive()?.extra.as_deref()
    }

    #[inline]
    fn extra_opt_mut(&mut self) -> Option<&mut ExtraInteractivity> {
        self.interactive.as_deref_mut()?.extra.as_deref_mut()
    }

    #[inline]
    fn extra_mut(&mut self) -> &mut ExtraInteractivity {
        self.interactive_mut()
            .extra
            .get_or_insert_with(|| ElementBox::new_with(ExtraInteractivity::default))
    }

    fn aria_mut(&mut self) -> &mut AriaProperties {
        self.interactive_mut()
            .aria
            .get_or_insert_with(|| ElementBox::new_with(AriaProperties::default))
    }

    fn keyboard_mut(&mut self) -> &mut KeyboardInteractivity {
        self.interactive_mut()
            .keyboard
            .get_or_insert_with(|| ElementBox::new_with(KeyboardInteractivity::default))
    }

    fn drag_drop_mut(&mut self) -> &mut DragDropInteractivity {
        self.interactive_mut()
            .drag_drop
            .get_or_insert_with(|| ElementBox::new_with(DragDropInteractivity::default))
    }

    #[inline]
    fn has_hover_style(&self) -> bool {
        self.interactive()
            .is_some_and(|interactive| interactive.hover_style.is_some())
    }

    fn tracks_active(&self) -> bool {
        let Some(interactive) = self.interactive() else {
            return false;
        };
        !interactive.click_listeners.is_empty()
            || interactive.extra.as_deref().is_some_and(|extra| {
                !extra.aux_click_listeners.is_empty()
                    || extra.active_style.is_some()
                    || extra.group_active_style.is_some()
            })
            || interactive
                .drag_drop
                .as_ref()
                .is_some_and(|drag| drag.drag_listener.is_some())
    }

    fn needs_element_state(&self) -> bool {
        let Some(interactive) = self.interactive() else {
            return self.base_style.overflow.x == Some(Overflow::Scroll)
                || self.base_style.overflow.y == Some(Overflow::Scroll);
        };
        let extra = interactive.extra.as_deref();
        (interactive.focusable && extra.is_none_or(|extra| extra.tracked_focus_handle.is_none()))
            || (extra.is_none_or(|extra| extra.tracked_scroll_handle.is_none())
                && (self.base_style.overflow.x == Some(Overflow::Scroll)
                    || self.base_style.overflow.y == Some(Overflow::Scroll)))
            || interactive.hover_style.is_some()
            || extra.is_some_and(|extra| {
                extra.group_hover_style.is_some()
                    || extra.hover_listener.is_some()
                    || extra.tooltip_builder.is_some()
            })
            || self.tracks_active()
    }

    fn with_interactivity_state_mut<R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        window: &mut Window,
        f: impl FnOnce(&mut Self, Option<&mut InteractiveElementState>, &mut Window) -> R,
    ) -> R {
        if global_id.is_none() {
            return f(self, None, window);
        }
        if self.needs_element_state() {
            window.with_optional_state_mut(global_id, |state, window| f(self, state, window))
        } else {
            window.with_existing_state_mut(global_id, |state, window| f(self, state, window))
        }
    }

    /// Layout this element according to this interactivity state's configured styles
    pub fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(Style, &mut Window, &mut App) -> LayoutId,
    ) -> LayoutId {
        self.request_layout_with_state(
            global_id,
            _inspector_id,
            window,
            cx,
            |this, element_state, window, cx| {
                let conditions = this.style_conditions(None, element_state, window, cx);
                if let Some(interactive) = this.interactive.as_deref_mut() {
                    interactive.laid_out_in_focus = Some(conditions.in_focus);
                }
                let style = this.compute_style_for(conditions, None, window, cx);
                f(style, window, cx)
            },
        )
    }

    /// Like [`Self::request_layout`], but keeps the resolved style, so that prepaint and
    /// paint only resolve it again when a different set of conditional styles applies.
    ///
    /// The owner must call [`Self::discard_resolved_style`] whenever it hands out mutable
    /// access to this `Interactivity`.
    pub(super) fn request_layout_keeping_style(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, &mut Window, &mut App) -> LayoutId,
    ) -> LayoutId {
        self.request_layout_with_state(
            global_id,
            inspector_id,
            window,
            cx,
            |this, element_state, window, cx| {
                let conditions = this.style_conditions(None, element_state, window, cx);
                let mut resolved = ElementBox::new_with(|| ResolvedStyle {
                    style: Style::default(),
                    conditions,
                    has_text_style: false,
                });
                resolved.has_text_style =
                    this.refine_style(&mut resolved.style, conditions, None, window, cx);
                let layout_id = f(&resolved.style, window, cx);
                let interactive = this.interactive_mut();
                interactive.laid_out_in_focus = Some(conditions.in_focus);
                interactive.resolved_style = Some(resolved);
                layout_id
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn request_layout_div_interactive<R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        has_children: bool,
        window: &mut Window,
        cx: &mut App,
        layout_children: impl FnOnce(&mut Window, &mut App) -> R,
        finish: impl FnOnce(
            &Self,
            crate::taffy::LayoutRequest<'_>,
            Option<R>,
            &mut Window,
            &mut App,
        ) -> LayoutId,
    ) -> LayoutId {
        self.request_layout_with_state(
            global_id,
            inspector_id,
            window,
            cx,
            |this, element_state, window, cx| {
                let conditions = this.style_conditions(None, element_state, window, cx);
                if conditions.is_empty() {
                    if let Some(interactive) = this.interactive.as_deref_mut() {
                        interactive.laid_out_in_focus = Some(false);
                        interactive.resolved_style = None;
                    }
                    let children = if has_children {
                        let text = &mut this.base_style.text;
                        if text.is_some() {
                            normalize_base_text_underline(text);
                            window.push_text_style(mem::take(text));
                            let children = layout_children(window, cx);
                            window.pop_text_style_into(text);
                            Some(children)
                        } else {
                            Some(layout_children(window, cx))
                        }
                    } else {
                        None
                    };
                    return finish(this, (&this.base_style).into(), children, window, cx);
                }

                let mut resolved = ElementBox::new_with(|| ResolvedStyle {
                    style: Style::default(),
                    conditions,
                    has_text_style: false,
                });
                resolved.has_text_style =
                    this.refine_style(&mut resolved.style, conditions, None, window, cx);
                let children = if has_children {
                    if resolved.has_text_style {
                        window.push_text_style(mem::take(&mut resolved.style.text));
                        let children = layout_children(window, cx);
                        if let Some(popped) = window.pop_text_style() {
                            resolved.style.text = popped;
                        }
                        Some(children)
                    } else {
                        Some(layout_children(window, cx))
                    }
                } else {
                    None
                };
                let layout_id = finish(this, (&resolved.style).into(), children, window, cx);
                let interactive = this.interactive_mut();
                interactive.laid_out_in_focus = Some(conditions.in_focus);
                interactive.resolved_style = Some(resolved);
                layout_id
            },
        )
    }

    #[inline]
    pub(super) fn discard_resolved_style(&mut self) {
        if let Some(interactive) = self.interactive.as_deref_mut() {
            interactive.resolved_style = None;
        }
    }

    fn request_layout_with_state(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut Self, Option<&InteractiveElementState>, &mut Window, &mut App) -> LayoutId,
    ) -> LayoutId {
        #[cfg(any(feature = "inspector", debug_assertions))]
        window.with_inspector_state(
            _inspector_id,
            cx,
            |inspector_state: &mut Option<DivInspectorState>, _window| {
                if let Some(inspector_state) = inspector_state {
                    self.base_style.clone_from(&inspector_state.base_style);
                } else {
                    *inspector_state = Some(DivInspectorState {
                        base_style: Box::new(self.base_style.clone()),
                        bounds: Default::default(),
                        content_size: Default::default(),
                    })
                }
            },
        );

        self.with_interactivity_state_mut(global_id, window, |this, mut element_state, window| {
            if let Some(element_state) = element_state.as_ref() {
                let has_active_drag = cx.has_active_drag();
                // Отключённый элемент может пропустить отпускание между кадрами.
                if let Some(pending_mouse_down) = element_state.pending_mouse_down.as_ref() {
                    pending_mouse_down.borrow_mut().take_if(|press| {
                        has_active_drag || press.generation.is_none() || !press.is_current(window)
                    });
                }
                if let Some(active_press) = element_state.active_press.as_ref()
                    && active_press.get().is_some_and(|press| {
                        has_active_drag
                            || press.generation != window.mouse_press_generation
                            || press.button_generation
                                != window.button_press_generation(press.button)
                    })
                {
                    active_press.set(None);
                }
            }

            // Ensure we store a focus handle in our element state if we're focusable.
            // If there's an explicit focus handle we're tracking, use that. Otherwise
            // create a new handle and store it in the element state, which lives for as
            // as frames contain an element with this id.
            if let Some(interactive) = this.interactive.as_deref()
                && interactive.focusable
                && interactive
                    .extra
                    .as_deref()
                    .is_none_or(|extra| extra.tracked_focus_handle.is_none())
                && let Some(element_state) = element_state.as_mut()
            {
                let tab_stop = interactive.tab_stop;
                let tab_index = interactive.tab_index.unwrap_or_default();
                // The handle outlives the frame, so an index set in an earlier one
                // must not stay behind.
                let handle = element_state
                    .focus_handle
                    .get_or_insert_with(|| cx.focus_handle())
                    .clone()
                    .tab_stop(tab_stop)
                    .tab_index(tab_index);

                this.extra_mut().tracked_focus_handle = Some(handle);
            }

            if let Some(extra) = this.extra_opt_mut()
                && let Some(scroll_handle) = extra.tracked_scroll_handle.as_ref()
            {
                let scroll_handle_state = scroll_handle.0.borrow();
                extra.scroll_offset = Some(scroll_handle_state.offset.clone());
                extra.ongoing_scroll = Some(scroll_handle_state.ongoing_scroll.clone());
            } else if (this.base_style.overflow.x == Some(Overflow::Scroll)
                || this.base_style.overflow.y == Some(Overflow::Scroll))
                && let Some(element_state) = element_state.as_mut()
            {
                let extra = this.extra_mut();
                extra.scroll_offset = Some(
                    element_state
                        .scroll_offset
                        .get_or_insert_with(Rc::default)
                        .clone(),
                );
                extra.ongoing_scroll = Some(
                    element_state
                        .ongoing_scroll
                        .get_or_insert_with(|| Rc::new(RefCell::new(OngoingScroll::default())))
                        .clone(),
                );
            }

            f(this, element_state.as_deref(), window, cx)
        })
    }

    /// Commit the bounds of this element according to this interactivity state's configured styles.
    pub fn prepaint<R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        content_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, Point<Pixels>, Option<Hitbox>, &mut Window, &mut App) -> R,
    ) -> R {
        let first_hitbox = window.rendered_frame.records.current().hitboxes.len();
        let mut own_hidden_hitbox = None;
        let result = self.prepaint_contents_resolved(
            PrepaintTarget {
                global_id,
                inspector_id: _inspector_id,
                bounds,
                content_size,
            },
            window,
            cx,
            &mut own_hidden_hitbox,
            f,
        );
        Self::clear_hidden_hitbox(window, first_hitbox, own_hidden_hitbox);
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepaint_div_interactive<R>(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        content_size: Size<Pixels>,
        needs_text_style: bool,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(
            Display,
            Edges<AbsoluteLength>,
            Point<Overflow>,
            Point<Pixels>,
            Option<Hitbox>,
            &mut Window,
            &mut App,
        ) -> R,
    ) -> R {
        let first_hitbox = window.rendered_frame.records.current().hitboxes.len();
        let mut own_hidden_hitbox = None;
        let result = self.prepaint_contents_div(
            PrepaintTarget {
                global_id,
                inspector_id,
                bounds,
                content_size,
            },
            needs_text_style,
            window,
            cx,
            &mut own_hidden_hitbox,
            f,
        );
        Self::clear_hidden_hitbox(window, first_hitbox, own_hidden_hitbox);
        result
    }

    #[inline]
    fn clear_hidden_hitbox(
        window: &mut Window,
        first_hitbox: usize,
        own_hidden_hitbox: Option<HitboxId>,
    ) {
        if let Some(id) = own_hidden_hitbox {
            let hitboxes = &mut window.rendered_frame.records.current().hitboxes;
            let mut added = hitboxes.iter_mut().skip(first_hitbox);
            if let Some(hitbox) = added.find(|hitbox| hitbox.id == id) {
                hitbox.behavior = HitboxBehavior::Normal;
            }
        }
    }

    #[inline]
    fn prepaint_prelude(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _content_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        #[cfg(any(feature = "inspector", debug_assertions))]
        window.with_inspector_state(
            _inspector_id,
            cx,
            |inspector_state: &mut Option<DivInspectorState>, _window| {
                if let Some(inspector_state) = inspector_state {
                    inspector_state.bounds = _bounds;
                    // The content of an element without children has no size.
                    inspector_state.content_size = if _content_size == Size::default() {
                        _bounds.size
                    } else {
                        _content_size
                    };
                }
            },
        );

        if self.has_hover_listener() {
            self.end_hover_unless_painted(global_id, window, cx);
        }
        if let Some(focus_handle) = self
            .extra()
            .and_then(|extra| extra.tracked_focus_handle.as_ref())
        {
            window.set_focus_handle(focus_handle, cx);

            if window.a11y.is_active() && global_id.is_none() && focus_handle.is_focused(window) {
                window
                    .a11y
                    .note_focus_without_node(focus_handle.id, "it has no element id");
            }
        }
    }

    fn prepaint_contents_resolved<R>(
        &mut self,
        target: PrepaintTarget<'_>,
        window: &mut Window,
        cx: &mut App,
        own_hidden_hitbox: &mut Option<HitboxId>,
        f: impl FnOnce(&Style, Point<Pixels>, Option<Hitbox>, &mut Window, &mut App) -> R,
    ) -> R {
        let PrepaintTarget {
            global_id,
            inspector_id,
            bounds,
            content_size,
        } = target;
        self.prepaint_prelude(global_id, inspector_id, bounds, content_size, window, cx);

        self.with_interactivity_state_mut(global_id, window, |this, element_state, window| {
            let conditions = this.style_conditions(None, element_state.as_deref(), window, cx);
            if let Some(mut resolved) = this.take_resolved_style(conditions, cx) {
                let has_text_style = resolved.has_text_style;
                let result = this.prepaint_with_style::<Style, false, R>(
                    &mut resolved.style,
                    has_text_style,
                    global_id,
                    bounds,
                    content_size,
                    true,
                    element_state,
                    window,
                    cx,
                    own_hidden_hitbox,
                    |style, _base, scroll_offset, hitbox, window, cx| {
                        f(style, scroll_offset, hitbox, window, cx)
                    },
                );
                this.interactive_mut().resolved_style = Some(resolved);
                result
            } else {
                let mut resolved = this.compute_resolved_style(conditions, None, window, cx);
                let has_text_style = resolved.has_text_style;
                this.prepaint_with_style::<Style, false, R>(
                    &mut resolved.style,
                    has_text_style,
                    global_id,
                    bounds,
                    content_size,
                    true,
                    element_state,
                    window,
                    cx,
                    own_hidden_hitbox,
                    |style, _base, scroll_offset, hitbox, window, cx| {
                        f(style, scroll_offset, hitbox, window, cx)
                    },
                )
            }
        })
    }

    fn prepaint_contents_div<R>(
        &mut self,
        target: PrepaintTarget<'_>,
        needs_text_style: bool,
        window: &mut Window,
        cx: &mut App,
        own_hidden_hitbox: &mut Option<HitboxId>,
        f: impl FnOnce(
            Display,
            Edges<AbsoluteLength>,
            Point<Overflow>,
            Point<Pixels>,
            Option<Hitbox>,
            &mut Window,
            &mut App,
        ) -> R,
    ) -> R {
        let PrepaintTarget {
            global_id,
            inspector_id,
            bounds,
            content_size,
        } = target;
        self.prepaint_prelude(global_id, inspector_id, bounds, content_size, window, cx);

        self.with_interactivity_state_mut(global_id, window, |this, element_state, window| {
            let conditions = this.style_conditions(None, element_state.as_deref(), window, cx);
            if conditions.is_empty() {
                let has_text_style = this.base_style.text.is_some();
                let mut base_style = BaseStyle;
                return this.prepaint_with_style::<BaseStyle, true, R>(
                    &mut base_style,
                    has_text_style,
                    global_id,
                    bounds,
                    content_size,
                    needs_text_style,
                    element_state,
                    window,
                    cx,
                    own_hidden_hitbox,
                    |style, base, scroll_offset, hitbox, window, cx| {
                        f(
                            style.display(base),
                            style.border_widths(base),
                            style.overflow(base),
                            scroll_offset,
                            hitbox,
                            window,
                            cx,
                        )
                    },
                );
            }
            if let Some(mut resolved) = this.take_resolved_style(conditions, cx) {
                let has_text_style = resolved.has_text_style;
                let result = this.prepaint_with_style::<Style, true, R>(
                    &mut resolved.style,
                    has_text_style,
                    global_id,
                    bounds,
                    content_size,
                    needs_text_style,
                    element_state,
                    window,
                    cx,
                    own_hidden_hitbox,
                    |style, base, scroll_offset, hitbox, window, cx| {
                        f(
                            style.display(base),
                            style.border_widths(base),
                            style.overflow(base),
                            scroll_offset,
                            hitbox,
                            window,
                            cx,
                        )
                    },
                );
                this.interactive_mut().resolved_style = Some(resolved);
                result
            } else {
                let mut resolved = this.compute_resolved_style(conditions, None, window, cx);
                let has_text_style = resolved.has_text_style;
                this.prepaint_with_style::<Style, true, R>(
                    &mut resolved.style,
                    has_text_style,
                    global_id,
                    bounds,
                    content_size,
                    needs_text_style,
                    element_state,
                    window,
                    cx,
                    own_hidden_hitbox,
                    |style, base, scroll_offset, hitbox, window, cx| {
                        f(
                            style.display(base),
                            style.border_widths(base),
                            style.overflow(base),
                            scroll_offset,
                            hitbox,
                            window,
                            cx,
                        )
                    },
                )
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn prepaint_with_style<S: StyleSource, const MOVE_TEXT_STYLE: bool, R>(
        &mut self,
        style: &mut S,
        has_text_style: bool,
        global_id: Option<&GlobalElementId>,
        bounds: Bounds<Pixels>,
        content_size: Size<Pixels>,
        needs_text_style: bool,
        mut element_state: Option<&mut InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
        own_hidden_hitbox: &mut Option<HitboxId>,
        f: impl FnOnce(&S, &StyleRefinement, Point<Pixels>, Option<Hitbox>, &mut Window, &mut App) -> R,
    ) -> R {
        let display = style.display(&self.base_style);
        let visibility = style.visibility(&self.base_style);
        let overflow = style.overflow(&self.base_style);
        let opacity = style.opacity(&self.base_style);
        let mouse_cursor = style.mouse_cursor(&self.base_style);

        if window.a11y.is_active()
            && let Some(global_id) = global_id
        {
            let node_id = global_id.accesskit_node_id();
            if overflow.x != Overflow::Visible && overflow.y != Overflow::Visible {
                window.a11y.nodes.set_clips_children_if_current(node_id);
            }
            if display == Display::None {
                // AccessKit exposes the focused node even when it is marked hidden.
                window.a11y.nodes.hide_if_current(node_id);
            } else {
                if let Some(focus_handle) = self
                    .extra()
                    .and_then(|extra| extra.tracked_focus_handle.as_ref())
                {
                    window.a11y.set_focusable(node_id, focus_handle.id);
                    if focus_handle.is_focused(window) {
                        window.a11y.set_focus(node_id);
                    }
                }
                if self
                    .interactive()
                    .and_then(|interactive| interactive.aria.as_deref())
                    .is_some_and(|aria| aria.report_active_descendant_focus)
                {
                    window.a11y.set_active_descendant(node_id);
                }
            }
        }

        let invisible = visibility == Visibility::Hidden && !self.pointer_decides_visibility(cx);

        if let Some(element_state) = element_state.as_mut() {
            // До первого нажатия элемент с идентификатором считается неактивным.
            self.active = Some(
                element_state
                    .active_press
                    .as_ref()
                    .and_then(|press| press.get())
                    .is_some_and(|press| press.clicked.element),
            );
            if self.has_hover_style()
                || self
                    .extra()
                    .is_some_and(|extra| extra.group_hover_style.is_some())
            {
                element_state
                    .hover_state
                    .get_or_insert_with(Default::default);
            }
            if let Some(active_tooltip) = element_state.active_tooltip.as_ref() {
                // An invisible element has no listeners left to hide its tooltip.
                if let Some(extra) = self.extra_opt_mut()
                    && extra.tooltip_builder.is_some()
                    && !invisible
                {
                    extra.tooltip_id = set_tooltip_on_window(active_tooltip, window);
                } else {
                    // If there is nothing to describe, remove the active tooltip.
                    if let Some(long_press_tooltip_active) =
                        element_state.long_press_tooltip_active.as_ref()
                    {
                        long_press_tooltip_active.set(false);
                    }
                    element_state.active_tooltip.take();
                }
            }
        } else if global_id.is_some() {
            self.active = Some(false);
        }

        // The borders clip the contents, but they still belong to the element.
        let hitbox_clip = window.content_clip();
        let has_clip = overflow.x != Overflow::Visible || overflow.y != Overflow::Visible;
        let run_clipped = |this: &mut Self, style: &S, window: &mut Window| {
            let hitbox = if this.should_insert_hitbox(mouse_cursor, window, cx) {
                let hitbox_behavior = this
                    .interactive()
                    .map_or(HitboxBehavior::Normal, |interactive| {
                        interactive.hitbox_behavior
                    });
                let recorded = window.insert_recorded_hitbox(bounds, hitbox_clip, hitbox_behavior);
                let interactive = this.interactive_mut();
                interactive.recorded_hitbox =
                    Some((recorded.id, hitbox_clip.is_clipped_out(bounds)));
                // The listeners share this hitbox. Keep it until they register at paint.
                if let Some(first) = interactive.mouse_listeners.first_mut() {
                    first.hitbox = Some(recorded);
                }
                let hitbox = recorded.public_hitbox();
                if window.a11y.is_active()
                    && let Some(global_id) = global_id
                {
                    window
                        .a11y
                        .set_hitbox_if_current(global_id.accesskit_node_id(), hitbox.id);
                }
                Some(hitbox)
            } else {
                if let Some(interactive) = this.interactive.as_deref_mut() {
                    interactive.recorded_hitbox = None;
                }
                None
            };

            if invisible {
                *own_hidden_hitbox = hitbox.as_ref().map(|hitbox| hitbox.id);
            }

            // Window prepaint checks whether the active tooltip is still hovered
            // after this, so it needs the hitbox from this frame rather than the
            // one from when the tooltip was scheduled.
            if this
                .extra()
                .is_some_and(|extra| extra.tooltip_builder.is_some())
                && let Some(hitbox) = hitbox.as_ref()
                && let Some(element_state) = element_state.as_mut()
            {
                element_state
                    .tooltip_source_hitbox
                    .get_or_insert_with(Default::default)
                    .set(Some(hitbox.id));
            }

            let scroll_offset =
                this.clamp_scroll_position(bounds, content_size, display, overflow, window);
            let pushed_group = if let Some(group) =
                this.extra().and_then(|extra| extra.group.as_ref())
                && let Some(hitbox) = &hitbox
            {
                let position = window.mouse_position();
                let contains_mouse =
                    hitbox.bounds.contains(&position) && hitbox_clip.contains(position);
                let name = group.clone();
                this.interactive_mut().prepaint_group_contains_mouse = contains_mouse;
                let depth = window.rendered_frame.records.depth() as u32;
                window.prepaint_group_hover.push(EnclosingGroup {
                    name,
                    hitbox_id: hitbox.id,
                    depth,
                    contains_mouse,
                });
                true
            } else {
                false
            };
            let drag = this
                .interactive
                .as_deref_mut()
                .and_then(|interactive| interactive.drag_drop.as_mut())
                .filter(|drag| {
                    cx.has_active_drag()
                        && (!drag.drag_over_styles.is_empty()
                            || !drag.group_drag_over_styles.is_empty())
                });
            let base = &this.base_style;
            let result = if let Some(drag) = drag {
                let (result, scope) = window.with_drag_opacity_scope(opacity, |window| {
                    if invisible {
                        window.with_invisible_contents(true, |window| {
                            f(style, base, scroll_offset, hitbox, window, cx)
                        })
                    } else {
                        f(style, base, scroll_offset, hitbox, window, cx)
                    }
                });
                drag.deferred_opacity_scope = Some(scope);
                result
            } else if opacity.is_some() {
                window.with_element_opacity(opacity, |window| {
                    if invisible {
                        window.with_invisible_contents(true, |window| {
                            f(style, base, scroll_offset, hitbox, window, cx)
                        })
                    } else {
                        f(style, base, scroll_offset, hitbox, window, cx)
                    }
                })
            } else if invisible {
                window.with_invisible_contents(true, |window| {
                    f(style, base, scroll_offset, hitbox, window, cx)
                })
            } else {
                f(style, base, scroll_offset, hitbox, window, cx)
            };
            if pushed_group {
                window.prepaint_group_hover.pop();
            }
            if this.scroll_offset().is_some() {
                window.end_scrolled_content(bounds);
            }
            result
        };

        let run_with_clip = |this: &mut Self, style: &S, window: &mut Window| {
            if has_clip {
                window.with_content_clip(
                    // Учитываем точные края рамки при проверке попадания указателя.
                    style.overflow_clip(&this.base_style, bounds, window),
                    |window| run_clipped(this, style, window),
                )
            } else {
                run_clipped(this, style, window)
            }
        };

        if has_text_style && needs_text_style {
            if MOVE_TEXT_STYLE {
                window.push_text_style(style.take_text(&mut self.base_style));
                let result = run_with_clip(self, style, window);
                if let Some(popped) = window.pop_text_style() {
                    style.restore_text(&mut self.base_style, popped);
                }
                result
            } else {
                window.with_text_style(Some(style.clone_text(&self.base_style)), |window| {
                    run_with_clip(self, style, window)
                })
            }
        } else {
            run_with_clip(self, style, window)
        }
    }

    /// Whether the visibility depends on what the pointer is over, which is only known in paint.
    fn pointer_decides_visibility(&self, cx: &App) -> bool {
        let Some(interactive) = self.interactive() else {
            return false;
        };
        let sets_visibility = |style: &StyleRefinement| style.visibility.is_some();
        interactive
            .hover_style
            .as_deref()
            .is_some_and(sets_visibility)
            || interactive.extra.as_deref().is_some_and(|extra| {
                extra
                    .group_hover_style
                    .as_ref()
                    .is_some_and(|group| sets_visibility(&group.style))
            })
            || interactive
                .drag_drop
                .as_ref()
                .zip(cx.active_drag_value())
                .is_some_and(|(drag, dragged)| {
                    let dragged_type = dragged.as_ref().type_id();
                    let own = drag.drag_over_styles.iter().map(|(ty, _)| ty);
                    let groups = drag.group_drag_over_styles.iter().map(|(ty, _)| ty);
                    own.chain(groups).any(|ty| *ty == dragged_type)
                })
    }

    fn should_insert_hitbox(
        &self,
        mouse_cursor: Option<CursorStyle>,
        window: &Window,
        cx: &App,
    ) -> bool {
        if mouse_cursor.is_some() || window.is_inspector_picking(cx) {
            return true;
        }
        let Some(interactive) = self.interactive() else {
            return false;
        };
        interactive.hitbox_behavior != HitboxBehavior::Normal
            || interactive.hover_style.is_some()
            || !interactive.mouse_listeners.is_empty()
            || !interactive.click_listeners.is_empty()
            || interactive.extra.as_deref().is_some_and(|extra| {
                extra.window_control.is_some()
                    || extra.group.is_some()
                    || extra.scroll_offset.is_some()
                    || extra.tracked_focus_handle.is_some()
                    || extra.group_hover_style.is_some()
                    || extra.active_style.is_some()
                    || extra.group_active_style.is_some()
                    || extra.hover_listener.is_some()
                    || !extra.aux_click_listeners.is_empty()
                    || extra.tooltip_builder.is_some()
            })
            || interactive.drag_drop.as_ref().is_some_and(|drag| {
                drag.drag_listener.is_some()
                    || !drag.drop_listeners.is_empty()
                    || !drag.drag_over_styles.is_empty()
                    || !drag.group_drag_over_styles.is_empty()
            })
    }

    pub(super) fn update_scroll_anchor(&self, origin: Point<Pixels>, window: &Window) {
        let Some(anchor) = self.extra().and_then(|extra| extra.scroll_anchor.as_ref()) else {
            return;
        };
        let offset = window.element_offset();
        let ancestor_offset = offset - window.pixel_snap_point(anchor.handle.offset());
        *anchor.last_origin.borrow_mut() =
            origin - window.pixel_snap_point(offset) + window.pixel_snap_point(ancestor_offset);
    }

    fn clamp_scroll_position(
        &mut self,
        bounds: Bounds<Pixels>,
        content_size: Size<Pixels>,
        display: Display,
        overflow: Point<Overflow>,
        window: &mut Window,
    ) -> Point<Pixels> {
        let Some(extra) = self.extra_opt_mut() else {
            return Point::default();
        };
        fn scroll_extent(content: Pixels, insets: Pixels, viewport: Pixels) -> PrecisePixels {
            let extent = PrecisePixels::from(content) + PrecisePixels::from(insets)
                - PrecisePixels::from(viewport);
            extent.round_to_hundredth().max(PrecisePixels::ZERO)
        }

        if display == Display::None {
            // A hidden element has no layout to clamp to. Keep the offset and any
            // pending scroll request for when it is shown again.
            if let Some(scroll_handle) = extra.tracked_scroll_handle.as_ref() {
                let mut scroll_handle_state = scroll_handle.0.borrow_mut();
                scroll_handle_state.max_offset = Point::default();
                scroll_handle_state.bounds = bounds;
            }
            extra.scroll_max = Point::default();
            return Point::default();
        }

        if let Some(scroll_offset) = extra.scroll_offset.as_ref() {
            let mut scroll_to_bottom = false;
            let handle = extra.tracked_scroll_handle.as_ref();
            // A uniform list lays out its own rows and doesn't use the scrollbar gutter.
            let gutter = if extra.uniform_scroll_max_y.is_none() {
                window.element_scrollbar_gutter()
            } else {
                Size::default()
            };
            let mut update_scroll_handle = |window: &mut Window| {
                let Some(scroll_handle) = handle else {
                    return;
                };
                {
                    let mut scroll_handle_state = scroll_handle.0.borrow_mut();
                    scroll_handle_state.overflow = overflow;
                    scroll_handle_state.scrollbar_gutter = gutter;
                    // Scrolling to an item needs this frame's bounds and overflow.
                    // What the handle remembers is from the last frame, and is
                    // empty the first time the element is drawn.
                    scroll_handle_state.bounds = bounds;
                    scroll_handle_state.border = window.element_border();
                    scroll_to_bottom = mem::take(&mut scroll_handle_state.scroll_to_bottom);
                }
                scroll_handle.scroll_to_active_item();
            };
            let tracked_scroll_handle = extra
                .tracked_scroll_handle
                .as_ref()
                .map(|handle| handle.0.borrow_mut());

            let insets = window.element_padding() + window.element_border();
            let mut insets = size(insets.left + insets.right, insets.top + insets.bottom);
            // Taffy keeps the scrollbar gutter out of the children's space on each axis, so
            // scrolling has to reach past it too. A visible overflow can't scroll programmatically.
            if allows_programmatic_scroll(overflow.x) {
                insets.width += gutter.width;
            }
            if allows_programmatic_scroll(overflow.y) {
                insets.height += gutter.height;
            }
            // The floating point values produced by Taffy and ours often vary
            // slightly after ~5 decimal places. This can lead to cases where after
            // subtracting these, the container becomes scrollable for less than
            // 0.00000x pixels. As we generally don't benefit from a precision that
            // high for the maximum scroll, we round the scroll max to 2 decimal
            // places here.
            let scroll_max = point(
                scroll_extent(content_size.width, insets.width, bounds.size.width),
                extra.uniform_scroll_max_y.unwrap_or_else(|| {
                    scroll_extent(content_size.height, insets.height, bounds.size.height)
                }),
            );
            // Clamp scroll offset in case scroll max is smaller now (e.g., if children
            // were removed or the bounds became larger).
            if let Some(mut scroll_handle_state) = tracked_scroll_handle {
                scroll_handle_state.max_offset = scroll_max;
                drop(scroll_handle_state);
                update_scroll_handle(window);
            }
            let tracked_scroll_handle = handle.map(|handle| handle.0.borrow_mut());
            let mut scroll_offset = scroll_offset.borrow_mut();

            scroll_offset.x = scroll_offset.x.clamp(-scroll_max.x, PrecisePixels::ZERO);
            if scroll_to_bottom && matches!(overflow.y, Overflow::Scroll | Overflow::Hidden) {
                scroll_offset.y = -scroll_max.y;
            } else {
                scroll_offset.y = scroll_offset.y.clamp(-scroll_max.y, PrecisePixels::ZERO);
            }

            if let Some(mut scroll_handle_state) = tracked_scroll_handle {
                // Запоминаем позицию после ограничения по размеру содержимого.
                // Само ограничение не должно отменять отложенную прокрутку.
                if scroll_handle_state.active_item_hidden
                    && let Some(item) = scroll_handle_state.active_item.as_mut()
                {
                    item.hidden_at = Some(*scroll_offset);
                }
                scroll_handle_state.max_offset = scroll_max;
                scroll_handle_state.bounds = bounds;
                // Clamping the offset above must not drop the request.
                if let Some(item) = scroll_handle_state.active_item.as_mut() {
                    item.waiting_at = Some(*scroll_offset);
                }
            }
            extra.scroll_max = scroll_max;

            scroll_offset.map(Pixels::from)
        } else {
            Point::default()
        }
    }

    /// Paint this element according to this interactivity state's configured styles
    /// and bind the element's mouse and keyboard events.
    ///
    /// content_size is the size of the content of the element, which may be larger than the
    /// element's bounds if the element is scrollable.
    ///
    /// the final computed style will be passed to the provided function, along
    /// with the current scroll offset
    pub fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, &mut Window, &mut App),
    ) {
        self.with_own_drag_group(hitbox, window, cx, |this, window, cx| {
            this.paint_in_groups_resolved(
                PaintTarget {
                    global_id,
                    inspector_id: _inspector_id,
                    bounds,
                    hitbox,
                },
                window,
                cx,
                f,
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_div_interactive(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        hitbox: Option<&Hitbox>,
        needs_text_style: bool,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut Window, &mut App),
    ) {
        self.with_own_drag_group(hitbox, window, cx, |this, window, cx| {
            this.paint_in_groups_div(
                PaintTarget {
                    global_id,
                    inspector_id,
                    bounds,
                    hitbox,
                },
                needs_text_style,
                window,
                cx,
                f,
            );
        });
    }

    #[inline]
    fn with_own_drag_group(
        &mut self,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut Self, &mut Window, &mut App),
    ) {
        // Without a group of that name around it, the element's own group decides whether the
        // element is dragged over.
        let own_group = hitbox
            .filter(|_| cx.has_active_drag())
            .and_then(|hitbox| {
                let group = self.extra()?.group.clone()?;
                Some((hitbox, group))
            })
            .filter(|(_, group)| {
                let styled = self
                    .interactive()
                    .and_then(|interactive| interactive.drag_drop.as_ref())
                    .is_some_and(|drag| {
                        let mut styles = drag.group_drag_over_styles.iter();
                        styles.any(|(_, style)| style.group == *group)
                    });
                styled && GroupHitboxes::get(group, window, cx).is_none()
            });
        if let Some((hitbox, group)) = &own_group {
            GroupHitboxes::push_own(group, hitbox, window, cx);
        }
        f(self, window, cx);
        if let Some((_, group)) = &own_group {
            GroupHitboxes::pop(group, cx);
        }
    }

    #[inline]
    fn check_focus_layout_change(
        &self,
        conditions: StyleConditions,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Layout asks the last frame whether the element is inside the focused one, which
        // is wrong in the frame it appears or moves. Lay it out again if the next layout
        // gets another answer. It doesn't when another element tracks the same handle
        // elsewhere, and then this must not redraw forever.
        if let Some(laid_out_in_focus) = self
            .interactive()
            .and_then(|interactive| interactive.laid_out_in_focus)
            && laid_out_in_focus != conditions.in_focus
            && let Some(handle) = self
                .extra()
                .and_then(|extra| extra.tracked_focus_handle.clone())
        {
            let current_view = window.current_view();
            window.defer(cx, move |window, cx| {
                if handle.within_focused(window, cx) != laid_out_in_focus {
                    cx.notify(current_view);
                }
            });
        }
    }

    fn paint_in_groups_resolved(
        &mut self,
        target: PaintTarget<'_>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&Style, &mut Window, &mut App),
    ) {
        let PaintTarget {
            global_id,
            inspector_id: _inspector_id,
            bounds,
            hitbox,
        } = target;
        self.hovered = hitbox.map(|hitbox| hitbox.id.is_hovered_unrecorded(window));
        self.with_interactivity_state_mut(global_id, window, |this, element_state, window| {
            let conditions = this.style_conditions(hitbox, element_state.as_deref(), window, cx);
            this.check_focus_layout_change(conditions, window, cx);
            let mut resolved = if let Some(resolved) = this.take_resolved_style(conditions, cx) {
                resolved
            } else {
                this.compute_resolved_style(conditions, hitbox, window, cx)
            };
            let has_text_style = resolved.has_text_style;
            this.paint_with_style::<Style, false>(
                &mut resolved.style,
                has_text_style,
                global_id,
                _inspector_id,
                bounds,
                hitbox,
                true,
                element_state,
                window,
                cx,
                f,
            );
        });
    }

    fn paint_in_groups_div(
        &mut self,
        target: PaintTarget<'_>,
        needs_text_style: bool,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut Window, &mut App),
    ) {
        let PaintTarget {
            global_id,
            inspector_id: _inspector_id,
            bounds,
            hitbox,
        } = target;
        self.hovered = hitbox.map(|hitbox| hitbox.id.is_hovered_unrecorded(window));
        self.with_interactivity_state_mut(global_id, window, |this, element_state, window| {
            let conditions = this.style_conditions(hitbox, element_state.as_deref(), window, cx);
            this.check_focus_layout_change(conditions, window, cx);
            let has_drag_over = hitbox.is_some()
                && cx.has_active_drag()
                && this
                    .interactive()
                    .and_then(|interactive| interactive.drag_drop.as_ref())
                    .is_some();
            if conditions.is_empty() && !has_drag_over {
                let has_text_style = this.base_style.text.is_some();
                let mut base_style = BaseStyle;
                this.paint_with_style::<BaseStyle, true>(
                    &mut base_style,
                    has_text_style,
                    global_id,
                    _inspector_id,
                    bounds,
                    hitbox,
                    needs_text_style,
                    element_state,
                    window,
                    cx,
                    |_, window, cx| f(window, cx),
                );
                return;
            }
            let mut resolved = if let Some(resolved) = this.take_resolved_style(conditions, cx) {
                resolved
            } else {
                this.compute_resolved_style(conditions, hitbox, window, cx)
            };
            let has_text_style = resolved.has_text_style;
            this.paint_with_style::<Style, true>(
                &mut resolved.style,
                has_text_style,
                global_id,
                _inspector_id,
                bounds,
                hitbox,
                needs_text_style,
                element_state,
                window,
                cx,
                |_, window, cx| f(window, cx),
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_with_style<S: StyleSource, const MOVE_TEXT_STYLE: bool>(
        &mut self,
        style: &mut S,
        has_text_style: bool,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        hitbox: Option<&Hitbox>,
        needs_text_style: bool,
        element_state: Option<&mut InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&S, &mut Window, &mut App),
    ) {
        let opacity = style.opacity(&self.base_style);
        let visibility = style.visibility(&self.base_style);
        let display = style.display(&self.base_style);
        let overflow = style.overflow(&self.base_style);
        let mouse_cursor = style.mouse_cursor(&self.base_style);
        let allow_concurrent_scroll = style.allow_concurrent_scroll(&self.base_style);
        let restrict_scroll_to_axis = style.restrict_scroll_to_axis(&self.base_style);
        #[cfg(debug_assertions)]
        let debug = style.debug(&self.base_style);
        #[cfg(debug_assertions)]
        let debug_below = style.debug_below(&self.base_style);

        if let Some(scope) = self
            .interactive
            .as_deref_mut()
            .and_then(|interactive| interactive.drag_drop.as_mut())
            .and_then(|drag| drag.deferred_opacity_scope.take())
        {
            scope.set_painted(opacity);
        }

        #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
        if let Some(debug_selector) = self.extra().and_then(|extra| extra.debug_selector.as_ref()) {
            window
                .rendered_frame
                .record_debug_bounds(debug_selector.clone(), bounds);
        }

        self.paint_drag_over_handler(hitbox, window, cx);
        if let Some(hitbox) = hitbox
            && self.has_hover_style()
        {
            window.record_hover_style(GroupHitbox::Static(hitbox.id));
        }

        if visibility == Visibility::Hidden {
            self.paint_hover_group_handler(hitbox, element_state.as_deref(), window, cx);
            // A hover or an active style can show the element, or be what hides it.
            if let Some(hitbox) = hitbox {
                self.paint_hover_listener(hitbox, element_state.as_deref(), window);
            }
            if let Some(element_state) = element_state {
                if let Some(hitbox) = hitbox {
                    self.paint_on_hover_listeners(hitbox, element_state, visibility, window, cx);
                }
                if self.extra().is_some_and(|extra| {
                    extra.active_style.is_some() || extra.group_active_style.is_some()
                }) {
                    self.paint_active_state_listeners(None, element_state, window, cx);
                }
            }
            return;
        }
        if hitbox.is_none() {
            self.paint_hover_group_handler(hitbox, element_state.as_deref(), window, cx);
        }

        let tab_group = self
            .interactive()
            .and_then(|interactive| interactive.tab_group.then_some(interactive.tab_index))
            .flatten();
        let has_clip = overflow.x != Overflow::Visible || overflow.y != Overflow::Visible;
        let clip = if has_clip {
            style.overflow_clip(&self.base_style, bounds, window)
        } else {
            None
        };
        let push_text = has_text_style && needs_text_style;
        let mut moved_text = if push_text && MOVE_TEXT_STYLE {
            Some(style.take_text(&mut self.base_style))
        } else {
            None
        };
        let mut cloned_text = if push_text && !MOVE_TEXT_STYLE {
            Some(style.clone_text(&self.base_style))
        } else {
            None
        };

        let paint_inner = |window: &mut Window| {
            let pending_paint = style.paint_before_children(&self.base_style, bounds, window, cx);
            let run_clipped = |window: &mut Window| {
                let focus_handle = self
                    .extra()
                    .and_then(|extra| extra.tracked_focus_handle.clone())
                    .filter(|_| display != Display::None);
                let paint = |window: &mut Window| {
                    if let Some(hitbox) = hitbox {
                        #[cfg(debug_assertions)]
                        self.paint_debug_info(global_id, hitbox, debug, debug_below, window, cx);

                        if cx.has_active_drag() {
                            if let Some(mouse_cursor) = cx.active_drag_cursor_style() {
                                window.set_window_cursor_style(mouse_cursor);
                            }
                        } else if let Some(mouse_cursor) = mouse_cursor {
                            window.set_cursor_style(mouse_cursor, hitbox);
                        }

                        if let Some(area) = self.extra().and_then(|extra| extra.window_control) {
                            window.insert_window_control_hitbox(area, hitbox.id);
                        }

                        self.paint_mouse_listeners(hitbox, element_state, window, cx);

                        if let Some(group) = self.extra().and_then(|extra| extra.group.clone()) {
                            let prepaint_group_contains_mouse =
                                self.interactive().is_some_and(|interactive| {
                                    interactive.prepaint_group_contains_mouse
                                });
                            GroupHitboxes::push(
                                group,
                                hitbox.id,
                                prepaint_group_contains_mouse,
                                window,
                                cx,
                            );
                        }

                        self.paint_scroll_listener(
                            hitbox,
                            overflow,
                            allow_concurrent_scroll,
                            restrict_scroll_to_axis,
                            window,
                            cx,
                        );
                    }

                    self.paint_keyboard_listeners(window, cx);

                    if window.a11y.is_active()
                        && let Some(global_id) = global_id
                    {
                        let node_id = global_id.accesskit_node_id();
                        window.a11y.mark_hitbox_painted(node_id);
                        if let Some(aria) = self
                            .interactive
                            .as_deref_mut()
                            .and_then(|interactive| interactive.aria.as_deref_mut())
                            && !aria.action_listeners.is_empty()
                        {
                            for (action, listener) in aria.action_listeners.drain(..) {
                                window.on_a11y_action(node_id, action, listener);
                            }
                        }
                    }

                    f(style, window, cx);

                    if let Some(_hitbox) = hitbox {
                        #[cfg(any(feature = "inspector", debug_assertions))]
                        window.insert_inspector_hitbox(_hitbox.id, _inspector_id, cx);

                        if let Some(group) = self.extra().and_then(|extra| extra.group.as_ref()) {
                            GroupHitboxes::pop(group, cx);
                        }
                    }
                };
                if tab_group.is_some() || focus_handle.is_some() {
                    window.with_element_tab_group(tab_group, focus_handle, paint);
                } else {
                    paint(window);
                }
            };

            let run_with_clip = |window: &mut Window| {
                if has_clip {
                    window.with_content_clip(clip, run_clipped);
                } else {
                    run_clipped(window);
                }
            };

            if push_text {
                if let Some(text) = moved_text.take() {
                    window.push_text_style(text);
                    run_with_clip(window);
                    window.pop_text_style_discard();
                } else {
                    window.with_text_style(cloned_text.take(), run_with_clip);
                }
            } else {
                run_with_clip(window);
            }
            pending_paint.finish(window, cx);
        };

        if opacity.is_some() {
            window.with_element_opacity(opacity, paint_inner);
        } else {
            paint_inner(window);
        }
    }

    #[cfg(debug_assertions)]
    fn paint_debug_info(
        &self,
        global_id: Option<&GlobalElementId>,
        hitbox: &Hitbox,
        debug: bool,
        debug_below: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        use crate::{BorderStyle, TextAlign};

        if let Some(global_id) = global_id
            && (debug || debug_below || cx.has_global::<crate::DebugBelow>())
            && hitbox.is_hovered(window)
        {
            const FONT_SIZE: crate::Pixels = crate::Pixels(10.);
            let element_id = format!("{global_id:?}");
            let str_len = element_id.len();

            let render_debug_text = |window: &mut Window| {
                if let Some(text) = window
                    .text_system()
                    .shape_text(
                        element_id.into(),
                        FONT_SIZE,
                        &[window.text_style().to_run(str_len)],
                        None,
                        None,
                    )
                    .ok()
                    .and_then(|mut text| text.pop())
                {
                    text.paint(hitbox.origin, FONT_SIZE, TextAlign::Left, None, window, cx)
                        .ok();

                    let text_bounds = crate::Bounds {
                        origin: hitbox.origin,
                        size: text.size(FONT_SIZE),
                    };
                    if let Some(source_location) = self.source_location
                        && text_bounds.contains(&window.mouse_position())
                        && window.modifiers().secondary(cx)
                    {
                        let secondary_held = window.modifiers().secondary(cx);
                        window.on_key_event({
                            move |e: &crate::ModifiersChangedEvent, _phase, window, cx| {
                                if e.modifiers.secondary(cx) != secondary_held
                                    && text_bounds.contains(&window.mouse_position())
                                {
                                    window.refresh();
                                }
                            }
                        });

                        let was_hovered = hitbox.is_hovered(window);
                        let current_view = window.current_view();
                        window.on_mouse_event({
                            let hitbox = hitbox.clone();
                            move |_: &MouseMoveEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture {
                                    let hovered = hitbox.is_hovered(window);
                                    if hovered != was_hovered {
                                        cx.notify(current_view)
                                    }
                                }
                            }
                        });

                        window.on_mouse_event({
                            let hitbox = hitbox.clone();
                            move |e: &crate::MouseDownEvent, phase, window, cx| {
                                if text_bounds.contains(&e.position)
                                    && phase.capture()
                                    && hitbox.is_hovered(window)
                                {
                                    cx.stop_propagation();
                                    let Ok(dir) = std::env::current_dir() else {
                                        return;
                                    };

                                    eprintln!(
                                        "This element was created at:\n{}:{}:{}",
                                        dir.join(source_location.file()).to_string_lossy(),
                                        source_location.line(),
                                        source_location.column()
                                    );
                                }
                            }
                        });
                        window.paint_quad(crate::outline(
                            crate::Bounds {
                                origin: hitbox.origin
                                    + crate::point(crate::px(0.), FONT_SIZE - crate::px(2.)),
                                size: crate::Size {
                                    width: text_bounds.size.width,
                                    height: crate::px(1.),
                                },
                            },
                            crate::red(),
                            BorderStyle::default(),
                        ))
                    }
                }
            };

            window.with_text_style(
                Some(crate::TextStyleRefinement {
                    color: Some(crate::red()),
                    line_height: Some(FONT_SIZE.into()),
                    background_color: Some(crate::white()),
                    ..Default::default()
                }),
                render_debug_text,
            )
        }
    }

    fn is_clipped_out_at_root(&self, hitbox_id: HitboxId, window: &Window) -> bool {
        window.rendered_frame.records.is_at_root()
            && self
                .interactive()
                .and_then(|interactive| interactive.recorded_hitbox)
                .is_some_and(|(id, clipped_out)| id == hitbox_id && clipped_out)
    }

    fn paint_mouse_listeners(
        &mut self,
        hitbox: &Hitbox,
        mut element_state: Option<&mut InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.interactive.is_none() {
            return;
        }
        let hitbox_clipped_out = self.is_clipped_out_at_root(hitbox.id, window);
        let is_focused = self
            .extra()
            .and_then(|extra| extra.tracked_focus_handle.as_ref())
            .map(|handle| handle.is_focused(window))
            .unwrap_or(false);

        let tracks_active = self.tracks_active();
        let has_mouse_listeners = self
            .interactive()
            .is_some_and(|interactive| !interactive.mouse_listeners.is_empty());
        let merge_focus_into_mouse_down =
            element_state.is_some() && !has_mouse_listeners && tracks_active;
        let merged_focus_handle = if merge_focus_into_mouse_down {
            self.extra()
                .and_then(|extra| extra.tracked_focus_handle.clone())
        } else {
            // If this element can be focused, register a mouse down listener
            // that will automatically transfer focus when hitting the element.
            // This behavior can be suppressed by using `cx.prevent_default()`.
            if !hitbox_clipped_out
                && let Some(focus_handle) = self
                    .extra()
                    .and_then(|extra| extra.tracked_focus_handle.clone())
            {
                let hitbox = hitbox.clone();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.is_hovered(window)
                        && !window.default_prevented()
                    {
                        window.focus(&focus_handle, cx);
                        // If there is a parent that is also focusable, prevent it
                        // from transferring focus because we already did so.
                        window.prevent_default();
                    }
                });
            }
            None
        };

        let (
            mut drag_listener,
            drop_listeners,
            can_drop_predicate,
            click_listeners,
            aux_click_listeners,
        ) = if let Some(interactive) = self.interactive.as_deref_mut() {
            window.on_element_mouse_events(hitbox, interactive.mouse_listeners.drain(..));
            let (drag_listener, drop_listeners, can_drop_predicate) = interactive
                .drag_drop
                .as_mut()
                .map(|drag| {
                    (
                        drag.drag_listener.take(),
                        mem::take(&mut drag.drop_listeners),
                        drag.can_drop_predicate.take(),
                    )
                })
                .unwrap_or_default();
            let click_listeners = mem::take(&mut interactive.click_listeners);
            let aux_click_listeners = interactive
                .extra
                .as_deref_mut()
                .map(|extra| mem::take(&mut extra.aux_click_listeners))
                .unwrap_or_default();
            (
                drag_listener,
                drop_listeners,
                can_drop_predicate,
                click_listeners,
                aux_click_listeners,
            )
        } else {
            Default::default()
        };

        let hover_style = self
            .interactive()
            .and_then(|fields| fields.hover_style.as_ref());
        let group_hover_style = self
            .extra()
            .and_then(|extra| extra.group_hover_style.as_ref());
        let group_hover_hitbox = group_hover_style
            .and_then(|style| self.styling_group(&style.group, Some(hitbox), window, cx));
        let has_hover_style = hover_style.is_some();
        let painted_hovered = has_hover_style && !hitbox_clipped_out && hitbox.is_hovered(window);
        let painted_group_hovered = group_hover_hitbox
            .as_ref()
            .is_some_and(|group_hitbox| group_hitbox.is_hovered(window));
        if let Some(group_hitbox) = &group_hover_hitbox {
            window.record_hover_style(group_hitbox.clone());
        }

        // Layout runs before the hit test and used the stored state, so lay the element out again if
        // content moved under a still pointer. A hover style can move the element off the pointer,
        // which would never settle, so give up until the two agree again.
        if let Some(state) = element_state.as_deref_mut()
            && let Some(hover_state) = &state.hover_state
        {
            let previous = hover_state.get();
            let mut painted_hover = previous;
            if has_hover_style {
                painted_hover.element = painted_hovered;
            }
            if group_hover_style.is_some() {
                painted_hover.group = painted_group_hovered;
            }
            if previous != painted_hover {
                let needs_layout = (previous.element != painted_hover.element
                    && hover_style.is_some_and(|style| !style.only_affects_paint()))
                    || (previous.group != painted_hover.group
                        && group_hover_style
                            .is_some_and(|group| !group.style.only_affects_paint()));
                if !needs_layout
                    || cx.has_active_drag()
                    || window.pointer_outside()
                    || window.last_input_was_touch()
                    || (previous != ElementHoverState::default()
                        && window.last_input_was_keyboard())
                {
                    hover_state.set(painted_hover);
                } else {
                    let frame = window.rendered_frame.records.frame_generation as u32;
                    let elapsed = frame.wrapping_sub(state.last_hover_mismatch);
                    state.last_hover_mismatch = frame;
                    if elapsed > 1 {
                        state.hover_corrections = 0;
                    }
                    if (elapsed != 0 || state.hover_corrections == 0)
                        && state.hover_corrections < MAX_HOVER_CORRECTIONS
                    {
                        state.hover_corrections += 1;
                        hover_state.set(painted_hover);
                        let current_view = window.current_view();
                        window.defer(cx, move |_, cx| cx.notify(current_view));
                    }
                }
            }
        }

        let merged_hover_listener = if drag_listener.is_none()
            && (has_hover_style || group_hover_hitbox.is_some())
            && self.has_hover_listener()
            && let Some(state) = element_state.as_deref_mut()
        {
            self.prepare_hover_listener(hitbox, state, Visibility::Visible, window, cx)
        } else {
            None
        };

        if has_hover_style && group_hover_hitbox.is_none() && merged_hover_listener.is_none() {
            self.paint_hover_listener(hitbox, element_state.as_deref(), window);
        } else if has_hover_style || group_hover_hitbox.is_some() {
            let hover_state = element_state
                .as_ref()
                .and_then(|state| state.hover_state.clone());
            let hitbox_id = hitbox.id;
            let current_view = window.current_view();

            let update_style = move |window: &mut Window, cx: &mut App| {
                let mut should_notify = false;
                if has_hover_style {
                    let hovered = hitbox_id.is_hovered(window);
                    let state_changed = hover_state.as_ref().is_some_and(|state| {
                        let mut hover = state.get();
                        let prev = mem::replace(&mut hover.element, hovered);
                        state.set(hover);
                        prev != hovered
                    });
                    should_notify |= state_changed || hovered != painted_hovered;
                }
                if let Some(group_hitbox_id) = &group_hover_hitbox {
                    let group_hovered = group_hitbox_id.is_hovered(window);
                    let state_changed = hover_state.as_ref().is_some_and(|state| {
                        let mut hover = state.get();
                        let prev = mem::replace(&mut hover.group, group_hovered);
                        state.set(hover);
                        prev != group_hovered
                    });
                    should_notify |= state_changed || group_hovered != painted_group_hovered;
                }
                // A drag hides hover styles, and its end redraws them all.
                if should_notify && !cx.has_active_drag() {
                    cx.notify(current_view);
                }
            };

            if let Some(on_hover) = merged_hover_listener {
                window.on_any_mouse_event(move |event, phase, window, cx| {
                    if phase == DispatchPhase::Capture
                        && (event.is::<MouseMoveEvent>()
                            || event
                                .downcast_ref::<ScrollEvent>()
                                .is_some_and(|scroll| scroll.source == ScrollSource::Pointer))
                    {
                        update_style(window, cx);
                    }
                    on_hover(event, phase, window, cx);
                });
            } else {
                window.on_hover_input(update_style);
            }
        }

        if let Some(element_state) = element_state {
            let active_group_hitbox = tracks_active
                .then(|| {
                    self.extra()
                        .and_then(|extra| extra.group_active_style.as_ref())
                        .and_then(|group_active| {
                            self.styling_group(&group_active.group, Some(hitbox), window, cx)
                        })
                })
                .flatten();
            let has_pending_press = tracks_active
                && (element_state
                    .active_press
                    .as_ref()
                    .is_some_and(|press| press.get().is_some())
                    || element_state
                        .pending_mouse_down
                        .as_ref()
                        .is_some_and(|press| press.borrow().is_some()));
            let skip_clipped_active_listeners = hitbox_clipped_out
                && !is_focused
                && !has_pending_press
                && active_group_hitbox.is_none()
                && drag_listener.is_none()
                && drop_listeners.is_empty();

            if tracks_active && !skip_clipped_active_listeners {
                let active_press = element_state
                    .active_press
                    .get_or_insert_with(Default::default)
                    .clone();
                let has_click_or_drag = !click_listeners.is_empty()
                    || !aux_click_listeners.is_empty()
                    || drag_listener.is_some();

                if has_click_or_drag {
                    let pending_mouse_down = element_state
                        .pending_mouse_down
                        .get_or_insert_with(Default::default)
                        .clone();
                    let has_aux_click_listeners = !aux_click_listeners.is_empty();

                    if active_group_hitbox.is_none() && merged_focus_handle.is_none() {
                        let pending_mouse_down = pending_mouse_down.clone();
                        let active_press = active_press.clone();
                        let hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _cx| {
                            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                                if !window.default_prevented() {
                                    record_active_press(&active_press, event, false, true, window);
                                }
                                if event.button == MouseButton::Left || has_aux_click_listeners {
                                    record_pending_mouse_down(&pending_mouse_down, event, window);
                                }
                            }
                        });
                    } else {
                        let pending_mouse_down = pending_mouse_down.clone();
                        let active_press = active_press.clone();
                        let hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble {
                                let element_hovered = hitbox.is_hovered(window);
                                if !window.default_prevented() {
                                    let group_hovered = active_group_hitbox.as_ref().is_some_and(
                                        |group_hitbox_id| group_hitbox_id.is_hovered(window),
                                    );
                                    if group_hovered || element_hovered {
                                        record_active_press(
                                            &active_press,
                                            event,
                                            group_hovered,
                                            element_hovered,
                                            window,
                                        );
                                    }
                                }
                                if element_hovered
                                    && (event.button == MouseButton::Left
                                        || has_aux_click_listeners)
                                {
                                    record_pending_mouse_down(&pending_mouse_down, event, window);
                                }
                                if element_hovered
                                    && !window.default_prevented()
                                    && let Some(focus_handle) = &merged_focus_handle
                                {
                                    window.focus(focus_handle, cx);
                                    window.prevent_default();
                                }
                            }
                        });
                    }

                    if drag_listener.is_some() {
                        let active_press = active_press.clone();
                        let drag_cursor_style = self.base_style.mouse_cursor;
                        let pending_mouse_down = pending_mouse_down.clone();
                        let origin = hitbox.origin;
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture {
                                // The button may have been released while the pointer was outside.
                                if event.pressed_button.is_none()
                                    && pending_mouse_down.borrow_mut().take().is_some()
                                {
                                    active_press.set(None);
                                    window.refresh();
                                }
                                return;
                            }

                            let mut pending_mouse_down = pending_mouse_down.borrow_mut();
                            if event.dragging()
                                && let Some(press) = pending_mouse_down.as_ref()
                                && press.event.button == MouseButton::Left
                                && press.is_current(window)
                                && !cx.has_active_drag()
                                && (event.position - press.event.position).magnitude()
                                    > DRAG_THRESHOLD
                                && let Some(listener) = drag_listener.take()
                            {
                                let mouse_down = &press.event;
                                active_press.set(None);
                                let cursor_offset = mouse_down.position - origin;
                                let drag = (listener.render)(
                                    listener.value.as_ref(),
                                    cursor_offset,
                                    window,
                                    cx,
                                );
                                let external_payload_source =
                                    listener.external_payload.map(|external_payload| {
                                        let value = listener.value.clone();
                                        Box::new(move |window: &mut Window, cx: &mut App| {
                                            external_payload(value.as_ref(), window, cx)
                                        })
                                            as ExternalDragPayloadSource
                                    });
                                window.track_preheld_drag_buttons(mouse_down.button);
                                cx.start_local_drag(
                                    window.window_handle().window_id(),
                                    AnyDrag {
                                        view: drag,
                                        value: listener.value,
                                        cursor_offset,
                                        cursor_style: drag_cursor_style,
                                        external_payload_source,
                                    },
                                );
                                pending_mouse_down.take();
                                window.refresh();
                                cx.stop_propagation();
                            }
                        });
                    }

                    if is_focused {
                        let pending_keyboard_down = element_state
                            .pending_keyboard_down
                            .get_or_insert_with(Default::default)
                            .clone();

                        // Run this button's handlers between tracking the press and dispatching
                        // the default click. They can move focus or stop an intervening key event.
                        let (down_listeners, up_listeners) = self
                            .interactive
                            .as_deref_mut()
                            .and_then(|interactive| interactive.keyboard.as_mut())
                            .map(|keyboard| {
                                (
                                    mem::take(&mut keyboard.key_down_listeners),
                                    mem::take(&mut keyboard.key_up_listeners),
                                )
                            })
                            .unwrap_or_default();

                        window.on_key_event({
                            let pending_keyboard_down = pending_keyboard_down.clone();
                            move |event: &KeyDownEvent, phase, window, cx| {
                                let stroke = &event.keystroke;
                                let activation = matches!(stroke.key.as_str(), "enter" | "space")
                                    && !stroke.modifiers.modified();
                                // A repeat belongs to the original press, even if focus moved.
                                let repeat = activation && event.is_held;
                                if phase.bubble() && !repeat {
                                    // Track the original generation before a handler can move focus
                                    // away and back, or dispatch another key that cancels the press.
                                    pending_keyboard_down.set(
                                        (activation && !window.default_prevented())
                                            .then_some(window.focus_generation()),
                                    );
                                }
                                for listener in &down_listeners {
                                    listener(event, phase, window, cx);
                                    if !cx.is_propagating() {
                                        break;
                                    }
                                }
                                if !repeat && (window.default_prevented() || !cx.is_propagating()) {
                                    pending_keyboard_down.set(None);
                                }
                            }
                        });

                        window.on_key_event({
                            let click_listeners = click_listeners.clone();
                            let hitbox = hitbox.clone();
                            move |event: &KeyUpEvent, phase, window, cx| {
                                // The key that moved the focus here may come up only after Enter
                                // or Space went down. It isn't part of that press.
                                let key = event.keystroke.key.as_str();
                                let ends_press = matches!(key, "enter" | "space")
                                    || window.key_was_pressed_in_focus(key);
                                let pending = if phase.bubble() && ends_press {
                                    pending_keyboard_down.take()
                                } else {
                                    None
                                };
                                for listener in &up_listeners {
                                    listener(event, phase, window, cx);
                                    if !cx.is_propagating() {
                                        if phase.capture() && ends_press {
                                            pending_keyboard_down.set(None);
                                        }
                                        return;
                                    }
                                }
                                if pending != Some(window.focus_generation())
                                    || window.default_prevented()
                                {
                                    return;
                                }
                                let stroke = &event.keystroke;
                                if stroke.modifiers.modified() {
                                    return;
                                }
                                let button = match stroke.key.as_str() {
                                    "enter" => KeyboardButton::Enter,
                                    "space" => KeyboardButton::Space,
                                    _ => return,
                                };
                                let click = ClickEvent::Keyboard(KeyboardClickEvent {
                                    button,
                                    bounds: hitbox.bounds,
                                });
                                for listener in &click_listeners {
                                    listener(&click, window, cx);
                                }
                            }
                        });
                    }

                    if drop_listeners.is_empty() {
                        let mut captured_mouse_down = None;
                        let hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            handle_click_and_active_mouse_up(
                                event,
                                phase,
                                &hitbox,
                                &pending_mouse_down,
                                &active_press,
                                &mut captured_mouse_down,
                                &click_listeners,
                                &aux_click_listeners,
                                window,
                                cx,
                            );
                        });
                    } else {
                        let mut captured_mouse_down = None;
                        let hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            handle_click_and_active_mouse_up(
                                event,
                                phase,
                                &hitbox,
                                &pending_mouse_down,
                                &active_press,
                                &mut captured_mouse_down,
                                &click_listeners,
                                &aux_click_listeners,
                                window,
                                cx,
                            );
                            if phase == DispatchPhase::Bubble && cx.is_propagating() {
                                dispatch_drop_listeners(
                                    &drop_listeners,
                                    can_drop_predicate.as_ref(),
                                    event,
                                    &hitbox,
                                    window,
                                    cx,
                                );
                            }
                        });
                    }
                } else {
                    if drop_listeners.is_empty() {
                        let active_press = active_press.clone();
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, window, _cx| {
                            if phase == DispatchPhase::Capture && active_press.take().is_some() {
                                window.refresh();
                            }
                        });
                    } else {
                        let active_press = active_press.clone();
                        let hitbox = hitbox.clone();
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            match phase {
                                DispatchPhase::Capture => {
                                    if active_press.take().is_some() {
                                        window.refresh();
                                    }
                                }
                                DispatchPhase::Bubble => {
                                    dispatch_drop_listeners(
                                        &drop_listeners,
                                        can_drop_predicate.as_ref(),
                                        event,
                                        &hitbox,
                                        window,
                                        cx,
                                    );
                                }
                            }
                        });
                    }

                    let hitbox = hitbox.clone();
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if phase == DispatchPhase::Bubble && !window.default_prevented() {
                            let group_hovered = active_group_hitbox
                                .as_ref()
                                .is_some_and(|group_hitbox_id| group_hitbox_id.is_hovered(window));
                            let element_hovered = hitbox.is_hovered(window);
                            if group_hovered || element_hovered {
                                record_active_press(
                                    &active_press,
                                    event,
                                    group_hovered,
                                    element_hovered,
                                    window,
                                );
                            }
                            if element_hovered && let Some(focus_handle) = &merged_focus_handle {
                                window.focus(focus_handle, cx);
                                window.prevent_default();
                            }
                        }
                    });
                }
            } else if !drop_listeners.is_empty() {
                let hitbox = hitbox.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble {
                        dispatch_drop_listeners(
                            &drop_listeners,
                            can_drop_predicate.as_ref(),
                            event,
                            &hitbox,
                            window,
                            cx,
                        );
                    }
                });
            }

            if self.has_hover_listener() {
                self.paint_on_hover_listeners(
                    hitbox,
                    element_state,
                    Visibility::Visible,
                    window,
                    cx,
                );
            }

            if let Some((tooltip_builder, tooltip_id, tooltip_show_delay)) =
                self.extra_opt_mut().and_then(|extra| {
                    extra
                        .tooltip_builder
                        .take()
                        .map(|builder| (builder, extra.tooltip_id, extra.tooltip_show_delay))
                })
            {
                let active_tooltip = element_state
                    .active_tooltip
                    .get_or_insert_with(Default::default)
                    .clone();
                let pending_mouse_down = element_state
                    .pending_mouse_down
                    .get_or_insert_with(Default::default)
                    .clone();
                let long_press_tooltip_active = element_state
                    .long_press_tooltip_active
                    .get_or_insert_with(Default::default)
                    .clone();

                let tooltip_is_hoverable = tooltip_builder.hoverable;
                let build_tooltip = Rc::new(move |window: &mut Window, cx: &mut App| {
                    Some(((tooltip_builder.build)(window, cx), tooltip_is_hoverable))
                });
                // This is called during prepaint, before the window's hit test is updated, so test
                // the hitboxes of this frame. The source hitbox is updated every prepaint, so the
                // check follows the element when it moves.
                let check_is_hovered_during_prepaint = Rc::new({
                    let pending_mouse_down = pending_mouse_down.clone();
                    let source_hitbox = element_state.tooltip_source_hitbox.clone();
                    move |window: &Window| {
                        !window.last_input_was_keyboard()
                            && pending_mouse_down.borrow().is_none()
                            && source_hitbox
                                .as_ref()
                                .and_then(|hitbox_id| hitbox_id.get())
                                .is_some_and(|hitbox_id| {
                                    hitbox_id.is_hovered_at(window.mouse_position(), window)
                                })
                    }
                });
                let check_is_hovered = Rc::new({
                    let hitbox = hitbox.clone();
                    move |window: &Window| {
                        pending_mouse_down.borrow().is_none() && hitbox.is_hovered(window)
                    }
                });
                register_tooltip_mouse_handlers(
                    &active_tooltip,
                    tooltip_id,
                    build_tooltip,
                    check_is_hovered,
                    check_is_hovered_during_prepaint,
                    long_press_tooltip_active,
                    tooltip_show_delay,
                    window,
                );
            }
        } else if !drop_listeners.is_empty() {
            let hitbox = hitbox.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    dispatch_drop_listeners(
                        &drop_listeners,
                        can_drop_predicate.as_ref(),
                        event,
                        &hitbox,
                        window,
                        cx,
                    );
                }
            });
        }
    }

    /// Paints the listeners behind `on_hover`. A hidden element stays hovered until the pointer
    /// leaves it, but doesn't start to be hovered.
    fn paint_on_hover_listeners(
        &mut self,
        hitbox: &Hitbox,
        element_state: &mut InteractiveElementState,
        visibility: Visibility,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(listener) =
            self.prepare_hover_listener(hitbox, element_state, visibility, window, cx)
        {
            window.on_any_mouse_event(listener);
        }
    }

    fn prepare_hover_listener(
        &mut self,
        hitbox: &Hitbox,
        element_state: &mut InteractiveElementState,
        visibility: Visibility,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<impl Fn(&dyn Any, DispatchPhase, &mut Window, &mut App) + use<>> {
        let (hover_listener, hover_listener_mode) = self.extra_opt_mut().and_then(|extra| {
            extra
                .hover_listener
                .take()
                .map(|listener| (listener, extra.hover_listener_mode))
        })?;
        let was_hovered = element_state
            .hover_listener_state
            .get_or_insert_with(Default::default)
            .clone();
        let has_mouse_down = element_state
            .pending_mouse_down
            .get_or_insert_with(Default::default)
            .clone();
        let hover_can_start = match visibility {
            Visibility::Visible => true,
            Visibility::Hidden => false,
        };
        let hover_listener = Rc::new(hover_listener);
        let hover_listener_state = was_hovered.clone();
        let update_hover = move |is_hovered: bool, window: &mut Window, cx: &mut App| {
            if is_hovered != hover_listener_state.get() && (hover_can_start || !is_hovered) {
                hover_listener_state.set(is_hovered);
                // The listener is told about the hover and doesn't handle the mouse move, so it
                // must not stop the event for the other elements.
                let was_propagating = cx.is_propagating();
                hover_listener(&is_hovered, window, cx);
                if was_propagating {
                    cx.propagate();
                }
            }
        };

        let follow_hit_test = {
            let update_hover = update_hover.clone();
            let has_mouse_down = has_mouse_down.clone();
            let was_hovered = was_hovered.clone();
            let hitbox = hitbox.clone();
            move |window: &mut Window, cx: &mut App| {
                if has_mouse_down.borrow().is_none() {
                    let is_hovered =
                        !cx.has_active_drag() && hover_listener_mode.is_hovered(&hitbox, window);
                    if is_hovered != was_hovered.get() && (hover_can_start || !is_hovered) {
                        let update_hover = update_hover.clone();
                        window.defer(cx, move |window, cx| {
                            update_hover(is_hovered, window, cx);
                        });
                    }
                }
            }
        };
        follow_hit_test(window, cx);
        window.on_hit_test_while_reused(follow_hit_test);

        let hitbox = hitbox.clone();
        let is_hovered = move |window: &Window, cx: &App| {
            has_mouse_down.borrow().is_none()
                && !cx.has_active_drag()
                && hover_listener_mode.is_hovered(&hitbox, window)
        };
        let listener = move |event: &dyn Any, phase, window: &mut Window, cx: &mut App| {
            if event.is::<MouseMoveEvent>() {
                let is_hovered_now = is_hovered(window, cx);
                // Hover ends in the capture phase, because the element that is hovered now
                // can stop the propagation of the event.
                if phase == DispatchPhase::Bubble || !is_hovered_now {
                    update_hover(is_hovered_now, window, cx);
                } else if hover_can_start && !was_hovered.get() {
                    // A child can stop the event too, so start hover after the dispatch
                    // unless the bubble phase gets here first.
                    let update_hover = update_hover.clone();
                    let is_hovered = is_hovered.clone();
                    window.defer(cx, move |window, cx| {
                        if is_hovered(window, cx) {
                            update_hover(true, window, cx);
                        }
                    });
                }
            } else if event.is::<MouseExitEvent>() {
                // The pointer can leave the window without a final MouseMove, so also
                // clear hover on MouseExited.
                update_hover(false, window, cx);
            }
        };
        Some(listener)
    }

    fn paint_hover_listener(
        &self,
        hitbox: &Hitbox,
        element_state: Option<&InteractiveElementState>,
        window: &mut Window,
    ) {
        if !self.has_hover_style() {
            return;
        }
        let hover_state = element_state.and_then(|state| state.hover_state.clone());
        if self.is_clipped_out_at_root(hitbox.id, window)
            && hover_state
                .as_ref()
                .is_none_or(|state| !state.get().element)
        {
            return;
        }
        let hitbox_id = hitbox.id;
        let painted_hovered = hitbox_id.is_hovered(window);
        let current_view = window.current_view();

        window.on_hover_input(move |window, cx| {
            let hovered = hitbox_id.is_hovered(window);
            let state_changed = hover_state.as_ref().is_some_and(|state| {
                let mut hover = state.get();
                let prev = mem::replace(&mut hover.element, hovered);
                state.set(hover);
                prev != hovered
            });
            // A drag hides hover styles, and its end redraws them all.
            if (state_changed || hovered != painted_hovered) && !cx.has_active_drag() {
                cx.notify(current_view);
            }
        });
    }

    /// `hitbox` is `None` for a hidden element, which can only be pressed through its group.
    fn paint_active_state_listeners(
        &self,
        hitbox: Option<&Hitbox>,
        element_state: &mut InteractiveElementState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // We unconditionally bind both the mouse up and mouse down active state handlers
        // Because we might not get a chance to render a frame before the mouse up event arrives.
        let active_press = element_state
            .active_press
            .get_or_insert_with(Default::default)
            .clone();

        {
            let active_press = active_press.clone();
            window.on_mouse_event(move |_: &MouseUpEvent, phase, window, _cx| {
                if phase == DispatchPhase::Capture && active_press.take().is_some() {
                    window.refresh();
                }
            });
        }

        {
            let active_group_hitbox = self
                .extra()
                .and_then(|extra| extra.group_active_style.as_ref())
                .and_then(|group_active| {
                    self.styling_group(&group_active.group, hitbox, window, cx)
                });
            let hitbox = hitbox.cloned();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _cx| {
                if phase == DispatchPhase::Bubble && !window.default_prevented() {
                    let group_hovered = active_group_hitbox
                        .as_ref()
                        .is_some_and(|group_hitbox_id| group_hitbox_id.is_hovered(window));
                    let element_hovered = hitbox
                        .as_ref()
                        .is_some_and(|hitbox| hitbox.is_hovered(window));
                    if group_hovered || element_hovered {
                        active_press.set(Some(ActivePress {
                            generation: window.mouse_press_generation,
                            button: event.button,
                            button_generation: window.button_press_generation(event.button),
                            clicked: ElementClickedState {
                                group: group_hovered,
                                element: element_hovered,
                            },
                        }));
                        window.refresh();
                    }
                }
            });
        }
    }

    /// Whether the element tracks focus or handles keys or actions. Known once its layout is
    /// requested, which creates the focus handles.
    pub(crate) fn needs_dispatch_node(&self) -> bool {
        self.interactive().is_some_and(|interactive| {
            interactive.keyboard.is_some()
                || interactive
                    .extra
                    .as_deref()
                    .is_some_and(|extra| extra.tracked_focus_handle.is_some())
        })
    }

    fn paint_keyboard_listeners(&mut self, window: &mut Window, _cx: &mut App) {
        let Some(keyboard) = self
            .interactive
            .as_deref_mut()
            .and_then(|interactive| interactive.keyboard.as_mut())
        else {
            return;
        };
        if let Some(context) = keyboard.key_context.clone() {
            window.set_key_context(context);
        }

        for listener in keyboard.key_down_listeners.drain(..) {
            window.on_key_event(move |event: &KeyDownEvent, phase, window, cx| {
                listener(event, phase, window, cx);
            })
        }

        for listener in keyboard.key_up_listeners.drain(..) {
            window.on_key_event(move |event: &KeyUpEvent, phase, window, cx| {
                listener(event, phase, window, cx);
            })
        }

        for listener in keyboard.modifiers_changed_listeners.drain(..) {
            window.on_modifiers_changed(move |event: &ModifiersChangedEvent, window, cx| {
                listener(event, window, cx);
            })
        }

        for (action_type, listener) in keyboard.action_listeners.drain(..) {
            window.on_action_inner(action_type, listener)
        }
    }

    /// The group whose state styles this element: the innermost one around it or, if there is
    /// none, the one it declares itself. Call this before the element's own group is pushed.
    fn styling_group(
        &self,
        name: &SharedString,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<GroupHitbox> {
        GroupHitboxes::get(name, window, cx).or_else(|| {
            let hitbox = hitbox
                .filter(|_| self.extra().and_then(|extra| extra.group.as_ref()) == Some(name))?;
            Some(GroupHitbox::Static(hitbox.id))
        })
    }

    fn paint_hover_group_handler(
        &self,
        hitbox: Option<&Hitbox>,
        element_state: Option<&InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(group_hover) = self
            .extra()
            .and_then(|extra| extra.group_hover_style.as_ref())
        else {
            return;
        };
        if let Some(group_hitbox) = self.styling_group(&group_hover.group, hitbox, window, cx) {
            let was_hovered = group_hitbox.is_hovered(window);
            window.record_hover_style(group_hitbox.clone());
            let current_view = window.current_view();
            window.on_hover_input(move |window, cx| {
                let hovered = group_hitbox.is_hovered(window);
                if hovered != was_hovered && !cx.has_active_drag() {
                    cx.notify(current_view);
                }
            });
        } else if let Some(hover) = element_state.and_then(|state| state.hover_state.as_ref()) {
            let mut state = hover.get();
            if state.group {
                state.group = false;
                hover.set(state);
                let current_view = window.current_view();
                window.defer(cx, move |_, cx| cx.notify(current_view));
            }
        }
    }

    /// Draws the view again for each move over a drag-over style, because the callback can read
    /// the pointer position, and for the move that leaves it.
    fn paint_drag_over_handler(&self, hitbox: Option<&Hitbox>, window: &mut Window, cx: &mut App) {
        let Some(((hitbox, drag), dragged)) = hitbox
            .zip(
                self.interactive()
                    .and_then(|interactive| interactive.drag_drop.as_ref()),
            )
            .zip(cx.active_drag_value())
        else {
            return;
        };
        let dragged_type = dragged.as_ref().type_id();
        let styles_element = drag
            .drag_over_styles
            .iter()
            .any(|(state_type, _)| *state_type == dragged_type);
        let group_hitboxes: SmallVec<[GroupHitbox; 1]> = drag
            .group_drag_over_styles
            .iter()
            .filter(|(state_type, _)| *state_type == dragged_type)
            .filter_map(|(_, style)| GroupHitboxes::get(&style.group, window, cx))
            .collect();
        if !styles_element && group_hitboxes.is_empty() {
            return;
        }

        let hitbox_id = hitbox.id;
        let is_dragged_over = move |window: &Window| {
            (styles_element && hitbox_id.is_hovered(window))
                || group_hitboxes.iter().any(|group| group.is_hovered(window))
        };
        let was_dragged_over = is_dragged_over(window);
        let current_view = window.current_view();
        window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture && (was_dragged_over || is_dragged_over(window)) {
                window.invalidator.invalidate_view_locally(current_view, cx);
            }
        });
    }

    fn paint_scroll_listener(
        &self,
        hitbox: &Hitbox,
        overflow: Point<Overflow>,
        allow_concurrent_scroll: bool,
        restrict_scroll_to_axis: bool,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let Some(extra) = self.extra() else {
            return;
        };
        if let Some(scroll_offset) = extra.scroll_offset.clone() {
            let ongoing_scroll = extra.ongoing_scroll.clone();
            let line_height = window.line_height();
            let viewport_size = hitbox.bounds.size;
            let hitbox = hitbox.clone();
            let current_view = window.current_view();
            let scroll_max = extra.scroll_max;
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    let mut scroll_offset = scroll_offset.borrow_mut();
                    let old_scroll_offset = *scroll_offset;
                    let mut delta = event.delta.pixel_delta(line_height, viewport_size);

                    if restrict_scroll_to_axis
                        && event.delta.precise()
                        && let Some(ongoing_scroll) = &ongoing_scroll
                    {
                        ongoing_scroll.borrow_mut().filter_at(
                            &mut delta,
                            event.touch_phase,
                            cx.background_executor().now(),
                        );
                    }

                    // A wheel may have only one axis, but a finger can move along either.
                    let scroll_from_other_axis =
                        !restrict_scroll_to_axis && event.source != ScrollSource::Touch;
                    // Input redirected to the other axis moves by that axis's page size,
                    // e.g. a vertical page over a horizontal strip.
                    let redirected_delta = match event.delta {
                        ScrollDelta::Pages(_) => event.delta.pixel_delta(
                            line_height,
                            size(viewport_size.height, viewport_size.width),
                        ),
                        ScrollDelta::Pixels(_) | ScrollDelta::Lines(_) => delta,
                    };

                    let mut delta_x = match overflow.x {
                        Overflow::Scroll if !delta.x.is_zero() => delta.x,
                        Overflow::Scroll
                            if scroll_from_other_axis && overflow.y != Overflow::Scroll =>
                        {
                            redirected_delta.y
                        }
                        Overflow::Visible
                        | Overflow::Clip
                        | Overflow::Hidden
                        | Overflow::Scroll => Pixels::ZERO,
                    };
                    let mut delta_y = match overflow.y {
                        Overflow::Scroll if !delta.y.is_zero() => delta.y,
                        Overflow::Scroll
                            if scroll_from_other_axis && overflow.x != Overflow::Scroll =>
                        {
                            redirected_delta.x
                        }
                        Overflow::Visible
                        | Overflow::Clip
                        | Overflow::Hidden
                        | Overflow::Scroll => Pixels::ZERO,
                    };
                    match window.locked_scroll_axis {
                        Some(crate::Axis::Horizontal) => delta_y = Pixels::ZERO,
                        Some(crate::Axis::Vertical) => delta_x = Pixels::ZERO,
                        None => {}
                    }
                    if !allow_concurrent_scroll && !delta_x.is_zero() && !delta_y.is_zero() {
                        if delta_x.abs() > delta_y.abs() {
                            delta_y = Pixels::ZERO;
                        } else {
                            delta_x = Pixels::ZERO;
                        }
                    }
                    // The containers around this element get the event next. Keep them on the axis
                    // that it scrolls along.
                    if restrict_scroll_to_axis {
                        let scrolls_x = !delta_x.is_zero() && scroll_max.x > PrecisePixels::ZERO;
                        let scrolls_y = !delta_y.is_zero() && scroll_max.y > PrecisePixels::ZERO;
                        if scrolls_x && delta.y.is_zero() {
                            window.locked_scroll_axis = Some(crate::Axis::Horizontal);
                        } else if scrolls_y && delta.x.is_zero() {
                            window.locked_scroll_axis = Some(crate::Axis::Vertical);
                        }
                    }
                    // A stationary axis may have a programmatic offset for the next layout.
                    if !delta_y.is_zero() {
                        scroll_offset.y = (scroll_offset.y + PrecisePixels::from(delta_y))
                            .clamp(-scroll_max.y, PrecisePixels::ZERO);
                    }
                    if !delta_x.is_zero() {
                        scroll_offset.x = (scroll_offset.x + PrecisePixels::from(delta_x))
                            .clamp(-scroll_max.x, PrecisePixels::ZERO);
                    }
                    if *scroll_offset != old_scroll_offset {
                        window.scrolled_bounds = Some(hitbox.bounds);
                        cx.notify(current_view);
                    }
                }
            });
        }
    }

    /// Compute the visual style for this element, based on the current bounds and the element's state.
    pub fn compute_style(
        &self,
        global_id: Option<&GlobalElementId>,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> Style {
        window.with_existing_state_mut(global_id, |element_state, window| {
            self.compute_style_internal(hitbox, element_state.as_deref(), window, cx)
        })
    }

    /// Resolve styling using the state already checked out by the drawing phase.
    fn compute_style_internal(
        &self,
        hitbox: Option<&Hitbox>,
        element_state: Option<&InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Style {
        let conditions = self.style_conditions(hitbox, element_state, window, cx);
        self.compute_style_for(conditions, hitbox, window, cx)
    }

    #[cold]
    fn compute_resolved_style(
        &self,
        conditions: StyleConditions,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> ElementBox<ResolvedStyle> {
        let mut resolved = ElementBox::new_with(|| ResolvedStyle {
            style: Style::default(),
            conditions,
            has_text_style: false,
        });
        resolved.has_text_style =
            self.refine_style(&mut resolved.style, conditions, hitbox, window, cx);
        resolved
    }

    fn compute_style_for(
        &self,
        conditions: StyleConditions,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> Style {
        let mut style = Style::default();
        self.refine_style(&mut style, conditions, hitbox, window, cx);
        style
    }

    /// Takes the style kept from an earlier phase if it is what `conditions` resolve to.
    /// Drag-over styles are built by callbacks, so nothing is reused during a drag.
    fn take_resolved_style(
        &mut self,
        conditions: StyleConditions,
        cx: &App,
    ) -> Option<ElementBox<ResolvedStyle>> {
        self.interactive
            .as_deref_mut()?
            .resolved_style
            .take()
            .filter(|resolved| resolved.conditions == conditions && !cx.has_active_drag())
    }

    /// Decides which conditional styles apply.
    fn style_conditions(
        &self,
        hitbox: Option<&Hitbox>,
        element_state: Option<&InteractiveElementState>,
        window: &mut Window,
        cx: &mut App,
    ) -> StyleConditions {
        let mut conditions = StyleConditions::default();
        let extra = self.extra();

        if let Some(extra) = extra
            && let Some(focus_handle) = extra.tracked_focus_handle.as_ref()
        {
            conditions.in_focus =
                extra.in_focus_style.is_some() && window.draws_within_focused(focus_handle, cx);
            conditions.focus = extra.focus_style.is_some() && focus_handle.is_focused(window);
            conditions.focus_visible = extra.focus_visible_style.is_some()
                && focus_handle.is_focused(window)
                && window.last_input_was_keyboard();
        }

        if !cx.has_active_drag() {
            // The style of an element that wasn't hovered doesn't depend on the last input.
            let element_state = element_state.filter(|state| {
                let hover_state = state.hover_state.as_ref();
                hover_state.is_some_and(|hover_state| **hover_state != Default::default())
            });
            if let Some(group_hover) = extra.and_then(|extra| extra.group_hover_style.as_ref()) {
                conditions.group_hover = if let Some(group_hitbox_id) =
                    self.styling_group(&group_hover.group, hitbox, window, cx)
                {
                    !window.last_input_was_touch() && group_hitbox_id.is_hovered(window)
                } else if !window.invalidator.is_paint()
                    && let Some(element_state) = element_state
                {
                    !window.last_input_was_touch()
                        && !window.last_input_was_keyboard()
                        && !window.pointer_outside()
                        && element_state
                            .hover_state
                            .as_ref()
                            .map(|state| state.get().group)
                            .unwrap_or(false)
                } else {
                    false
                };
            }

            if self.has_hover_style() {
                conditions.hover = if let Some(hitbox) = hitbox {
                    !window.last_input_was_touch() && hitbox.is_hovered(window)
                } else if let Some(element_state) = element_state {
                    !window.last_input_was_touch()
                        && !window.last_input_was_keyboard()
                        && !window.pointer_outside()
                        && element_state
                            .hover_state
                            .as_ref()
                            .map(|state| state.get().element)
                            .unwrap_or(false)
                } else {
                    false
                };
            }
        }

        if let Some(extra) = extra
            && let Some(press) = element_state.and_then(|state| state.active_press.as_ref()?.get())
        {
            conditions.group_active = extra.group_active_style.is_some() && press.clicked.group;
            conditions.active = extra.active_style.is_some() && press.clicked.element;
        }

        conditions
    }

    fn refine_style(
        &self,
        style: &mut Style,
        conditions: StyleConditions,
        hitbox: Option<&Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let StyleConditions {
            in_focus,
            focus,
            focus_visible,
            group_hover,
            hover,
            group_active,
            active,
        } = conditions;
        style.refine(&self.base_style);

        let interactive = self.interactive();
        let extra = interactive.and_then(|interactive| interactive.extra.as_deref());
        if let Some(extra) = extra {
            if in_focus && let Some(in_focus_style) = extra.in_focus_style.as_ref() {
                style.refine(in_focus_style);
            }
            if focus && let Some(focus_style) = extra.focus_style.as_ref() {
                style.refine(focus_style);
            }
            if focus_visible && let Some(focus_visible_style) = extra.focus_visible_style.as_ref() {
                style.refine(focus_visible_style);
            }
            if group_hover && let Some(group_hover) = extra.group_hover_style.as_ref() {
                style.refine(&group_hover.style);
            }
        }
        if hover && let Some(hover_style) = interactive.and_then(|i| i.hover_style.as_ref()) {
            style.refine(hover_style);
        }

        if let Some(hitbox) = hitbox
            && let Some(drag) = interactive.and_then(|i| i.drag_drop.as_ref())
            && let Some(cursor_style) = cx.style_drag_over(|value, cx| {
                let dragged_type = value.type_id();
                if !(drag
                    .drag_over_styles
                    .iter()
                    .any(|(state_type, _)| *state_type == dragged_type)
                    || drag
                        .group_drag_over_styles
                        .iter()
                        .any(|(state_type, _)| *state_type == dragged_type)
                    || drag
                        .drop_listeners
                        .iter()
                        .any(|(state_type, _)| *state_type == dragged_type))
                {
                    return;
                }
                if drag
                    .drag_over_styles
                    .iter()
                    .any(|(state_type, _)| *state_type == dragged_type)
                {
                    window.record_drag_over_hover(hitbox.id, dragged_type);
                }
                if let Some(predicate) = &drag.can_drop_predicate
                    && !predicate(value, window, cx)
                {
                    return;
                }
                for (state_type, group_drag_style) in &drag.group_drag_over_styles {
                    if let Some(group_hitbox) =
                        GroupHitboxes::get(&group_drag_style.group, window, cx)
                        && *state_type == dragged_type
                    {
                        // A group outside the cached view is checked before the view is reused.
                        if let GroupHitbox::Static(group_hitbox_id) = group_hitbox {
                            window.record_drag_over_hover(group_hitbox_id, dragged_type);
                        }
                        if group_hitbox.is_hovered(window) {
                            style.refine(&group_drag_style.style);
                        }
                    }
                }
                for (state_type, build_drag_over_style) in &drag.drag_over_styles {
                    if *state_type == dragged_type && hitbox.is_hovered(window) {
                        style.refine(&build_drag_over_style(value, window, cx));
                    }
                }
            })
        {
            style.mouse_cursor = cursor_style;
        }

        if let Some(extra) = extra {
            if group_active && let Some(group) = extra.group_active_style.as_ref() {
                style.refine(&group.style)
            }
            if active && let Some(active_style) = extra.active_style.as_ref() {
                style.refine(active_style)
            }
        }
        style.text.is_some()
    }

    pub(crate) fn a11y_role(&self) -> Option<accesskit::Role> {
        // Nodes with `GenericContainer` should never be reported to accesskit.
        // Equivalent to an HTML div with no role.
        self.interactive()?
            .aria
            .as_deref()
            .and_then(|aria| aria.override_role)
            .filter(|role| *role != accesskit::Role::GenericContainer)
    }

    pub(crate) fn write_a11y_info(&self, node: &mut accesskit::Node) {
        // AccessKit leaves the implicit `aria-live` of these roles to its provider.
        match node.role() {
            accesskit::Role::Alert => node.set_live(accesskit::Live::Assertive),
            accesskit::Role::Status | accesskit::Role::Log => {
                node.set_live(accesskit::Live::Polite)
            }
            _ => {}
        }
        let Some(interactive) = self.interactive() else {
            return;
        };
        if let Some(aria) = &interactive.aria {
            aria.write_to(node);
        }
        if !interactive.click_listeners.is_empty() {
            node.add_action(accesskit::Action::Click);
        }
        if interactive.focusable
            || interactive
                .extra
                .as_deref()
                .is_some_and(|extra| extra.tracked_focus_handle.is_some())
        {
            node.add_action(accesskit::Action::Focus);
        }
        if let Some(aria) = &interactive.aria {
            for (action, _) in &aria.action_listeners {
                node.add_action(*action);
            }
        }
    }
}

impl AriaProperties {
    fn write_to(&self, node: &mut accesskit::Node) {
        if let Some(id) = &self.author_id {
            node.set_author_id(id.to_string());
        }
        if let Some(label) = &self.label {
            node.set_label(label.to_string());
        }
        if let Some(description) = &self.description {
            node.set_description(description.to_string());
        }
        if let Some(keyshortcuts) = &self.keyshortcuts {
            node.set_keyboard_shortcut(keyshortcuts.to_string());
        }
        if let Some(selected) = self.selected {
            node.set_selected(selected);
        }
        if self.disabled {
            node.set_disabled();
        }
        if let Some(expanded) = self.expanded {
            node.set_expanded(expanded);
        }
        if let Some(toggled) = self.toggled {
            node.set_toggled(toggled);
        }
        if let Some(value) = self.numeric_value {
            node.set_numeric_value(value);
        }
        if let Some(value) = self.min_numeric_value {
            node.set_min_numeric_value(value);
        }
        if let Some(value) = self.max_numeric_value {
            node.set_max_numeric_value(value);
        }
        if let Some(step) = self.numeric_value_step {
            node.set_numeric_value_step(step);
        }
        if let Some(value) = &self.value {
            node.set_value(value.to_string());
        }
        if let Some(placeholder) = &self.placeholder {
            node.set_placeholder(placeholder.to_string());
        }
        if let Some(orientation) = self.orientation {
            node.set_orientation(orientation);
        }
        if let Some(level) = self.level.and_then(|level| level.checked_sub(1)) {
            node.set_level(level);
        }
        if let Some(position) = self.position_in_set.and_then(|p| p.checked_sub(1)) {
            node.set_position_in_set(position);
        }
        if let Some(size) = self.size_of_set {
            node.set_size_of_set(size);
        }
        if let Some(index) = self.row_index {
            node.set_row_index(index);
        }
        if let Some(index) = self.column_index {
            node.set_column_index(index);
        }
        if let Some(count) = self.row_count {
            node.set_row_count(count);
        }
        if let Some(count) = self.column_count {
            node.set_column_count(count);
        }
    }
}

/// The per-frame state of an interactive element. Used for tracking stateful interactions like clicks
/// and scroll offsets.
#[derive(Default)]
pub struct InteractiveElementState {
    pub(crate) focus_handle: Option<FocusHandle>,
    active_press: Option<Rc<Cell<Option<ActivePress>>>>,
    pub(crate) hover_state: Option<Rc<Cell<ElementHoverState>>>,
    /// How many frames in a row painted a different hover than they laid out.
    hover_corrections: u8,
    last_hover_mismatch: u32,
    pub(crate) hover_listener_state: Option<Rc<Cell<bool>>>,
    pending_mouse_down: Option<Rc<RefCell<Option<PendingMouseDown>>>>,
    /// Set to the window's [`focus_generation`](crate::Window::focus_generation)
    /// when an Enter/Space keydown is received while this element is focused,
    /// recording that we are waiting for the matching keyup to fire a keyboard
    /// click. On keyup the click only fires if the stored generation still
    /// matches the window's current one, i.e. focus never moved during the
    /// press (mirroring the browser clearing a control's pressed state on
    /// blur). `None` means no activation key is pending.
    pub(crate) pending_keyboard_down: Option<Rc<Cell<Option<crate::window::FocusGeneration>>>>,
    pub(crate) scroll_offset: Option<Rc<RefCell<Point<PrecisePixels>>>>,
    ongoing_scroll: Option<Rc<RefCell<OngoingScroll>>>,
    active_tooltip: Option<Rc<RefCell<Option<ActiveTooltip>>>>,
    /// The element's hitbox in the latest prepaint, used to check whether a pending or visible
    /// tooltip is still hovered after the element has moved or was covered.
    tooltip_source_hitbox: Option<Rc<Cell<Option<HitboxId>>>>,
    long_press_tooltip_active: Option<Rc<Cell<bool>>>,
}

/// Whether or not the element or a group that contains it is clicked by the mouse.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
pub struct ElementClickedState {
    /// True if this element's group has been clicked, false otherwise
    pub group: bool,

    /// True if this element has been clicked, false otherwise
    pub element: bool,
}

#[derive(Clone, Copy)]
struct ActivePress {
    generation: u64,
    button: MouseButton,
    button_generation: Option<u64>,
    clicked: ElementClickedState,
}

struct PendingMouseDown {
    event: MouseDownEvent,
    /// У синтетического тапа нет поколения физической кнопки.
    generation: Option<u64>,
}

impl PendingMouseDown {
    fn is_current(&self, window: &Window) -> bool {
        self.generation == window.button_press_generation(self.event.button)
    }
}

/// Whether or not the element or a group that contains it is hovered.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
pub struct ElementHoverState {
    /// True if this element's group is hovered, false otherwise
    pub group: bool,

    /// True if this element is hovered, false otherwise
    pub element: bool,
}

#[derive(Clone)]
pub(crate) enum GroupHitbox {
    Static(HitboxId),
    Dynamic(Rc<Cell<HitboxId>>),
}

impl GroupHitbox {
    pub(crate) fn is_hovered(&self, window: &Window) -> bool {
        match self {
            Self::Static(id) => id.is_hovered(window),
            Self::Dynamic(cell) => cell.get().is_hovered(window),
        }
    }
}

/// A `.group()` hitbox around the element being prepainted, kept for draws deferred from it.
#[derive(Clone)]
pub(crate) struct EnclosingGroup {
    pub(crate) name: SharedString,
    pub(crate) hitbox_id: HitboxId,
    /// The frame record depth at which the group was declared.
    pub(crate) depth: u32,
    pub(crate) contains_mouse: bool,
}

impl EnclosingGroup {
    /// The group as seen by a deferred draw, whose frame record is not inside the group's.
    pub(crate) fn outside_records(&self) -> Self {
        Self {
            depth: 0,
            ..self.clone()
        }
    }
}

#[derive(Default)]
pub(crate) struct GroupHitboxes(FxHashMap<SharedString, SmallVec<[(HitboxId, usize, bool); 1]>>);

impl Global for GroupHitboxes {}

impl GroupHitboxes {
    /// Makes an element's own group available to the styles of the element itself.
    fn push_own(name: &SharedString, hitbox: &Hitbox, window: &Window, cx: &mut App) {
        let depth = window.rendered_frame.records.depth();
        let contains_mouse = hitbox.is_hovered(window);
        cx.default_global::<Self>()
            .0
            .entry(name.clone())
            .or_default()
            .push((hitbox.id, depth, contains_mouse));
    }

    fn get(name: &SharedString, window: &mut Window, cx: &mut App) -> Option<GroupHitbox> {
        let Some((hitbox_id, push_depth, contains_mouse)) = cx
            .default_global::<Self>()
            .0
            .get(name)
            .and_then(|bounds_stack| bounds_stack.last())
            .copied()
        else {
            if window.invalidator.is_paint() {
                window
                    .rendered_frame
                    .records
                    .record_missing_outer_group(name);
            }
            return None;
        };
        if window.rendered_frame.records.depth() > push_depth {
            let was_hovered = hitbox_id.is_hovered(window);
            let cell = window.rendered_frame.records.bind_outer_group(
                name,
                hitbox_id,
                push_depth,
                contains_mouse,
                was_hovered,
            );
            Some(GroupHitbox::Dynamic(cell))
        } else {
            Some(GroupHitbox::Static(hitbox_id))
        }
    }

    pub(crate) fn current_hitbox(name: &SharedString, cx: &App) -> Option<HitboxId> {
        cx.try_global::<Self>()?
            .0
            .get(name)?
            .last()
            .map(|(id, _, _)| *id)
    }

    fn push(
        name: SharedString,
        hitbox: HitboxId,
        contains_mouse: bool,
        window: &Window,
        cx: &mut App,
    ) {
        let depth = window.rendered_frame.records.depth();
        cx.default_global::<Self>()
            .0
            .entry(name)
            .or_default()
            .push((hitbox, depth, contains_mouse));
    }

    pub(crate) fn push_enclosing(group: &EnclosingGroup, cx: &mut App) {
        cx.default_global::<Self>()
            .0
            .entry(group.name.clone())
            .or_default()
            .push((group.hitbox_id, 0, group.contains_mouse));
    }

    pub(crate) fn pop(name: &SharedString, cx: &mut App) {
        cx.default_global::<Self>().0.get_mut(name).unwrap().pop();
    }
}

/// A wrapper around an element that can store state, produced after assigning an ElementId.
pub struct Stateful<E> {
    pub(crate) element: E,
}

impl<E> Styled for Stateful<E>
where
    E: Styled,
{
    fn style(&mut self) -> &mut StyleRefinement {
        self.element.style()
    }
}

impl<E> StatefulInteractiveElement for Stateful<E>
where
    E: Element,
    Self: InteractiveElement,
{
}

impl<E> InteractiveElement for Stateful<E>
where
    E: InteractiveElement,
{
    fn interactivity(&mut self) -> &mut Interactivity {
        self.element.interactivity()
    }
}

impl<E> Element for Stateful<E>
where
    E: Element,
{
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.element.id()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        self.element.source_location()
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        self.element.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        self.element.write_a11y_info(node);
    }

    fn a11y_synthetic_children(
        &mut self,
        prepaint: &mut Self::PrepaintState,
        builder: &mut crate::A11ySubtreeBuilder,
    ) {
        self.element.a11y_synthetic_children(prepaint, builder);
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.element.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> E::PrepaintState {
        self.element
            .prepaint(id, inspector_id, bounds, state, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.element.paint(
            id,
            inspector_id,
            bounds,
            request_layout,
            prepaint,
            window,
            cx,
        );
    }
}

impl<E> ParentElement for Stateful<E>
where
    E: ParentElement,
{
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.element.extend(elements)
    }
}

/// Represents an element that can be scrolled *to* in its parent element.
/// Contrary to [ScrollHandle::scroll_to_active_item], an anchored element does not have to be an immediate child of the parent.
#[derive(Clone)]
pub struct ScrollAnchor {
    handle: ScrollHandle,
    last_origin: Rc<RefCell<Point<Pixels>>>,
}

impl ScrollAnchor {
    /// Creates a [ScrollAnchor] associated with a given [ScrollHandle].
    pub fn for_handle(handle: ScrollHandle) -> Self {
        Self {
            handle,
            last_origin: Default::default(),
        }
    }
    /// Request scroll to this item on the next frame.
    pub fn scroll_to(&self, window: &mut Window, _cx: &mut App) {
        {
            let mut state = self.handle.0.borrow_mut();
            state.scroll_to_bottom = false;
            state.active_item = None;
        }
        let this = self.clone();

        window.on_next_frame(move |window, _| {
            let state = this.handle.0.borrow();
            let target =
                (state.inner_bounds().origin - *this.last_origin.borrow()).map(PrecisePixels::from);
            let mut offset = state.offset.borrow_mut();
            let previous = *offset;
            // The user has no way to scroll an axis with visible or clipped overflow back.
            if allows_programmatic_scroll(state.overflow.x) {
                offset.x = target.x;
            }
            if allows_programmatic_scroll(state.overflow.y) {
                offset.y = target.y;
            }
            // Drawing clamps the offset. A target past the end must not redraw
            // on every request once the end is reached.
            let max = state.max_offset;
            if offset.x.clamp(-max.x, PrecisePixels::ZERO) != previous.x
                || offset.y.clamp(-max.y, PrecisePixels::ZERO) != previous.y
            {
                window.refresh();
            }
        });
    }
}

#[derive(Default, Debug)]
struct ScrollHandleState {
    offset: Rc<RefCell<Point<PrecisePixels>>>,
    /// The rows of the uniform list that was last drawn at `offset`, unless the app has set it.
    offset_rows: Option<UniformChildBounds>,
    ongoing_scroll: Rc<RefCell<OngoingScroll>>,
    bounds: Bounds<Pixels>,
    border: Edges<Pixels>,
    max_offset: Point<PrecisePixels>,
    /// How much space the scrollbars take from the children on each axis.
    scrollbar_gutter: Size<Pixels>,
    child_bounds: ChildBounds,
    scroll_to_bottom: bool,
    active_item_hidden: bool,
    overflow: Point<Overflow>,
    active_item: Option<ScrollActiveItem>,
}

/// How far an item has to reach into a scroll container to be in view. The bounds of the items and
/// the maximum offset are rounded, so one that ends at the edge can seem to reach past it.
const MIN_IN_VIEW: Pixels = crate::px(0.05);

#[derive(Debug)]
enum ChildBounds {
    Explicit(Vec<Bounds<Pixels>>),
    Uniform(UniformChildBounds),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct UniformChildBounds {
    first: Bounds<Pixels>,
    count: usize,
    padding_top: Pixels,
    viewport_height: Pixels,
    pub(super) flipped: bool,
    pub(super) max_scroll_offset: PrecisePixels,
}

impl UniformChildBounds {
    pub(super) fn new(
        first: Bounds<Pixels>,
        count: usize,
        padding_top: Pixels,
        viewport_height: Pixels,
        flipped: bool,
        max_scroll_offset: PrecisePixels,
    ) -> Self {
        Self {
            first,
            count,
            padding_top,
            viewport_height,
            flipped,
            max_scroll_offset,
        }
    }

    /// Returns the scroll offset that shows the same rows as `offset` did in `previous`. The height
    /// of the rows changes with the text size or the scale factor, for example. The row at the top
    /// edge stays there, and in a flipped list the one at the bottom edge.
    pub(super) fn keep_in_view(self, previous: Self, offset: PrecisePixels) -> PrecisePixels {
        let height = PrecisePixels::from(self.first.size.height);
        let previous_height = PrecisePixels::from(previous.first.size.height);
        // Rows that had no height yet have no place to keep.
        if height == previous_height || previous_height <= PrecisePixels::ZERO {
            return offset;
        }
        // Divide first, so that an offset at the edge of a row stays exactly there.
        let scale = |distance: PrecisePixels| height.map(|y| distance / previous_height * y);
        if self.flipped {
            scale(previous.max_scroll_offset + offset) - self.max_scroll_offset
        } else {
            scale(offset)
        }
    }

    pub(super) fn visible_rows(self, offset: PrecisePixels) -> Range<usize> {
        let height = PrecisePixels::from(self.first.size.height);
        if height <= PrecisePixels::ZERO {
            return 0..0;
        }
        let top = PrecisePixels::from(MIN_IN_VIEW - self.padding_top) - offset;
        let bottom = PrecisePixels::from(self.viewport_height - MIN_IN_VIEW) - offset;
        let start = (top / height).floor() as usize;
        let end = (bottom / height).ceil() as usize;
        let end = end.min(self.count);
        start.min(end)..end
    }

    fn flip_index(self, index: usize) -> usize {
        if self.flipped {
            self.count - 1 - index
        } else {
            index
        }
    }
}

impl Default for ChildBounds {
    fn default() -> Self {
        Self::Explicit(Vec::new())
    }
}

#[derive(Clone, Copy)]
enum ViewportEdge {
    Top,
    Bottom,
}

impl ViewportEdge {
    fn position(self, bounds: &Bounds<Pixels>) -> PrecisePixels {
        let bounds = bounds.map(PrecisePixels::from);
        match self {
            Self::Top => bounds.top(),
            Self::Bottom => bounds.bottom(),
        }
    }
}

impl ChildBounds {
    fn len(&self) -> usize {
        match self {
            Self::Explicit(children) => children.len(),
            Self::Uniform(children) => children.count,
        }
    }

    fn get(&self, index: usize) -> Option<Bounds<PrecisePixels>> {
        match self {
            Self::Explicit(children) => children
                .get(index)
                .map(|bounds| bounds.map(PrecisePixels::from)),
            Self::Uniform(children) => {
                if index >= children.count {
                    return None;
                }
                let mut bounds = children.first.map(PrecisePixels::from);
                bounds.origin.y += bounds.size.height * children.flip_index(index);
                Some(bounds)
            }
        }
    }
}

fn allows_programmatic_scroll(overflow: Overflow) -> bool {
    match overflow {
        Overflow::Scroll | Overflow::Hidden => true,
        Overflow::Visible | Overflow::Clip => false,
    }
}

impl ScrollHandleState {
    /// The bounds without the border, which covers the children under it.
    fn inner_bounds(&self) -> Bounds<Pixels> {
        Bounds::from_corners(
            self.bounds.origin + point(self.border.left, self.border.top),
            self.bounds.bottom_right() - point(self.border.right, self.border.bottom),
        )
    }

    fn logical_position(&self, edge: ViewportEdge) -> (usize, Pixels) {
        let viewport = edge.position(&self.bounds);
        let offset = *self.offset.borrow();
        match &self.child_bounds {
            ChildBounds::Explicit(children) => {
                let inner = self.inner_bounds().map(PrecisePixels::from) - offset;
                let inner = inner.dilate((-MIN_IN_VIEW).into());
                // Hidden and absolutely positioned children can be out of order.
                let is_visible = |child: &Bounds<Pixels>| {
                    let child = child.map(PrecisePixels::from);
                    if allows_programmatic_scroll(self.overflow.x) {
                        inner.intersects(&child)
                    } else {
                        child.size.height > PrecisePixels::ZERO
                            && child.bottom() > inner.top()
                            && child.top() < inner.bottom()
                    }
                };
                let index = match edge {
                    ViewportEdge::Top => children.iter().position(is_visible),
                    ViewportEdge::Bottom => children.iter().rposition(is_visible),
                };
                let Some(index) = index else {
                    return (0, Pixels::ZERO);
                };
                let distance = Pixels::from(edge.position(&children[index]) + offset.y - viewport);
                (index, distance)
            }
            ChildBounds::Uniform(children) => {
                let rows = children.visible_rows(offset.y);
                if rows.is_empty() {
                    return (0, Pixels::ZERO);
                }
                let (row, boundary) = match edge {
                    ViewportEdge::Top => (rows.start, rows.start),
                    ViewportEdge::Bottom => (rows.end - 1, rows.end),
                };
                let y = PrecisePixels::from(children.first.size.height) * boundary + offset.y;
                let distance =
                    Pixels::from(PrecisePixels::from(children.first.top()) - viewport + y);
                (children.flip_index(row), distance)
            }
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
struct ScrollActiveItem {
    /// The scroll offset after the last frame that could not scroll to the item yet.
    waiting_at: Option<Point<PrecisePixels>>,
    index: usize,
    strategy: ScrollStrategy,
    hidden_at: Option<Point<PrecisePixels>>,
}

#[derive(Default, Debug, Clone, Copy)]
enum ScrollStrategy {
    #[default]
    FirstVisible,
    Top,
}

/// A handle to the scrollable aspects of an element.
/// Used for accessing scroll state, like the current scroll offset,
/// and for mutating the scroll state, like scrolling to a specific child.
#[derive(Clone, Debug)]
pub struct ScrollHandle(Rc<RefCell<ScrollHandleState>>);

#[cfg(test)]
mod clipped_scroll_tests;

impl Default for ScrollHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollHandle {
    pub(super) fn set_children(
        &self,
        children: Vec<Bounds<Pixels>>,
        layouts: &[LayoutId],
        window: &Window,
    ) {
        let mut state = self.0.borrow_mut();
        // Скрытый элемент и видимый якорь 0×0 могут иметь одинаковые границы.
        state.active_item_hidden = state
            .active_item
            .and_then(|item| layouts.get(item.index))
            .is_some_and(|id| window.layout_is_hidden(*id));
        state.offset_rows = None;
        state.child_bounds = ChildBounds::Explicit(children);
    }

    pub(super) fn set_uniform_children(&self, children: UniformChildBounds, hidden: bool) {
        let state = &mut *self.0.borrow_mut();
        state.active_item_hidden = false;
        state.child_bounds = ChildBounds::Uniform(children);
        if hidden {
            return;
        }
        if let Some(previous) = state.offset_rows.replace(children) {
            let keep_in_view = |offset: &mut Point<PrecisePixels>| {
                offset.y = children.keep_in_view(previous, offset.y);
            };
            keep_in_view(&mut state.offset.borrow_mut());
            // This isn't scrolling, which would drop a request that waits for its item.
            let request = state.active_item.as_mut();
            if let Some(waiting_at) = request.and_then(|item| item.waiting_at.as_mut()) {
                keep_in_view(waiting_at);
            }
        }
    }

    /// Construct a new scroll handle.
    pub fn new() -> Self {
        Self(Rc::default())
    }

    /// Get the current scroll offset, rounded to the precision of `Pixels`.
    pub fn offset(&self) -> Point<Pixels> {
        self.0.borrow().offset.borrow().map(Pixels::from)
    }

    /// Get the maximum scroll offset.
    pub fn max_offset(&self) -> Point<Pixels> {
        self.0.borrow().max_offset.map(Pixels::from)
    }

    pub(super) fn is_scrolled_to_end(&self) -> Option<bool> {
        let state = self.0.borrow();
        let max = state.max_offset.y;
        // A change of the row height and back can move the offset by a tiny fraction of a pixel.
        (max > PrecisePixels::ZERO)
            .then(|| (max + state.offset.borrow().y).round_to_hundredth() <= PrecisePixels::ZERO)
    }

    pub(super) fn set_initial_vertical_flip(&self, flipped: bool) {
        let state = self.0.borrow();
        let mut offset = state.offset.borrow_mut();
        // Undo only the initial bottom offset. A pending scroll request still takes priority.
        if flipped {
            offset.y = PrecisePixels::from(Pixels::MIN);
        } else if offset.y == PrecisePixels::from(Pixels::MIN) {
            offset.y = PrecisePixels::ZERO;
        }
    }

    pub(super) fn flip_vertical_offset(&self) {
        let state = self.0.borrow();
        let mut offset = state.offset.borrow_mut();
        offset.y = -state.max_offset.y - offset.y;
    }

    /// Get the top child that's scrolled into view.
    pub fn top_item(&self) -> usize {
        self.logical_scroll_top().0
    }

    /// Get the bottom child that's scrolled into view.
    pub fn bottom_item(&self) -> usize {
        self.logical_scroll_bottom().0
    }

    /// Return the bounds into which this child is painted
    pub fn bounds(&self) -> Bounds<Pixels> {
        self.0.borrow().bounds
    }

    /// Get the bounds for a specific child.
    pub fn bounds_for_item(&self, ix: usize) -> Option<Bounds<Pixels>> {
        self.0
            .borrow()
            .child_bounds
            .get(ix)
            .map(|bounds| bounds.map(Pixels::from))
    }

    /// Update [ScrollHandleState]'s active item for scrolling to in prepaint
    pub fn scroll_to_item(&self, ix: usize) {
        let mut state = self.0.borrow_mut();
        state.scroll_to_bottom = false;
        state.active_item = Some(ScrollActiveItem {
            waiting_at: None,
            index: ix,
            strategy: ScrollStrategy::default(),
            hidden_at: None,
        });
    }

    /// Update [ScrollHandleState]'s active item for scrolling to in prepaint
    /// This scrolls the minimal amount to ensure that the child is the first visible element
    pub fn scroll_to_top_of_item(&self, ix: usize) {
        let mut state = self.0.borrow_mut();
        state.scroll_to_bottom = false;
        state.active_item = Some(ScrollActiveItem {
            waiting_at: None,
            index: ix,
            strategy: ScrollStrategy::Top,
            hidden_at: None,
        });
    }

    /// Scrolls the minimal amount to either ensure that the child is
    /// fully visible or the top element of the view depends on the
    /// scroll strategy
    fn scroll_to_active_item(&self) {
        use crate::{Along as _, Axis};

        fn reveal_oversized(
            axis: Axis,
            viewport: Bounds<PrecisePixels>,
            bounds: Bounds<PrecisePixels>,
            offset: PrecisePixels,
            scroll_max: PrecisePixels,
        ) -> Option<PrecisePixels> {
            if viewport.size.along(axis) <= PrecisePixels::ZERO {
                return None;
            }

            let leading = viewport.origin.along(axis) - bounds.origin.along(axis);
            let child_end = bounds.bottom_right().along(axis);
            let trailing = viewport.bottom_right().along(axis) - child_end;
            if trailing >= leading {
                return None;
            }

            let offset = offset.clamp(-scroll_max, PrecisePixels::ZERO);
            Some(if child_end + offset > viewport.origin.along(axis) {
                offset.clamp(trailing, leading)
            } else {
                leading
            })
        }

        let mut state = self.0.borrow_mut();
        let previous_offset = *state.offset.borrow();

        let Some(active_item) = state.active_item else {
            return;
        };
        // Пока цель была скрыта, пользователь или приложение могли прокрутить список.
        if active_item
            .hidden_at
            .is_some_and(|offset| offset != *state.offset.borrow())
        {
            state.active_item = None;
            return;
        }
        if state.active_item_hidden {
            return;
        }

        // The user or the app scrolled away while the item did not exist.
        let offset = *state.offset.borrow();
        if active_item.waiting_at.is_some_and(|at| at != offset) {
            state.active_item = None;
            return;
        }

        let active_item = match state.child_bounds.get(active_item.index) {
            Some(bounds) => {
                let mut scroll_offset = state.offset.borrow_mut();
                let viewport = state.inner_bounds().map(PrecisePixels::from);

                let gutter = state.scrollbar_gutter;
                let viewport = Bounds {
                    size: size(
                        viewport.size.width - PrecisePixels::from(gutter.width),
                        viewport.size.height - PrecisePixels::from(gutter.height),
                    ),
                    ..viewport
                };
                match active_item.strategy {
                    ScrollStrategy::FirstVisible => {
                        if allows_programmatic_scroll(state.overflow.y) {
                            let child_height = bounds.size.height;
                            // A child that already fills the viewport stays where it is.
                            if bounds.top() + scroll_offset.y <= viewport.top()
                                && bounds.bottom() + scroll_offset.y >= viewport.bottom()
                            {
                            } else if child_height > viewport.size.height
                                || bounds.top() + scroll_offset.y < viewport.top()
                            {
                                scroll_offset.y = viewport.top() - bounds.top();
                            } else if bounds.bottom() + scroll_offset.y > viewport.bottom() {
                                scroll_offset.y = viewport.bottom() - bounds.bottom();
                            };
                            if matches!(
                                (&state.child_bounds, active_item.strategy),
                                (ChildBounds::Explicit(_), ScrollStrategy::FirstVisible)
                            ) && let Some(offset) = reveal_oversized(
                                Axis::Vertical,
                                viewport,
                                bounds,
                                previous_offset.y,
                                state.max_offset.y,
                            ) {
                                scroll_offset.y = offset;
                            }
                        }
                    }
                    // As in CSS, an app can't scroll clipped content.
                    ScrollStrategy::Top => {
                        if allows_programmatic_scroll(state.overflow.y) {
                            scroll_offset.y = viewport.top() - bounds.top();
                        }
                    }
                }

                if allows_programmatic_scroll(state.overflow.x) {
                    let child_width = bounds.size.width;
                    if bounds.left() + scroll_offset.x <= viewport.left()
                        && bounds.right() + scroll_offset.x >= viewport.right()
                    {
                    } else if child_width > viewport.size.width
                        || bounds.left() + scroll_offset.x < viewport.left()
                    {
                        scroll_offset.x = viewport.left() - bounds.left();
                    } else if bounds.right() + scroll_offset.x > viewport.right() {
                        scroll_offset.x = viewport.right() - bounds.right();
                    }
                    if matches!(
                        (&state.child_bounds, active_item.strategy),
                        (ChildBounds::Explicit(_), ScrollStrategy::FirstVisible)
                    ) && let Some(offset) = reveal_oversized(
                        Axis::Horizontal,
                        viewport,
                        bounds,
                        previous_offset.x,
                        state.max_offset.x,
                    ) {
                        scroll_offset.x = offset;
                    }
                }
                None
            }
            None => Some(active_item),
        };
        state.active_item = active_item;
    }

    /// Scrolls to the bottom.
    pub fn scroll_to_bottom(&self) {
        let mut state = self.0.borrow_mut();
        state.active_item = None;
        state.scroll_to_bottom = true;
    }

    /// Set the offset explicitly. The offset is the distance from the top left of the
    /// parent container to the top left of the first child.
    /// As you scroll further down the offset becomes more negative.
    pub fn set_offset(&self, position: Point<Pixels>) {
        let mut state = self.0.borrow_mut();
        state.scroll_to_bottom = false;
        state.active_item = None;
        state.offset_rows = None;
        // `max_offset` rounds to the precision of `Pixels`. Setting the offset it returned
        // has to reach the exact end.
        let precise = |offset: Pixels, max: PrecisePixels| {
            if offset == -Pixels::from(max) {
                -max
            } else {
                offset.into()
            }
        };
        *state.offset.borrow_mut() = point(
            precise(position.x, state.max_offset.x),
            precise(position.y, state.max_offset.y),
        );
    }

    /// Get the logical scroll top, based on a child index and a pixel offset.
    pub fn logical_scroll_top(&self) -> (usize, Pixels) {
        self.0.borrow().logical_position(ViewportEdge::Top)
    }

    /// Get the logical scroll bottom, based on a child index and a pixel offset.
    pub fn logical_scroll_bottom(&self) -> (usize, Pixels) {
        self.0.borrow().logical_position(ViewportEdge::Bottom)
    }

    /// Get the count of children for scrollable item.
    pub fn children_count(&self) -> usize {
        self.0.borrow().child_bounds.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyWindowHandle, AppContext as _, Axis, Context, Div, ExternalPaths, GestureTuning,
        InputEvent, IntoElement, Keystroke, Modifiers, MouseMoveEvent, ScaledPixels, ScrollDelta,
        TestAppContext, TouchEvent, TouchId, TouchPhase, UniformListScrollHandle,
        VisualTestContext, canvas, div,
        elements::interactivity::tooltip::DEFAULT_TOOLTIP_SHOW_DELAY, px, uniform_list,
        util::FluentBuilder as _,
    };
    use std::{cell::Cell, rc::Weak};

    #[gpui::test]
    fn cold_fields_allocate_lazily_in_the_current_scope(cx: &mut App) {
        let mut outside = div().id("outside").aria_label("persistent");
        assert!(matches!(
            outside
                .interactivity()
                .interactive
                .as_ref()
                .and_then(|interactive| interactive.aria.as_ref()),
            Some(ElementBox::Heap(_))
        ));
        let mut row = div().id("row");
        let scope = crate::window::ElementArenaScope::enter(&cx.element_arena);
        let plain = row.interactivity();
        assert!(plain.interactive.is_none());

        let mut row = row
            .aria_label("row")
            .key_context("Row")
            .on_drop::<()>(|_, _, _| {});
        let configured = row.interactivity();
        assert!(matches!(configured.interactive, Some(ElementBox::Arena(_))));
        let interactive = configured.interactive.as_deref().unwrap();
        assert!(matches!(interactive.aria, Some(ElementBox::Arena(_))));
        assert!(matches!(interactive.keyboard, Some(ElementBox::Arena(_))));
        assert!(matches!(interactive.drag_drop, Some(ElementBox::Arena(_))));

        drop(scope);
        let mut node = accesskit::Node::new(accesskit::Role::Button);
        outside.write_a11y_info(&mut node);
        assert_eq!(node.label(), Some("persistent"));
    }

    #[test]
    fn hover_refines_an_existing_underline() {
        let hovered = |mut link: Stateful<Div>| {
            let interaction = link.interactivity();
            let mut style = Style::default();
            style.refine(&interaction.base_style);
            if let Some(group) = interaction
                .extra()
                .and_then(|extra| extra.group_hover_style.as_ref())
            {
                style.refine(&group.style);
            }
            style.refine(
                interaction
                    .interactive()
                    .unwrap()
                    .hover_style
                    .as_ref()
                    .unwrap(),
            );
            style.text.underline.unwrap()
        };
        let hidden = || {
            div()
                .id("link")
                .group("row")
                .underline()
                .group_hover("row", |s| s.text_decoration_0())
        };
        let color = hovered(hidden().hover(|s| s.text_decoration_color(crate::red())));
        let wave = hovered(hidden().hover(|s| s.text_decoration_wavy()));
        assert_eq!((color.thickness, wave.thickness), (px(0.), px(0.)));
        let unrelated = hovered(hidden().hover(|s| s.text_color(crate::red())));
        assert_eq!(unrelated.thickness, px(0.));
        let restored = hovered(hidden().hover(|s| s.underline()));
        assert_eq!(restored.thickness, px(1.));

        let link = || div().id("link").underline().text_decoration_2();
        let zero =
            hovered(link().hover(|s| s.text_decoration_color(crate::red()).text_decoration_0()));
        assert_eq!(zero.thickness, px(0.));
        let colored = hovered(
            link()
                .text_decoration_wavy()
                .hover(|s| s.text_decoration_color(crate::red())),
        );
        let wave = hovered(
            link()
                .text_decoration_color(crate::red())
                .hover(|s| s.text_decoration_wavy()),
        );
        let expected = crate::UnderlineStyle {
            thickness: px(2.),
            color: Some(crate::red()),
            wavy: true,
        };
        assert_eq!((colored, wave), (expected, expected));
    }

    #[gpui::test]
    fn conditional_styles_use_the_element_arena(cx: &mut App) {
        let mut outside = div().hover(|style| style);
        let scope = crate::window::ElementArenaScope::enter(&cx.element_arena);
        let mut row = div()
            .id("row")
            .hover(|style| {
                let _child = div();
                style
            })
            .focus(|style| style)
            .in_focus(|style| style)
            .focus_visible(|style| style)
            .active(|style| style)
            .group_hover("rows", |style| style)
            .group_active("rows", |style| style)
            .group_drag_over::<()>("rows", |style| style);
        let row = row.interactivity();
        let interactive = row.interactive().unwrap();
        let extra = row.extra().unwrap();
        for style in [
            interactive.hover_style.as_ref().unwrap(),
            extra.focus_style.as_ref().unwrap(),
            extra.in_focus_style.as_ref().unwrap(),
            extra.focus_visible_style.as_ref().unwrap(),
            extra.active_style.as_ref().unwrap(),
            &extra.group_hover_style.as_ref().unwrap().style,
            &extra.group_active_style.as_ref().unwrap().style,
            &interactive
                .drag_drop
                .as_ref()
                .unwrap()
                .group_drag_over_styles[0]
                .1
                .style,
        ] {
            assert!(matches!(style, ElementBox::Arena(_)));
        }
        drop(scope);
        assert!(matches!(
            outside
                .interactivity()
                .interactive()
                .and_then(|interactive| interactive.hover_style.as_ref()),
            Some(ElementBox::Heap(_))
        ));
    }

    #[gpui::test]
    fn each_phase_uses_the_current_style(cx: &mut TestAppContext) {
        type Change = fn(&mut Div, &FocusHandle, &mut Window, &mut App);

        /// Changes what the style of a `div` resolves to between its phases.
        struct Changing {
            div: Div,
            focus: FocusHandle,
            before_prepaint: Change,
            before_paint: Change,
        }

        impl Element for Changing {
            type RequestLayoutState = <Div as Element>::RequestLayoutState;
            type PrepaintState = <Div as Element>::PrepaintState;

            fn id(&self) -> Option<ElementId> {
                None
            }

            fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                window: &mut Window,
                cx: &mut App,
            ) -> (LayoutId, Self::RequestLayoutState) {
                self.div.request_layout(id, inspector_id, window, cx)
            }

            fn prepaint(
                &mut self,
                id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                bounds: Bounds<Pixels>,
                layout: &mut Self::RequestLayoutState,
                window: &mut Window,
                cx: &mut App,
            ) -> Self::PrepaintState {
                (self.before_prepaint)(&mut self.div, &self.focus, window, cx);
                self.div
                    .prepaint(id, inspector_id, bounds, layout, window, cx)
            }

            fn paint(
                &mut self,
                id: Option<&GlobalElementId>,
                inspector_id: Option<&InspectorElementId>,
                bounds: Bounds<Pixels>,
                layout: &mut Self::RequestLayoutState,
                hitbox: &mut Self::PrepaintState,
                window: &mut Window,
                cx: &mut App,
            ) {
                (self.before_paint)(&mut self.div, &self.focus, window, cx);
                self.div
                    .paint(id, inspector_id, bounds, layout, hitbox, window, cx)
            }
        }

        let keep: Change = |_, _, _, _| {};
        let restyle: Change = |div, _, _, _| {
            div.style().text.color = Some(crate::red());
        };
        let restyle_base: Change = |div, _, _, _| {
            div.interactivity().base_style.text.color = Some(crate::red());
        };
        let focus: Change = |_, handle, window, cx| window.focus(handle, cx);
        let (black, red, blue) = (crate::black(), crate::red(), crate::blue());

        let cx = &mut cx.add_empty_window();
        for (before_prepaint, before_paint, prepainted, painted) in [
            (keep, keep, black, black),
            (restyle, keep, red, red),
            (keep, restyle, black, red),
            (keep, restyle_base, black, red),
            (focus, keep, blue, blue),
            (keep, focus, black, blue),
            (restyle, focus, red, blue),
        ] {
            let colors = Rc::new(RefCell::new(Vec::new()));
            let element_colors = colors.clone();
            cx.update(|window, cx| window.blur(cx));
            cx.draw(Point::default(), size(px(50.), px(50.)), |_, cx| {
                let focus = cx.focus_handle();
                let prepaint_colors = element_colors.clone();
                Changing {
                    div: div()
                        .size_full()
                        .track_focus(&focus)
                        .focus(|style| style.text_color(crate::blue()))
                        .child(canvas(
                            move |_, window, _| {
                                prepaint_colors.borrow_mut().push(window.text_style().color)
                            },
                            move |_, _, window, _| {
                                element_colors.borrow_mut().push(window.text_style().color)
                            },
                        )),
                    focus,
                    before_prepaint,
                    before_paint,
                }
            });
            assert_eq!(*colors.borrow(), [prepainted, painted]);
        }
    }

    #[gpui::test]
    fn interaction_state_is_allocated_only_for_installed_handlers(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .child(div().id("label"))
                    .child(div().id("button").on_click(|_, _, _| {}))
                    .child(canvas(
                        |_, _, _| (),
                        |_, _, window, _| {
                            window.with_global_id("label".into(), |global_id, window| {
                                window.with_existing_state_mut::<InteractiveElementState, _>(
                                    Some(global_id),
                                    |state, _| assert!(state.is_none()),
                                );
                            });
                            window.with_global_id("button".into(), |global_id, window| {
                                window.with_existing_state_mut::<InteractiveElementState, _>(
                                    Some(global_id),
                                    |state, _| {
                                        let state = state.unwrap();
                                        assert!(state.active_press.is_some());
                                        assert!(state.pending_keyboard_down.is_none());
                                    },
                                );
                            });
                        },
                    ))
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        cx.update(|window, cx| window.draw(cx));
    }

    #[gpui::test]
    fn clickable_cursor_needs_no_mouse_move_listeners(cx: &mut TestAppContext) {
        struct Button(Rc<Cell<usize>>);

        impl Render for Button {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("button")
                    .size(px(50.))
                    .cursor_pointer()
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Button(clicks.clone()));
        let listeners = cx.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        let position = point(px(10.), px(10.));
        cx.simulate_mouse_move(position, None, Modifiers::default());
        assert_eq!(
            cx.update(|window, _| window.rendered_frame.cursor_style(window)),
            Some(crate::CursorStyle::PointingHand)
        );
        cx.simulate_click(position, Modifiers::default());
        assert_eq!(clicks.get(), 1);
        // Only down/up for click and active state, not hover or drag movement.
        assert!(listeners <= 4, "registered {listeners} listeners");
    }

    #[gpui::test]
    fn single_axis_overflow_clips_children_inside_the_borders(cx: &mut TestAppContext) {
        struct View {
            clipped: Axis,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                div()
                    .relative()
                    .size(px(100.))
                    .border(px(10.))
                    .border_color(crate::red())
                    .map(|this| match self.clipped {
                        Axis::Horizontal => this.overflow_x_hidden(),
                        Axis::Vertical => this.overflow_y_hidden(),
                    })
                    .child(
                        div()
                            .id("child")
                            .absolute()
                            .top(px(-50.))
                            .left(px(-50.))
                            .size(px(200.))
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
            }
        }

        for clipped in [Axis::Horizontal, Axis::Vertical] {
            let clicks = Rc::new(Cell::new(0));
            let (_, mut window) = cx.add_window_view(|_, _| View {
                clipped,
                clicks: clicks.clone(),
            });
            let window = &mut window;
            window.update(|window, cx| window.draw(cx));
            for (x, y) in [(50., 5.), (50., 95.), (5., 50.), (95., 50.)] {
                window.simulate_click(point(px(x), px(y)), Modifiers::default());
                assert_eq!(
                    clicks.get(),
                    0,
                    "{clipped:?} clips, click on border at {x},{y}"
                );
            }
            window.simulate_click(point(px(50.), px(50.)), Modifiers::default());
            assert_eq!(clicks.get(), 1);
        }
    }

    #[gpui::test]
    fn overflow_is_clipped_inside_borders_rounded_to_device_pixels(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        for (scale_factor, border, painted_border) in
            [(1.75, 1., 2.), (1.25, 3., 4.), (1.5, 1., 1.), (1., 0.4, 1.)]
        {
            cx.update(|window, _| window.set_scale_factor(scale_factor));
            cx.draw(Point::default(), size(px(200.), px(200.)), |_, _| {
                div()
                    .size(px(100.))
                    .border(px(border))
                    .border_color(crate::red())
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top(px(-10.))
                            .left(px(-10.))
                            .size(px(200.))
                            .bg(crate::blue()),
                    )
            });
            let child_mask = cx.update(|window, _| {
                let blue = crate::Background::from(crate::blue());
                let mut quads = window.rendered_frame.scene.quads.iter();
                let child = quads.find(|quad| quad.background == blue).unwrap();
                child.content_mask.bounds
            });
            let far = 100. * scale_factor - painted_border;
            assert_eq!(
                child_mask,
                Bounds::from_corners(
                    point(ScaledPixels(painted_border), ScaledPixels(painted_border)),
                    point(ScaledPixels(far), ScaledPixels(far)),
                ),
                "border of {border} at scale factor {scale_factor}"
            );
        }
    }

    #[gpui::test]
    fn borders_of_clipping_elements_receive_the_pointer(cx: &mut TestAppContext) {
        struct View {
            behind: Rc<Cell<usize>>,
            popover: Rc<Cell<usize>>,
            outside: Rc<Cell<usize>>,
            scroll: ScrollHandle,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [behind, popover, outside] =
                    [&self.behind, &self.popover, &self.outside].map(|clicks| {
                        let clicks = clicks.clone();
                        move || clicks.set(clicks.get() + 1)
                    });
                div()
                    .id("behind")
                    .size(px(100.))
                    .overflow_hidden()
                    .on_click(move |_, _, _| behind())
                    .child(
                        div()
                            .id("popover")
                            .absolute()
                            .top(px(20.))
                            .left(px(20.))
                            .size(px(100.))
                            .border(px(10.))
                            .border_color(crate::red())
                            .occlude()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .on_click(move |_, _, _| popover())
                            .on_mouse_down_out(move |_, _, _| outside())
                            .child(div().h(px(500.))),
                    )
            }
        }

        let view = View {
            behind: Rc::default(),
            popover: Rc::default(),
            outside: Rc::default(),
            scroll: ScrollHandle::new(),
        };
        let [behind, popover, outside] =
            [&view.behind, &view.popover, &view.outside].map(Rc::clone);
        let scroll = view.scroll.clone();
        let (_, mut window) = cx.add_window_view(|_, _| view);

        for (x, y, clicks, scrolled) in [
            (60., 60., (0, 1, 0), px(-30.)),
            (25., 60., (0, 1, 0), px(-30.)),
            (60., 25., (0, 1, 0), px(-30.)),
            (10., 60., (1, 0, 1), px(0.)),
            // The parent clips this border.
            (115., 60., (0, 0, 1), px(0.)),
        ] {
            scroll.set_offset(Point::default());
            window.simulate_click(point(px(x), px(y)), Modifiers::default());
            window.simulate_event(ScrollEvent {
                position: point(px(x), px(y)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-30.))),
                ..Default::default()
            });
            assert_eq!(
                (behind.take(), popover.take(), outside.take()),
                clicks,
                "click at {x},{y}"
            );
            assert_eq!(scroll.offset().y, scrolled, "scroll at {x},{y}");
        }
    }

    #[gpui::test]
    fn hover_style_that_shows_a_border_stays_on_the_border(cx: &mut TestAppContext) {
        struct Card;

        impl Render for Card {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("card")
                    .size(px(100.))
                    .border(px(10.))
                    .border_color(crate::transparent_black())
                    .overflow_hidden()
                    .hover(|style| style.border_color(crate::red()))
            }
        }

        let (_, mut window) = cx.add_window_view(|_, _| Card);
        for (x, hovered) in [
            (50., true),
            (8., true),
            (7., true),
            (6., true),
            (101., false),
        ] {
            window.simulate_mouse_move(point(px(x), px(50.)), None, Modifiers::default());
            window.run_until_parked_with_frame();
            let red_border = window.update(|window, _| {
                let quads = window.painted_quads();
                quads.iter().any(|quad| quad.border_color == crate::red())
            });
            assert_eq!(red_border, hovered, "{x}");
        }
    }

    #[gpui::test]
    fn releasing_another_button_keeps_the_click_pending(cx: &mut TestAppContext) {
        struct Button(Rc<Cell<usize>>);

        impl Render for Button {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("button")
                    .size(px(50.))
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Button(clicks.clone()));
        let cx = &mut cx;
        let inside = point(px(10.), px(10.));
        let outside = point(px(200.), px(200.));
        cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::none());
        for position in [inside, outside] {
            cx.simulate_mouse_down(position, MouseButton::Right, Modifiers::none());
            cx.simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
            assert_eq!(clicks.get(), 0);
        }
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
        assert_eq!(clicks.get(), 1);
    }

    #[gpui::test]
    fn a_stopped_release_does_not_leave_a_click_for_the_next_release(cx: &mut TestAppContext) {
        struct Row(Rc<Cell<usize>>);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("row")
                    .size(px(50.))
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                    .child(
                        div()
                            .size(px(20.))
                            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
                    )
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Row(clicks.clone()));
        let cx = &mut cx;
        // Both clicks arrive before the next frame.
        cx.update(|window, cx| {
            for position in [point(px(10.), px(10.)), point(px(200.), px(200.))] {
                window.dispatch_event(
                    MouseDownEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
            }
        });
        assert_eq!(clicks.get(), 0);
    }

    #[gpui::test]
    fn a_release_missed_by_the_element_ends_the_press(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug)]
        enum While {
            Hidden,
            Disabled,
        }

        #[derive(Clone)]
        struct Row {
            release: While,
            enabled: Rc<Cell<bool>>,
            painted_active: Rc<Cell<bool>>,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_active = self.painted_active.clone();
                let clicks = self.clicks.clone();
                div().group("row").size(px(50.)).child(
                    div()
                        .id("button")
                        .size_full()
                        .map(|button| match self.release {
                            While::Hidden => button
                                .invisible()
                                .group_hover("row", |style| style.visible()),
                            While::Disabled => button.when(self.enabled.get(), |button| {
                                button.on_drag((), |_, _, _, cx| cx.new(|_| crate::Empty))
                            }),
                        })
                        .when(self.enabled.get(), |button| {
                            button
                                .active(|style| style.text_color(crate::red()))
                                .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                        })
                        .child(canvas(
                            |_, _, _| {},
                            move |_, _, window, _| {
                                painted_active.set(window.text_style().color == crate::red())
                            },
                        )),
                )
            }
        }

        let inside = point(px(10.), px(10.));
        let outside = point(px(200.), px(200.));
        for release in [While::Hidden, While::Disabled] {
            let row = Row {
                release,
                enabled: Rc::new(Cell::new(true)),
                painted_active: Rc::default(),
                clicks: Rc::default(),
            };
            let (view, mut cx) = cx.add_window_view({
                let row = row.clone();
                |_, _| row
            });
            let cx = &mut cx;
            let set_enabled = |enabled, cx: &mut VisualTestContext| {
                row.enabled.set(enabled);
                view.update(cx, |_, cx| cx.notify());
                cx.run_until_parked();
            };
            let left = MouseButton::Left;

            cx.simulate_mouse_move(inside, None, Modifiers::none());
            cx.simulate_mouse_down(inside, left, Modifiers::none());
            cx.run_frame();
            assert!(row.painted_active.get(), "{release:?}");
            match release {
                While::Hidden => {
                    cx.simulate_mouse_move(outside, Some(left), Modifiers::none());
                }
                While::Disabled => set_enabled(false, cx),
            }
            cx.simulate_mouse_up(outside, left, Modifiers::none());
            set_enabled(true, cx);

            // The button is neither pressed nor dragged by a pointer without a press, and a press
            // that began elsewhere doesn't click it.
            cx.simulate_mouse_move(inside, None, Modifiers::none());
            cx.run_frame();
            assert!(!row.painted_active.get(), "{release:?}");
            cx.simulate_mouse_move(point(px(30.), px(30.)), None, Modifiers::none());
            assert!(!cx.update(|_, cx| cx.has_active_drag()), "{release:?}");
            cx.simulate_mouse_down(outside, left, Modifiers::none());
            cx.simulate_mouse_move(inside, Some(left), Modifiers::none());
            cx.simulate_mouse_up(inside, left, Modifiers::none());
            assert_eq!(row.clicks.get(), 0, "{release:?}");
        }
    }

    /// White text on black, swapped while hovered. The underline takes the text color.
    struct HoverColorsTestRow {
        group: bool,
    }

    impl Render for HoverColorsTestRow {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let swap = |style: StyleRefinement| style.bg(crate::white()).text_color(crate::black());
            let row = div()
                .id("row")
                .size_full()
                .bg(crate::black())
                .text_color(crate::white())
                .underline()
                .child("Row");
            div().size_full().group("list").child(if self.group {
                row.group_hover("list", swap)
            } else {
                row.hover(swap)
            })
        }
    }

    struct HoverColorsTestView {
        row: crate::Entity<HoverColorsTestRow>,
        cached: bool,
    }

    impl Render for HoverColorsTestView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let row = crate::AnyView::from(self.row.clone());
            let size = StyleRefinement::default().w(px(100.)).h(px(40.));
            div().size_full().child(if self.cached {
                row.cached(size).into_any_element()
            } else {
                div().w(px(100.)).h(px(40.)).child(row).into_any_element()
            })
        }
    }

    #[gpui::test]
    fn hover_text_and_background_agree_after_key_press(cx: &mut TestAppContext) {
        let normal = (crate::black().into(), crate::white());
        let hovered = (crate::white().into(), crate::black());
        let inside = point(px(10.), px(10.));
        let outside = point(px(300.), px(300.));

        for (group, cached) in [(false, false), (false, true), (true, false), (true, true)] {
            let (_, mut cx) = cx.add_window_view(|_, cx| HoverColorsTestView {
                row: cx.new(|_| HoverColorsTestRow { group }),
                cached,
            });
            // Draws any pending frame, then returns the row's background and text color.
            let painted_colors = |cx: &mut VisualTestContext| {
                cx.run_frame();
                cx.update(|window, _| {
                    let (quads, underlines) = (window.painted_quads(), window.painted_underlines());
                    assert_eq!((quads.len(), underlines.len()), (1, 1));
                    (quads[0].background, underlines[0].color)
                })
            };
            let case = format!("group hover: {group}, cached view: {cached}");

            // The simulated pointer starts at the origin, over the row. Redraw after moving it
            // away, so that no hover is left from the first frame.
            cx.simulate_mouse_move(outside, None, Modifiers::default());
            cx.update(|window, _| window.refresh());
            assert_eq!(painted_colors(&mut cx), normal, "{case}");
            cx.simulate_mouse_move(inside, None, Modifiers::default());
            assert_eq!(painted_colors(&mut cx), hovered, "{case}");

            // The pointer rests on the row while a key goes down.
            cx.simulate_keystrokes("a");
            assert_eq!(painted_colors(&mut cx), normal, "{case}");

            // The next pointer movement brings the hover back.
            cx.simulate_mouse_move(inside + point(px(1.), px(0.)), None, Modifiers::default());
            assert_eq!(painted_colors(&mut cx), hovered, "{case}");
        }
    }

    struct ActiveStyleButton {
        enabled: bool,
        painted: Rc<Cell<(bool, bool)>>,
    }

    impl Render for ActiveStyleButton {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let painted = self.painted.clone();
            div().group("row").size(px(50.)).child(
                div()
                    .id("button")
                    .size_full()
                    .when(self.enabled, |button| {
                        button
                            .active(|style| style.text_color(crate::red()))
                            .group_active("row", |style| style.font_weight(crate::FontWeight::BOLD))
                            .on_drag((), |_, _, _, cx| cx.new(|_| crate::Empty))
                    })
                    .child(canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            let style = window.text_style();
                            painted.set((
                                style.color == crate::red(),
                                style.font_weight == crate::FontWeight::BOLD,
                            ));
                        },
                    )),
            )
        }
    }

    fn press_active_style_button(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ActiveStyleButton>,
        VisualTestContext,
        Rc<Cell<(bool, bool)>>,
    ) {
        let painted = Rc::new(Cell::new((false, false)));
        let (button, mut cx) = cx.add_window_view(|_, _| ActiveStyleButton {
            enabled: true,
            painted: painted.clone(),
        });
        cx.platform_window().simulate_active_status_change(true);
        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.run_frame();
        assert_eq!(painted.get(), (true, true));
        (button, cx, painted)
    }

    fn set_active_style_button_enabled(
        button: &Entity<ActiveStyleButton>,
        enabled: bool,
        cx: &mut VisualTestContext,
    ) {
        button.update(cx, |button, cx| {
            button.enabled = enabled;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
    }

    #[gpui::test]
    fn disabled_active_styles_end_when_another_button_remains_pressed(cx: &mut TestAppContext) {
        let (button, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        let outside = point(px(200.), px(200.));
        set_active_style_button_enabled(&button, false, cx);
        cx.simulate_mouse_down(outside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
        set_active_style_button_enabled(&button, true, cx);

        assert_eq!(painted.get(), (false, false));
        cx.simulate_mouse_up(outside, MouseButton::Right, Modifiers::none());
    }

    #[gpui::test]
    fn disabled_active_styles_end_when_the_button_is_pressed_again_between_frames(
        cx: &mut TestAppContext,
    ) {
        let (button, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        let outside = point(px(200.), px(200.));
        set_active_style_button_enabled(&button, false, cx);
        cx.update(|window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    position: outside,
                    button: MouseButton::Left,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseDownEvent {
                    position: outside,
                    button: MouseButton::Left,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        });
        set_active_style_button_enabled(&button, true, cx);

        assert_eq!(painted.get(), (false, false));
        cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn disabled_active_styles_end_when_the_window_deactivates(cx: &mut TestAppContext) {
        let (button, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        set_active_style_button_enabled(&button, false, cx);
        cx.platform_window().simulate_active_status_change(false);
        set_active_style_button_enabled(&button, true, cx);

        assert_eq!(painted.get(), (false, false));
        cx.simulate_mouse_up(
            point(px(200.), px(200.)),
            MouseButton::Left,
            Modifiers::none(),
        );
    }

    #[gpui::test]
    fn disabled_active_styles_end_when_a_later_press_starts_a_drag(cx: &mut TestAppContext) {
        let (button, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        set_active_style_button_enabled(&button, false, cx);
        cx.simulate_mouse_up(
            point(px(200.), px(200.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        set_active_style_button_enabled(&button, true, cx);
        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.run_frame();
        assert_eq!(painted.get(), (true, true));

        let drag_position = point(px(30.), px(30.));
        cx.simulate_mouse_move(drag_position, MouseButton::Left, Modifiers::none());
        cx.run_frame();
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        assert_eq!(painted.get(), (false, false));
        cx.simulate_mouse_up(drag_position, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn disabled_pending_drag_ends_when_the_button_is_pressed_again_between_frames(
        cx: &mut TestAppContext,
    ) {
        let (button, mut cx, _) = press_active_style_button(cx);
        let cx = &mut cx;
        let outside = point(px(200.), px(200.));
        set_active_style_button_enabled(&button, false, cx);
        cx.update(|window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    position: outside,
                    button: MouseButton::Left,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseDownEvent {
                    position: outside,
                    button: MouseButton::Left,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        });
        set_active_style_button_enabled(&button, true, cx);

        let inside = point(px(30.), px(30.));
        cx.simulate_mouse_move(inside, MouseButton::Left, Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn disabled_pending_drag_ends_after_deactivation_and_a_new_press(cx: &mut TestAppContext) {
        let (button, mut cx, _) = press_active_style_button(cx);
        let cx = &mut cx;
        set_active_style_button_enabled(&button, false, cx);
        cx.platform_window().simulate_active_status_change(false);
        cx.platform_window().simulate_active_status_change(true);
        let outside = point(px(200.), px(200.));
        cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::none());
        set_active_style_button_enabled(&button, true, cx);

        let inside = point(px(30.), px(30.));
        cx.simulate_mouse_move(inside, MouseButton::Left, Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn disabled_pending_drag_survives_the_release_of_another_button(cx: &mut TestAppContext) {
        let (button, mut cx, _) = press_active_style_button(cx);
        let cx = &mut cx;
        let outside = point(px(200.), px(200.));
        set_active_style_button_enabled(&button, false, cx);
        cx.simulate_mouse_down(outside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(outside, MouseButton::Right, Modifiers::none());
        set_active_style_button_enabled(&button, true, cx);

        let inside = point(px(30.), px(30.));
        cx.simulate_mouse_move(inside, MouseButton::Left, Modifiers::none());
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
    }

    #[gpui::test]
    fn a_release_missed_by_the_window_ends_the_press(cx: &mut TestAppContext) {
        #[derive(Clone, Default)]
        struct Button {
            painted_active: Rc<Cell<bool>>,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
            clicks: Rc<RefCell<Vec<&'static str>>>,
        }

        impl Render for Button {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_active = self.painted_active.clone();
                let hover_transitions = self.hover_transitions.clone();
                let record = |name| {
                    let clicks = self.clicks.clone();
                    move |_: &ClickEvent, _: &mut Window, _: &mut App| {
                        clicks.borrow_mut().push(name)
                    }
                };
                div()
                    .id("button")
                    .size(px(50.))
                    .active(|style| style.text_color(crate::red()))
                    .on_hover(move |hovered, _, _| hover_transitions.borrow_mut().push(*hovered))
                    .on_click(record("left"))
                    .on_aux_click(record("aux"))
                    .child(canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            painted_active.set(window.text_style().color == crate::red())
                        },
                    ))
            }
        }

        let button = Button::default();
        let (_, mut cx) = cx.add_window_view({
            let button = button.clone();
            |_, _| button
        });
        let cx = &mut cx;
        let inside = point(px(10.), px(10.));
        let left = MouseButton::Left;

        cx.simulate_mouse_move(inside, None, Modifiers::none());
        cx.simulate_mouse_down(inside, left, Modifiers::none());
        cx.run_frame();
        assert!(button.painted_active.get());

        // The window manager takes over the pointer to move the window, and keeps the release.
        cx.simulate_event(MouseExitEvent {
            position: inside,
            pressed_button: Some(left),
            ..Default::default()
        });
        assert_eq!(*button.hover_transitions.borrow(), [true, false]);
        cx.simulate_mouse_move(inside, None, Modifiers::none());
        cx.run_frame();
        assert!(!button.painted_active.get());
        assert_eq!(*button.hover_transitions.borrow(), [true, false, true]);

        cx.simulate_mouse_down(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        assert_eq!(*button.clicks.borrow(), ["aux"]);
    }

    #[gpui::test]
    fn clicks_use_the_release_of_their_own_button(cx: &mut TestAppContext) {
        struct Button(Rc<RefCell<Vec<&'static str>>>);

        impl Render for Button {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let clicks = self.0.clone();
                    move |_: &ClickEvent, _: &mut Window, _: &mut App| {
                        clicks.borrow_mut().push(name)
                    }
                };
                div()
                    .id("button")
                    .size(px(50.))
                    .on_click(record("left"))
                    .on_aux_click(record("aux"))
            }
        }

        let clicks = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| Button(clicks.clone()));
        let cx = &mut cx;
        let inside = point(px(10.), px(10.));
        let outside = point(px(200.), px(200.));

        // Pressing the right button doesn't replace the left press.
        cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_down(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
        assert_eq!(clicks.take(), ["left"]);
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        assert!(clicks.take().is_empty());

        // Releasing the left button doesn't complete the right click.
        cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_down(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
        assert!(clicks.take().is_empty());
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        assert_eq!(clicks.take(), ["aux"]);
    }

    // macOS reports a release as the right button when Control is down, whatever was pressed.
    #[gpui::test]
    fn a_drag_released_before_the_next_frame_does_not_click(cx: &mut TestAppContext) {
        struct Row(Rc<Cell<usize>>);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("row")
                    .size(px(50.))
                    .on_drag(0_u32, |_, _, _, cx| cx.new(|_| crate::Empty))
                    .child(
                        div()
                            .id("button")
                            .size_full()
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Row(clicks.clone()));
        let cx = &mut cx;
        for distance in [1., 10.] {
            // One update draws only at its end, like a slow frame.
            cx.update(|window, cx| {
                let start = point(px(10.), px(10.));
                let end = point(px(10. + distance), px(10.));
                let button = MouseButton::Left;
                for event in [
                    MouseDownEvent {
                        button,
                        position: start,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    MouseMoveEvent {
                        position: end,
                        pressed_button: Some(button),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    MouseUpEvent {
                        button,
                        position: end,
                        ..Default::default()
                    }
                    .to_platform_input(),
                ] {
                    window.dispatch_event(event, cx);
                }
            });
            assert_eq!(clicks.get(), 1, "moved by {distance}");
        }
    }

    #[gpui::test]
    fn release_reported_as_an_unpressed_button_completes_the_click(cx: &mut TestAppContext) {
        struct Button(Rc<Cell<usize>>);

        impl Render for Button {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.0.clone();
                div()
                    .id("button")
                    .size(px(50.))
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Button(clicks.clone()));
        let cx = &mut cx;
        let inside = point(px(10.), px(10.));
        cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        assert_eq!(clicks.get(), 1);

        // A Control-click released after Control leaves a right press without a right release.
        cx.simulate_mouse_down(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        assert_eq!(clicks.get(), 2);
    }

    #[gpui::test]
    fn gestures_reach_the_hovered_element_after_a_key_press(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<&'static str>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let events = self.0.clone();
                    move || events.borrow_mut().push(name)
                };
                let (pinch, back) = (record("pinch"), record("back"));
                let (pressure, exit) = (record("pressure"), record("exit"));
                div()
                    .size(px(50.))
                    .on_pinch(move |_, _, _| pinch())
                    .on_back_gesture(move |_, _, _| back())
                    .on_mouse_pressure(move |_, _, _| pressure())
                    .on_mouse_exit(move |_, _, _| exit())
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| View(events.clone()));
        let cx = &mut cx;
        for (position, expected) in [
            (
                point(px(10.), px(10.)),
                &["pinch", "back", "pressure", "exit"][..],
            ),
            (point(px(100.), px(100.)), &[]),
        ] {
            cx.simulate_mouse_move(position, None, Modifiers::none());
            cx.simulate_keystrokes("a");
            cx.simulate_event(PinchEvent {
                position,
                ..Default::default()
            });
            cx.simulate_event(BackGestureEvent {
                start_position: position,
                ..Default::default()
            });
            cx.simulate_event(MousePressureEvent {
                position,
                ..Default::default()
            });
            cx.simulate_event(MouseExitEvent {
                position,
                ..Default::default()
            });
            assert_eq!(events.take(), expected);
        }
    }

    #[gpui::test]
    fn pressure_reaches_its_position_in_both_phases_after_a_key_press(cx: &mut TestAppContext) {
        struct Panes(Rc<RefCell<Vec<&'static str>>>);

        impl Render for Panes {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let events = self.0.clone();
                    move |_: &MousePressureEvent, _: &mut Window, _: &mut App| {
                        events.borrow_mut().push(name)
                    }
                };
                let events = self.0.clone();
                div()
                    .id("panes")
                    .focusable()
                    .flex()
                    .on_modifiers_changed(move |_, _, _| events.borrow_mut().push("modifiers"))
                    .child(
                        div()
                            .size(px(50.))
                            .capture_mouse_pressure(record("left capture"))
                            .on_mouse_pressure(record("left bubble")),
                    )
                    .child(
                        div()
                            .size(px(50.))
                            .capture_mouse_pressure(record("right capture"))
                            .on_mouse_pressure(record("right bubble")),
                    )
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| Panes(events.clone()));
        let cx = &mut cx;
        cx.simulate_mouse_down(
            point(px(49.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_keystrokes("a");
        let position = point(px(51.), px(10.));
        cx.simulate_event(MousePressureEvent {
            position,
            stage: crate::PressureStage::Force,
            modifiers: Modifiers::shift(),
            pressure: 0.75,
        });
        assert_eq!(events.take(), ["right capture", "right bubble"]);
        cx.update(|window, _| {
            assert_eq!(window.mouse_position(), position);
            assert_eq!(window.modifiers(), Modifiers::shift());
            assert!(window.last_input_was_keyboard());
        });
        cx.simulate_modifiers_change(Modifiers::none());
        assert_eq!(events.take(), ["modifiers"]);
    }

    #[gpui::test]
    fn capture_pinch_hears_only_pinches_over_its_element(cx: &mut TestAppContext) {
        struct Panes(Rc<RefCell<Vec<&'static str>>>);

        impl Render for Panes {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let events = self.0.clone();
                    move |_: &PinchEvent, _: &mut Window, _: &mut App| {
                        events.borrow_mut().push(name)
                    }
                };
                div()
                    .flex()
                    .child(div().size(px(50.)).capture_pinch(record("left")))
                    .child(div().size(px(50.)).capture_pinch(record("right")))
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| Panes(events.clone()));
        let cx = &mut cx;
        for (position, expected) in [
            (point(px(10.), px(10.)), &["left"][..]),
            (point(px(60.), px(10.)), &["right"]),
            (point(px(10.), px(60.)), &[]),
        ] {
            // A pinch still reaches its element after a key press.
            cx.simulate_keystrokes("a");
            cx.simulate_event(PinchEvent {
                position,
                ..Default::default()
            });
            assert_eq!(events.take(), expected, "pinch at {position:?}");
        }
    }

    #[gpui::test]
    fn mouse_listeners_survive_arena_clear_in_dispatch_order(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<&'static str>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let events = self.0.clone();
                    move |_: &MouseDownEvent, _: &mut Window, _: &mut App| {
                        events.borrow_mut().push(name)
                    }
                };
                div()
                    .size(px(50.))
                    .capture_any_mouse_down(record("capture 1"))
                    .on_any_mouse_down(record("bubble 1"))
                    .on_mouse_move(|_, _, _| panic!("wrong event type"))
                    .capture_any_mouse_down(record("capture 2"))
                    .on_any_mouse_down(record("bubble 2"))
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window(|_, _| View(events.clone()));
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx);
            window.dispatch_event(
                MouseDownEvent {
                    position: point(px(10.), px(10.)),
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert_eq!(
            *events.borrow(),
            ["capture 1", "capture 2", "bubble 2", "bubble 1"]
        );
    }

    #[gpui::test]
    fn drag_preview_disappears_after_accepted_and_rejected_drops(cx: &mut TestAppContext) {
        struct Preview;

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(20.))
                    .bg(crate::rgb(0xff0000))
                    .debug_selector(|| "preview".into())
            }
        }

        struct Slot {
            accepts: bool,
            dropped: Rc<Cell<Option<u32>>>,
        }

        impl Render for Slot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let accepts = self.accepts;
                let dropped = self.dropped.clone();
                div()
                    .id("slot")
                    .size(px(50.))
                    .on_drag(7_u32, |_, _, _, cx| cx.new(|_| Preview))
                    .can_drop(move |_, _, _| accepts)
                    .on_drop(move |value: &u32, _, _| dropped.set(Some(*value)))
            }
        }

        for accepts in [true, false] {
            let dropped = Rc::new(Cell::new(None));
            let (_, mut cx) = cx.add_window_view(|_, _| Slot {
                accepts,
                dropped: dropped.clone(),
            });
            let cx = &mut cx;
            let target = point(px(30.), px(30.));
            cx.simulate_mouse_down(
                point(px(10.), px(10.)),
                MouseButton::Left,
                Modifiers::none(),
            );
            cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::none());
            cx.run_frame();
            assert!(cx.debug_bounds("preview").is_some());

            cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
            cx.run_frame();
            assert!(!cx.update(|_, cx| cx.has_active_drag()));
            assert_eq!(dropped.get(), accepts.then_some(7));
            assert!(cx.debug_bounds("preview").is_none(), "accepts = {accepts}");
        }
    }

    #[gpui::test]
    fn group_drag_over_applies_to_elements_without_other_interactivity(cx: &mut TestAppContext) {
        struct DraggedItem;
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .id("source")
                            .size(px(20.))
                            .on_drag(DraggedItem, |_, _, _, cx| cx.new(|_| crate::Empty)),
                    )
                    .child(
                        div().size(px(50.)).group("target").child(
                            div()
                                .size(px(10.))
                                .bg(crate::red())
                                .group_drag_over::<DraggedItem>("target", |style| {
                                    style.bg(crate::blue())
                                }),
                        ),
                    )
            }
        }

        fn paints(cx: &mut VisualTestContext, color: crate::Hsla) -> bool {
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx);
                window
                    .painted_quads()
                    .iter()
                    .any(|quad| quad.background == color.into())
            })
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        let left = crate::MouseButton::Left;
        cx.simulate_mouse_down(point(px(5.), px(5.)), left, Modifiers::none());
        cx.simulate_mouse_move(point(px(15.), px(15.)), left, Modifiers::none());
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        assert!(paints(cx, crate::red()) && !paints(cx, crate::blue()));

        // Over the group, but not over the styled child.
        cx.simulate_mouse_move(point(px(40.), px(60.)), left, Modifiers::none());
        assert!(paints(cx, crate::blue()) && !paints(cx, crate::red()));

        cx.simulate_mouse_move(point(px(200.), px(200.)), left, Modifiers::none());
        assert!(paints(cx, crate::red()) && !paints(cx, crate::blue()));
    }

    #[gpui::test]
    fn a_drop_that_a_child_rejects_reaches_its_parent(cx: &mut TestAppContext) {
        struct Column {
            card_accepts: bool,
            dropped_on: Rc<RefCell<Vec<&'static str>>>,
        }

        impl Render for Column {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let card_accepts = self.card_accepts;
                let record = |target| {
                    let dropped_on = self.dropped_on.clone();
                    move |_: &u32, _: &mut Window, _: &mut App| dropped_on.borrow_mut().push(target)
                };
                div().size_full().on_drop(record("column")).child(
                    div()
                        .id("card")
                        .size(px(50.))
                        .on_drag(7_u32, |_, _, _, cx| cx.new(|_| crate::Empty))
                        .can_drop(move |_, _, _| card_accepts)
                        .on_drop(record("card")),
                )
            }
        }

        for (card_accepts, target) in [(true, "card"), (false, "column")] {
            let dropped_on = Rc::new(RefCell::new(Vec::new()));
            let (_, mut cx) = cx.add_window_view(|_, _| Column {
                card_accepts,
                dropped_on: dropped_on.clone(),
            });
            let left = MouseButton::Left;
            cx.simulate_mouse_down(point(px(10.), px(10.)), left, Modifiers::none());
            cx.simulate_mouse_move(point(px(30.), px(30.)), Some(left), Modifiers::none());
            cx.simulate_mouse_up(point(px(30.), px(30.)), left, Modifiers::none());
            assert_eq!(*dropped_on.borrow(), [target]);
            assert!(!cx.update(|_, cx| cx.has_active_drag()));
        }
    }

    #[gpui::test]
    fn only_the_window_under_the_pointer_draws_the_drag_preview(cx: &mut TestAppContext) {
        struct Preview;

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(20.))
                    .bg(crate::rgb(0xff0000))
                    .debug_selector(|| "preview".into())
            }
        }

        struct Slot;

        impl Render for Slot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("slot")
                    .size(px(50.))
                    .on_drag(7_u32, |_, _, _, cx| cx.new(|_| Preview))
            }
        }

        let source = cx.add_window(|_, _| Slot);
        let other = cx.add_window(|_, _| Slot);
        let mut source = VisualTestContext::from_window(source.into(), cx);
        let mut other = VisualTestContext::from_window(other.into(), cx);

        source.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        source.simulate_mouse_move(
            point(px(30.), px(30.)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );
        source.run_frame();
        assert!(source.debug_bounds("preview").is_some());

        source.simulate_event(crate::MouseExitEvent {
            position: point(px(-1.), px(30.)),
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        source.run_frame();
        assert!(source.update(|_, cx| cx.has_active_drag()));
        assert!(source.debug_bounds("preview").is_none());

        source.simulate_mouse_move(
            point(px(30.), px(30.)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );
        source.run_frame();
        assert!(source.debug_bounds("preview").is_some());

        // The other window redraws for a reason of its own while the drag goes on.
        other.update(|window, _| window.refresh());
        assert!(other.debug_bounds("preview").is_none());

        other.simulate_event(FileDropEvent::Exited);
        assert!(source.update(|_, cx| cx.has_active_drag()));
        assert!(source.debug_bounds("preview").is_some());

        // The preview follows the pointer into a window that receives it.
        other.simulate_mouse_move(
            point(px(30.), px(30.)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );
        other.run_frame();
        assert!(other.debug_bounds("preview").is_some());
        assert!(source.debug_bounds("preview").is_none());

        source.simulate_event(FileDropEvent::Exited);
        assert!(other.debug_bounds("preview").is_some());
    }

    #[gpui::test]
    fn drag_moves_redraw_only_the_cached_views_they_restyle(cx: &mut TestAppContext) {
        struct Preview;

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(5.)).bg(crate::white())
            }
        }

        struct Source(Rc<Cell<usize>>);

        impl Render for Source {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
                    .id("source")
                    .size_full()
                    .hover(|style| style.bg(crate::yellow()))
                    .on_drag(ExternalPaths(Default::default()), |_, _, _, cx| {
                        cx.new(|_| Preview)
                    })
            }
        }

        struct Targets;

        impl Render for Targets {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let half = || div().w_full().h(px(20.));
                div()
                    .size_full()
                    .child(half().drag_over::<ExternalPaths>(|style, _, window, _| {
                        let left = window.mouse_position().x < px(120.);
                        style.bg(if left { crate::red() } else { crate::blue() })
                    }))
                    .child(half().drag_over::<u32>(|style, _, _, _| style.bg(crate::black())))
                    .child(
                        half()
                            .invisible()
                            .bg(crate::green())
                            .group_drag_over::<ExternalPaths>("zone", |style| style.visible()),
                    )
            }
        }

        struct Page {
            source: crate::Entity<Source>,
            targets: crate::Entity<Targets>,
        }

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let full = || StyleRefinement::default().size_full();
                div()
                    .flex()
                    .size(px(300.))
                    .child(
                        div()
                            .size(px(80.))
                            .child(self.source.clone().cached(full())),
                    )
                    .child(
                        div()
                            .group("zone")
                            .size(px(80.))
                            .child(self.targets.clone().cached(full())),
                    )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, cx| Page {
            source: cx.new(|_| Source(renders.clone())),
            targets: cx.new(|_| Targets),
        });
        let cx = &mut cx;
        let painted = |cx: &mut VisualTestContext| {
            cx.update(|window, _| {
                let quads = &window.rendered_frame.scene.quads;
                quads
                    .iter()
                    .map(|quad| (quad.bounds, quad.background))
                    .collect::<Vec<_>>()
            })
        };
        let start = point(px(10.), px(10.));
        let path = [
            (15., 15.),
            (100., 10.),
            (140., 10.),
            (140., 30.),
            (90., 50.),
            (90., 75.),
            (200., 200.),
            (100., 10.),
            (15., 15.),
        ];

        for from_platform in [false, true] {
            cx.simulate_mouse_move(start, None, Modifiers::none());
            cx.run_frame();
            assert_eq!(painted(cx).len(), 1, "the source is hovered");
            if from_platform {
                cx.simulate_event(FileDropEvent::Entered {
                    position: start,
                    paths: ExternalPaths(Default::default()),
                });
                cx.run_frame();
                assert_eq!(painted(cx).len(), 0, "a drag ends the hover style");
            } else {
                cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            }
            for (step, (x, y)) in path.into_iter().enumerate() {
                let before = renders.get();
                cx.simulate_mouse_move(point(px(x), px(y)), MouseButton::Left, Modifiers::none());
                cx.run_frame();
                let moved = painted(cx);
                if step > 0 {
                    assert_eq!(
                        renders.get(),
                        before,
                        "the source was drawn again at {x}, {y}"
                    );
                }
                cx.update(|window, _| window.refresh());
                cx.run_frame();
                assert_eq!(moved, painted(cx), "{x}, {y}");
            }
            cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::none());
        }
    }

    #[gpui::test]
    fn stopping_a_drag_from_another_window_removes_its_preview(cx: &mut TestAppContext) {
        struct Preview;

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "preview".into())
            }
        }

        struct Slot;

        impl Render for Slot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("slot")
                    .size(px(50.))
                    .on_drag(7_u32, |_, _, _, cx| cx.new(|_| Preview))
            }
        }

        let source = cx.add_window(|_, _| Slot);
        let other = cx.add_window(|_, _| Slot);
        let mut source = VisualTestContext::from_window(source.into(), cx);
        let mut other = VisualTestContext::from_window(other.into(), cx);

        source.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        source.simulate_mouse_move(
            point(px(30.), px(30.)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );
        source.run_frame();
        assert!(source.debug_bounds("preview").is_some());

        assert!(other.update(|window, cx| cx.stop_active_drag(window)));
        source.run_frame();
        assert!(source.debug_bounds("preview").is_none());
    }

    #[gpui::test]
    fn every_drop_listener_of_the_dragged_type_receives_the_drop(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<(&'static str, u32)>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let drops = self.0.clone();
                    move |value: &u32, _: &mut Window, _: &mut App| {
                        drops.borrow_mut().push((name, *value))
                    }
                };
                div()
                    .id("slot")
                    .size(px(50.))
                    .on_drag(7_u32, |_, _, _, cx| cx.new(|_| crate::Empty))
                    .on_drop(record("first"))
                    .on_drop(record("second"))
            }
        }

        let drops = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view({
            let drops = drops.clone();
            |_, _| View(drops)
        });
        let cx = &mut cx;
        let target = point(px(30.), px(30.));
        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert_eq!(*drops.borrow(), [("first", 7), ("second", 7)]);
    }

    #[gpui::test]
    fn removing_a_group_restores_the_hidden_child_layout(cx: &mut TestAppContext) {
        struct Row {
            grouped: bool,
        }

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(100.))
                    .when(self.grouped, |row| row.group("row"))
                    .child(
                        div()
                            .id("badge")
                            .debug_selector(|| "badge".into())
                            .size(px(20.))
                            .invisible()
                            .group_hover("row", |style| style.visible().size(px(40.))),
                    )
            }
        }

        let (row, mut cx) = cx.add_window_view(|_, _| Row { grouped: true });
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(50.), px(50.)), None, Modifiers::none());
        cx.run_frame();
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("badge").unwrap().size.width, px(40.));
        row.update(cx, |row, cx| {
            row.grouped = false;
            cx.notify();
        });
        cx.run_frame();
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("badge").unwrap().size.width, px(20.));
    }

    struct GroupHoverTestView {
        render_count: Rc<Cell<usize>>,
        anonymous_paint_count: Rc<Cell<usize>>,
        stateful_width: Rc<Cell<Pixels>>,
    }

    impl Render for GroupHoverTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);
            let anonymous_paint_count = self.anonymous_paint_count.clone();
            let stateful_width = self.stateful_width.clone();
            div().size_full().child(
                div()
                    .ml(px(20.))
                    .mt(px(20.))
                    .size(px(50.))
                    .relative()
                    .group("hover-group")
                    .child(
                        div()
                            .absolute()
                            .size_full()
                            .invisible()
                            .group_hover("hover-group", |style| style.visible())
                            .child(canvas(
                                |_, _, _| {},
                                move |_, _, _, _| {
                                    anonymous_paint_count.set(anonymous_paint_count.get() + 1)
                                },
                            )),
                    )
                    .child(
                        div()
                            .id("stateful-group-hover-target")
                            .absolute()
                            .top_0()
                            .left_0()
                            .size(px(10.))
                            .group_hover("hover-group", |style| style.size(px(20.)))
                            .child(canvas(
                                move |bounds, _, _| stateful_width.set(bounds.size.width),
                                |_, _, _, _| {},
                            )),
                    ),
            )
        }
    }

    #[gpui::test]
    fn cached_group_hover_stops_after_the_painted_border(cx: &mut TestAppContext) {
        struct CachedTile(Rc<Cell<usize>>);

        impl Render for CachedTile {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
                    .size_full()
                    .bg(crate::blue())
                    .group_hover("border", |style| style.bg(crate::red()))
            }
        }

        struct BorderedView {
            tile: crate::Entity<CachedTile>,
            border: Pixels,
        }

        impl Render for BorderedView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .group("border")
                    .overflow_hidden()
                    .w(px(41.6) + self.border)
                    .h(px(50.))
                    .border_r(self.border)
                    .border_color(crate::white())
                    .child(
                        self.tile
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (view, mut window) = cx.add_window_view(|_, cx| BorderedView {
            tile: cx.new(|_| CachedTile(renders.clone())),
            border: px(0.8),
        });
        let window = &mut window;
        let paints = |window: &Window, color| {
            let mut quads = window.rendered_frame.scene.quads.iter();
            quads.any(|quad| quad.background.solid == color)
        };
        window.update(|window, cx| {
            window.set_scale_factor(1.25);
            window.draw(cx);
        });
        for (x, expected) in [
            (51.75, crate::red()),
            // On the border.
            (52., crate::red()),
            (53.25, crate::blue()),
        ] {
            window.simulate_mouse_move(point(px(x / 1.25), px(20.)), None, Modifiers::none());
            window.update(|window, cx| {
                window.draw(cx);
                let count = renders.get();
                window.draw(cx);
                assert_eq!(renders.get(), count);
                assert!(paints(window, expected), "{x}");
            });
        }
        // The border grows under the pointer. The same frame has to show it.
        window.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.border = px(1.6);
                cx.notify();
            });
            window.draw(cx);
            assert!(paints(window, crate::red()));
        });
    }

    #[gpui::test]
    fn group_hover_styles_update_only_on_transitions(cx: &mut TestAppContext) {
        let render_count = Rc::new(Cell::new(0));
        let anonymous_paint_count = Rc::new(Cell::new(0));
        let stateful_width = Rc::new(Cell::new(px(0.)));
        let window = cx.add_window({
            let render_count = render_count.clone();
            let anonymous_paint_count = anonymous_paint_count.clone();
            let stateful_width = stateful_width.clone();
            move |_, _| GroupHoverTestView {
                render_count,
                anonymous_paint_count,
                stateful_width,
            }
        });
        let window = AnyWindowHandle::from(window);

        cx.update_window(window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(anonymous_paint_count.get(), 0);
        assert_eq!(stateful_width.get(), px(10.));

        let move_mouse = |cx: &mut TestAppContext, position| {
            cx.update_window(window, |_, window, cx| {
                window.dispatch_mouse_move(position, cx)
            })
            .unwrap();
            cx.run_frame();
        };

        let initial_render_count = render_count.get();
        move_mouse(cx, point(px(25.), px(25.)));
        assert_eq!(render_count.get(), initial_render_count + 1);
        assert_eq!(anonymous_paint_count.get(), 1);
        assert_eq!(stateful_width.get(), px(20.));

        move_mouse(cx, point(px(30.), px(30.)));
        assert_eq!(render_count.get(), initial_render_count + 1);
        assert_eq!(anonymous_paint_count.get(), 1);
        assert_eq!(stateful_width.get(), px(20.));

        move_mouse(cx, point(px(5.), px(5.)));
        assert_eq!(render_count.get(), initial_render_count + 2);
        assert_eq!(anonymous_paint_count.get(), 1);
        assert_eq!(stateful_width.get(), px(10.));

        move_mouse(cx, point(px(10.), px(10.)));
        assert_eq!(render_count.get(), initial_render_count + 2);
        assert_eq!(anonymous_paint_count.get(), 1);
        assert_eq!(stateful_width.get(), px(10.));

        let mut cx = VisualTestContext::from_window(window, cx);
        let scroll = ScrollEvent {
            position: point(px(25.), px(25.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-10.))),
            ..Default::default()
        };
        cx.simulate_event(ScrollEvent {
            source: ScrollSource::Touch,
            ..scroll
        });
        assert_eq!(render_count.get(), initial_render_count + 2);

        cx.simulate_event(scroll.clone());
        cx.run_frame();
        assert_eq!(anonymous_paint_count.get(), 2);
        assert_eq!(stateful_width.get(), px(20.));

        cx.simulate_event(scroll);
        assert_eq!(render_count.get(), initial_render_count + 3);
    }

    #[gpui::test]
    fn hover_style_follows_the_pointer_without_an_element_id(cx: &mut TestAppContext) {
        struct View(Rc<Cell<bool>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_red = self.0.clone();
                div().size_full().child(
                    div()
                        .ml(px(20.))
                        .mt(px(20.))
                        .size(px(10.))
                        .hover(|style| style.text_color(crate::red()))
                        .child(canvas(
                            |_, _, _| {},
                            move |_, _, window, _| {
                                painted_red.set(window.text_style().color == crate::red())
                            },
                        )),
                )
            }
        }

        let painted_red = Rc::new(Cell::new(false));
        let window = cx.add_window({
            let painted_red = painted_red.clone();
            move |_, _| View(painted_red)
        });
        let window = AnyWindowHandle::from(window);
        let move_mouse = |cx: &mut TestAppContext, position| {
            cx.update_window(window, |_, window, cx| {
                window.dispatch_mouse_move(position, cx)
            })
            .unwrap();
        };
        cx.update_window(window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert!(!painted_red.get());

        move_mouse(cx, point(px(25.), px(25.)));
        cx.run_frame();
        assert!(painted_red.get(), "not redrawn when the pointer entered");

        move_mouse(cx, point(px(5.), px(5.)));
        cx.run_frame();
        assert!(!painted_red.get(), "not redrawn when the pointer left");
    }

    #[gpui::test]
    fn hover_style_moves_to_the_row_under_the_pointer_after_scrolling(cx: &mut TestAppContext) {
        struct Rows([Rc<Cell<bool>>; 3]);

        impl Render for Rows {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().id("rows").size(px(40.)).overflow_y_scroll().children(
                    self.0.iter().enumerate().map(|(index, painted_red)| {
                        let painted_red = painted_red.clone();
                        div()
                            .id(index)
                            .h(px(20.))
                            .hover(|style| style.text_color(crate::red()))
                            .child(canvas(
                                |_, _, _| {},
                                move |_, _, window, _| {
                                    painted_red.set(window.text_style().color == crate::red())
                                },
                            ))
                    }),
                )
            }
        }

        let painted_red = [(); 3].map(|_| Rc::new(Cell::new(false)));
        let (_, mut cx) = cx.add_window_view({
            let painted_red = painted_red.clone();
            |_, _| Rows(painted_red)
        });
        let cx = &mut cx;
        let painted_red = || painted_red.each_ref().map(|painted_red| painted_red.get());

        let pointer = point(px(10.), px(30.));
        cx.simulate_mouse_move(pointer, None, Modifiers::none());
        cx.run_frame();
        assert_eq!(painted_red(), [false, true, false]);

        let scroll = ScrollEvent {
            position: pointer,
            delta: ScrollDelta::Pixels(point(px(0.), px(-20.))),
            ..Default::default()
        };
        cx.simulate_event(scroll.clone());
        cx.run_frame();
        assert_eq!(painted_red(), [false, false, true]);

        // The second row moved up with the content.
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.run_frame();
        assert_eq!(painted_red(), [false, true, false]);

        cx.simulate_event(scroll);
        cx.run_frame();
        assert_eq!(painted_red(), [false, false, true]);
    }

    struct HoverWithoutIdTestView {
        render_count: Rc<Cell<usize>>,
    }

    impl Render for HoverWithoutIdTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);
            div()
                .size_full()
                .child(div().size(px(40.)).hover(|style| style.bg(crate::red())))
        }
    }

    #[gpui::test]
    fn hover_style_without_an_id_repaints_only_on_transitions(cx: &mut TestAppContext) {
        let render_count = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view({
            let render_count = render_count.clone();
            |_, _| HoverWithoutIdTestView { render_count }
        });
        let mut paints_hover_at = |x: f32| {
            cx.simulate_mouse_move(point(px(x), px(10.)), None, Modifiers::none());
            cx.run_frame();
            cx.update(|window, _| {
                window
                    .painted_quads()
                    .iter()
                    .any(|quad| quad.background == crate::red().into())
            })
        };

        // The first move also changes the input modality, which redraws the window.
        assert!(!paints_hover_at(100.));
        let initial_render_count = render_count.get();

        assert!(paints_hover_at(10.));
        assert_eq!(render_count.get(), initial_render_count + 1);

        assert!(paints_hover_at(20.));
        assert_eq!(render_count.get(), initial_render_count + 1);

        assert!(!paints_hover_at(100.));
        assert_eq!(render_count.get(), initial_render_count + 2);
    }

    struct HoverListenerLayoutTestView {
        target_left: Pixels,
        hover_transitions: Rc<RefCell<Vec<bool>>>,
    }

    impl Render for HoverListenerLayoutTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let hover_transitions = self.hover_transitions.clone();
            div().relative().size_full().child(
                div()
                    .id("hover-target")
                    .absolute()
                    .left(self.target_left)
                    .top_0()
                    .size(px(20.))
                    .on_click(|_, _, _| {})
                    .on_hover(move |is_hovered, _, _| {
                        hover_transitions.borrow_mut().push(*is_hovered);
                    }),
            )
        }
    }

    #[gpui::test]
    fn laid_out_hover_styles_follow_content_under_a_still_pointer(cx: &mut TestAppContext) {
        struct Rows([Rc<Cell<Pixels>>; 4]);

        impl Render for Rows {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().id("rows").size(px(40.)).overflow_y_scroll().children(
                    self.0.iter().enumerate().map(|(index, width)| {
                        let width = width.clone();
                        let row = div().id(index).w(px(10.)).h_full();
                        div().group("row").h(px(20.)).child(
                            if index % 2 == 0 {
                                row.hover(|style| style.w(px(30.)))
                            } else {
                                row.group_hover("row", |style| style.w(px(30.)))
                            }
                            .child(
                                canvas(
                                    move |bounds, _, _| width.set(bounds.size.width),
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                        )
                    }),
                )
            }
        }

        let widths = [(); 4].map(|_| Rc::new(Cell::new(px(0.))));
        let (_, mut cx) = cx.add_window_view(|_, _| Rows(widths.clone()));
        let cx = &mut cx;
        let hovered = || widths.each_ref().map(|width| width.get() == px(30.));

        let position = point(px(5.), px(30.));
        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.run_frame();
        assert_eq!(hovered(), [false, true, false, false]);

        for expected in [[false, false, true, false], [false, false, false, true]] {
            cx.simulate_event(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(-20.))),
                ..Default::default()
            });
            cx.run_frame();
            cx.run_until_parked_with_frame();
            assert_eq!(hovered(), expected);
        }
    }

    #[gpui::test]
    fn a_hover_style_that_moves_the_element_off_the_pointer_settles(cx: &mut TestAppContext) {
        struct View(Rc<Cell<usize>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                assert!(
                    self.0.get() < 20,
                    "redrawn every frame under a still pointer"
                );
                div()
                    .id("target")
                    .size(px(20.))
                    .hover(|style| style.ml(px(100.)))
            }
        }

        let renders = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| View(renders.clone()));
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn default_hover_listener_updates_when_layout_changes_under_stationary_mouse(
        cx: &mut TestAppContext,
    ) {
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let hover_transitions = hover_transitions.clone();
            move |_, _| HoverListenerLayoutTestView {
                target_left: px(40.),
                hover_transitions,
            }
        });
        let any_window = AnyWindowHandle::from(window);

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx);
            window.dispatch_mouse_move(point(px(10.), px(10.)), cx);
        })
        .unwrap();
        assert!(hover_transitions.borrow().is_empty());

        window
            .update(cx, |view, _, cx| {
                view.target_left = px(0.);
                cx.notify();
            })
            .unwrap();
        cx.update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        window
            .update(cx, |view, _, cx| {
                view.target_left = px(40.);
                cx.notify();
            })
            .unwrap();
        cx.update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true, false]);
    }

    #[gpui::test]
    fn hover_listener_in_a_cached_view_follows_an_overlay_under_a_still_pointer(
        cx: &mut TestAppContext,
    ) {
        let renders = check_cached_hover(cx, |target| target.into_any_element());
        assert_eq!(renders, 1);
    }

    #[gpui::test]
    fn cached_hover_listener_with_hover_style_follows_an_overlay(cx: &mut TestAppContext) {
        check_cached_hover(cx, |target| {
            target
                .hover(|style| style.bg(crate::red()))
                .into_any_element()
        });
    }

    #[gpui::test]
    fn cached_hover_listener_with_group_style_follows_an_overlay(cx: &mut TestAppContext) {
        check_cached_hover(cx, |target| {
            div()
                .group("row")
                .size_full()
                .child(target.group_hover("row", |style| style.bg(crate::red())))
                .into_any_element()
        });
    }

    fn check_cached_hover(
        cx: &mut TestAppContext,
        style_target: fn(Stateful<Div>) -> AnyElement,
    ) -> usize {
        struct Target {
            style_target: fn(Stateful<Div>) -> AnyElement,
            transitions: Rc<RefCell<Vec<bool>>>,
            renders: Rc<Cell<usize>>,
        }

        impl Render for Target {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let transitions = self.transitions.clone();
                let target = div()
                    .id("target")
                    .size_full()
                    .on_hover(move |hovered, _, _| transitions.borrow_mut().push(*hovered));
                (self.style_target)(target)
            }
        }

        struct Root {
            target: crate::Entity<Target>,
            covered: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .left(px(100.))
                    .size(px(100.))
                    .child(
                        crate::AnyView::from(self.target.clone())
                            .cached(crate::StyleRefinement::default().size_full()),
                    )
                    .when(self.covered, |this| {
                        this.child(div().absolute().top_0().left_0().size_full().occlude())
                    })
            }
        }

        let transitions = Rc::new(RefCell::new(Vec::new()));
        let renders = Rc::new(Cell::new(0));
        let (root, mut cx) = cx.add_window_view({
            let (transitions, renders) = (transitions.clone(), renders.clone());
            |_, cx| Root {
                target: cx.new(|_| Target {
                    style_target,
                    transitions,
                    renders,
                }),
                covered: false,
            }
        });
        let cx = &mut cx;
        assert_eq!((transitions.borrow().len(), renders.get()), (0, 1));
        // The pointer entering the window redraws every view, so do that before counting.
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.run_frame();
        renders.set(1);
        cx.simulate_mouse_move(point(px(150.), px(50.)), None, Modifiers::none());
        cx.run_until_parked_with_frame();
        assert_eq!(*transitions.borrow(), [true]);

        for (covered, expected) in [(true, &[true, false][..]), (false, &[true, false, true])] {
            root.update(cx, |root, cx| {
                root.covered = covered;
                cx.notify();
            });
            cx.run_frame();
            cx.run_until_parked();
            assert_eq!(*transitions.borrow(), expected);
        }
        renders.get()
    }

    #[gpui::test]
    fn hover_styles_in_a_cached_view_follow_an_overlay_under_a_still_pointer(
        cx: &mut TestAppContext,
    ) {
        struct Target(Box<dyn Fn() -> Div>);

        impl Render for Target {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                (self.0)()
            }
        }

        struct Root {
            target: Entity<Target>,
            covered: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let full_size = StyleRefinement::default().size_full();
                div()
                    .size(px(100.))
                    .child(self.target.clone().cached(full_size))
                    .when(self.covered, |this| {
                        this.child(div().absolute().inset_0().occlude())
                    })
            }
        }

        let highlight = || {
            div()
                .size_full()
                .group_hover("row", |style| style.bg(crate::red()))
        };
        let nested = cx.new(|_| Target(Box::new(highlight)));
        let targets: [Box<dyn Fn() -> Div>; 5] = [
            Box::new(|| div().size_full().hover(|style| style.bg(crate::red()))),
            Box::new(|| {
                div()
                    .size_full()
                    .bg(crate::red())
                    .invisible()
                    .hover(|style| style.visible())
            }),
            Box::new(move || div().group("row").size_full().child(highlight())),
            Box::new(|| {
                let shown_on_hover = div()
                    .size_full()
                    .bg(crate::red())
                    .invisible()
                    .group_hover("row", |style| style.visible());
                div().group("row").size_full().child(shown_on_hover)
            }),
            Box::new(move || {
                let full_size = StyleRefinement::default().size_full();
                div()
                    .group("row")
                    .size_full()
                    .child(nested.clone().cached(full_size))
            }),
        ];
        for (ix, target) in targets.into_iter().enumerate() {
            let (root, mut cx) = cx.add_window_view(|_, cx| Root {
                target: cx.new(|_| Target(target)),
                covered: false,
            });
            let cx = &mut cx;
            let highlighted = |cx: &mut VisualTestContext| {
                cx.update(|window, _| {
                    window
                        .painted_quads()
                        .iter()
                        .any(|quad| quad.background.as_solid() == Some(crate::red()))
                })
            };
            cx.simulate_mouse_move(point(px(50.), px(50.)), None, Modifiers::none());
            cx.run_until_parked_with_frame();
            assert!(highlighted(cx), "target {ix}");

            for covered in [true, false] {
                root.update(cx, |root, cx| {
                    root.covered = covered;
                    cx.notify();
                });
                cx.run_until_parked_with_frame();
                cx.run_until_parked_with_frame();
                assert_eq!(highlighted(cx), !covered, "target {ix}");
            }
        }
    }

    #[gpui::test]
    fn hover_listener_ends_when_the_pointer_leaves_an_invisible_element(cx: &mut TestAppContext) {
        struct View {
            invisible: bool,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let hover_transitions = self.hover_transitions.clone();
                div()
                    .id("target")
                    .size(px(20.))
                    .when(self.invisible, |target| target.invisible())
                    .on_hover(move |hovered, _, _| hover_transitions.borrow_mut().push(*hovered))
            }
        }

        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let (view, mut cx) = cx.add_window_view(|_, _| View {
            invisible: false,
            hover_transitions: hover_transitions.clone(),
        });
        let cx = &mut cx;
        let inside = point(px(10.), px(10.));
        let outside = point(px(50.), px(50.));

        cx.simulate_mouse_move(inside, None, Modifiers::none());
        assert_eq!(*hover_transitions.borrow(), [true]);

        view.update(cx, |view, cx| {
            view.invisible = true;
            cx.notify();
        });
        cx.simulate_mouse_move(outside, None, Modifiers::none());
        assert_eq!(*hover_transitions.borrow(), [true, false]);

        // An invisible element doesn't start to be hovered.
        cx.simulate_mouse_move(inside, None, Modifiers::none());
        assert_eq!(*hover_transitions.borrow(), [true, false]);

        view.update(cx, |view, cx| {
            view.invisible = false;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(*hover_transitions.borrow(), [true, false, true]);
    }

    #[gpui::test]
    fn hover_ends_when_the_pointer_leaves_the_window(cx: &mut TestAppContext) {
        struct View {
            painted_red: Rc<Cell<bool>>,
            width: Rc<Cell<Pixels>>,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_red = self.painted_red.clone();
                let width = self.width.clone();
                let hover_transitions = self.hover_transitions.clone();
                div()
                    .id("target")
                    .size(px(20.))
                    .hover(|style| style.w(px(30.)).text_color(crate::red()))
                    .on_hover(move |hovered, _, _| hover_transitions.borrow_mut().push(*hovered))
                    .child(
                        canvas(
                            move |bounds, _, _| width.set(bounds.size.width),
                            move |_, _, window, _| {
                                painted_red.set(window.text_style().color == crate::red())
                            },
                        )
                        .size_full(),
                    )
            }
        }

        let painted_red = Rc::new(Cell::new(false));
        let width = Rc::new(Cell::new(px(0.)));
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let (view, mut cx) = cx.add_window_view(|_, _| View {
            painted_red: painted_red.clone(),
            width: width.clone(),
            hover_transitions: hover_transitions.clone(),
        });
        let cx = &mut cx;
        let position = point(px(10.), px(10.));

        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.run_frame();
        assert!(painted_red.get());
        assert_eq!(width.get(), px(30.));

        cx.simulate_event(MouseExitEvent {
            position,
            ..Default::default()
        });
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert_eq!(*hover_transitions.borrow(), [true, false]);
        assert!(!painted_red.get());
        assert_eq!(width.get(), px(20.));

        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.run_frame();
        assert_eq!(*hover_transitions.borrow(), [true, false, true]);
        assert!(painted_red.get());
        assert_eq!(width.get(), px(30.));
    }

    #[gpui::test]
    fn hover_styles_end_after_key_press(cx: &mut TestAppContext) {
        struct View {
            element_width: Rc<Cell<Pixels>>,
            group_width: Rc<Cell<Pixels>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let element_width = self.element_width.clone();
                let group_width = self.group_width.clone();
                let hovered = |style: StyleRefinement| style.w(px(30.)).bg(crate::red());
                div()
                    .group("list")
                    .child(
                        div().id("element").size(px(20.)).hover(hovered).child(
                            canvas(
                                move |bounds, _, _| element_width.set(bounds.size.width),
                                |_, _, _, _| {},
                            )
                            .size_full(),
                        ),
                    )
                    .child(
                        div()
                            .id("group-member")
                            .size(px(20.))
                            .group_hover("list", hovered)
                            .child(
                                canvas(
                                    move |bounds, _, _| group_width.set(bounds.size.width),
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                    )
            }
        }

        let element_width = Rc::new(Cell::new(px(0.)));
        let group_width = Rc::new(Cell::new(px(0.)));
        let (_, mut cx) = cx.add_window_view(|_, _| View {
            element_width: element_width.clone(),
            group_width: group_width.clone(),
        });
        let cx = &mut cx;
        // The number of red backgrounds and the widths set during layout.
        let hover_styles = |cx: &mut VisualTestContext| {
            let backgrounds = cx.update(|window, _| {
                let quads = window.painted_quads();
                quads
                    .iter()
                    .filter(|quad| quad.background == crate::red().into())
                    .count()
            });
            (backgrounds, element_width.get(), group_width.get())
        };

        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.run_frame();
        assert_eq!(hover_styles(cx), (2, px(30.), px(30.)));

        cx.simulate_keystrokes("a");
        assert_eq!(hover_styles(cx), (0, px(20.), px(20.)));

        cx.simulate_mouse_move(point(px(11.), px(10.)), None, Modifiers::none());
        cx.run_frame();
        assert_eq!(hover_styles(cx), (2, px(30.), px(30.)));
    }

    #[gpui::test]
    fn hover_ends_when_a_file_drag_leaves_the_window(cx: &mut TestAppContext) {
        struct View {
            painted_red: Rc<Cell<bool>>,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted_red = self.painted_red.clone();
                let hover_transitions = self.hover_transitions.clone();
                div()
                    .id("target")
                    .size(px(20.))
                    .hover(|style| style.text_color(crate::red()))
                    .on_hover(move |hovered, _, _| hover_transitions.borrow_mut().push(*hovered))
                    .child(canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            painted_red.set(window.text_style().color == crate::red())
                        },
                    ))
            }
        }

        let painted_red = Rc::new(Cell::new(false));
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| View {
            painted_red: painted_red.clone(),
            hover_transitions: hover_transitions.clone(),
        });
        let cx = &mut cx;
        let position = point(px(10.), px(10.));
        let entered = || FileDropEvent::Entered {
            position,
            paths: Default::default(),
        };

        cx.simulate_event(entered());
        // The test window opens with the pointer at its origin.
        hover_transitions.borrow_mut().clear();
        cx.simulate_event(FileDropEvent::Exited);
        assert!(!painted_red.get());
        assert!(hover_transitions.borrow().is_empty());

        // Исходное окно получает завершение переноса и за своими пределами.
        cx.simulate_event(FileDropEvent::Ended);
        assert!(!painted_red.get());
        assert!(hover_transitions.borrow().is_empty());

        // macOS also reports an exit after a drop, which leaves the pointer in the window.
        cx.simulate_event(entered());
        cx.simulate_event(FileDropEvent::Submit { position });
        cx.simulate_event(FileDropEvent::Exited);
        cx.simulate_event(FileDropEvent::Ended);
        assert!(painted_red.get());
        assert_eq!(*hover_transitions.borrow(), [true]);
    }

    #[gpui::test]
    fn default_hover_listener_ends_after_key_press(cx: &mut TestAppContext) {
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let hover_transitions = hover_transitions.clone();
            move |_, _| HoverListenerLayoutTestView {
                target_left: px(0.),
                hover_transitions,
            }
        });
        let any_window = AnyWindowHandle::from(window);

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx);
            window.dispatch_mouse_move(point(px(10.), px(10.)), cx);
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        key_down(cx, any_window, "a");
        cx.update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true, false]);
    }

    #[gpui::test]
    fn hover_listener_ends_when_the_next_element_stops_propagation(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<bool>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let hover_transitions = self.0.clone();
                div()
                    .flex()
                    .child(
                        div()
                            .id("first")
                            .size(px(20.))
                            .on_hover(move |is_hovered, _, _| {
                                hover_transitions.borrow_mut().push(*is_hovered)
                            }),
                    )
                    .child(
                        div()
                            .size(px(20.))
                            .on_mouse_move(|_, _, cx| cx.stop_propagation()),
                    )
            }
        }

        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| View(hover_transitions.clone()));
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        assert_eq!(*hover_transitions.borrow(), [true]);
        cx.simulate_mouse_move(point(px(30.), px(10.)), None, Modifiers::none());
        assert_eq!(*hover_transitions.borrow(), [true, false]);
    }

    #[gpui::test]
    fn hover_listener_starts_when_a_child_stops_propagation(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<(&'static str, bool)>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name| {
                    let transitions = self.0.clone();
                    move |is_hovered: &bool, _: &mut Window, _: &mut App| {
                        transitions.borrow_mut().push((name, *is_hovered))
                    }
                };
                div()
                    .flex()
                    .child(
                        div().id("card").on_hover(record("card")).child(
                            div()
                                .size(px(20.))
                                .on_mouse_move(|_, _, cx| cx.stop_propagation()),
                        ),
                    )
                    .child(div().id("next").size(px(20.)).on_hover(record("next")))
            }
        }

        let transitions = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| View(transitions.clone()));
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        assert_eq!(transitions.take(), [("card", true)]);
        cx.simulate_mouse_move(point(px(11.), px(10.)), None, Modifiers::none());
        assert_eq!(transitions.take(), []);
        cx.simulate_mouse_move(point(px(30.), px(10.)), None, Modifiers::none());
        assert_eq!(transitions.take(), [("card", false), ("next", true)]);
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        assert_eq!(transitions.take(), [("next", false), ("card", true)]);
    }

    #[gpui::test]
    fn hover_listener_does_not_stop_the_mouse_move(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<&'static str>>>);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = || {
                    let events = self.0.clone();
                    move |event| events.borrow_mut().push(event)
                };
                let (parent, scrollbar, next) = (record(), record(), record());
                div()
                    .flex()
                    .on_mouse_move(move |_, _, _| parent("move"))
                    .child(div().id("scrollbar").size(px(20.)).on_hover(
                        move |is_hovered, _, cx| {
                            scrollbar(if *is_hovered { "start" } else { "end" });
                            cx.stop_propagation();
                        },
                    ))
                    .child(
                        div()
                            .id("next")
                            .size(px(20.))
                            .on_hover(move |_, _, _| next("next")),
                    )
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, ref mut cx) = cx.add_window_view(|_, _| View(events.clone()));
        cx.simulate_mouse_move(point(px(50.), px(10.)), None, Modifiers::none());
        events.take();
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        assert_eq!(events.take(), ["start", "move"]);
        cx.simulate_mouse_move(point(px(30.), px(10.)), None, Modifiers::none());
        assert_eq!(events.take(), ["end", "next", "move"]);
    }

    #[gpui::test]
    fn hover_listener_is_not_hovered_by_a_tap(cx: &mut TestAppContext) {
        struct View {
            mode: HoverListenerMode,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let hover_transitions = self.hover_transitions.clone();
                div().size_full().child(
                    div()
                        .id("target")
                        .ml(px(20.))
                        .size(px(20.))
                        .on_click(|_, _, _| {})
                        .hover_listener_mode(self.mode)
                        .on_hover(move |hovered, _, _| {
                            hover_transitions.borrow_mut().push(*hovered)
                        }),
                )
            }
        }

        for mode in [
            HoverListenerMode::InputModalityAware,
            HoverListenerMode::InputModalityIndependent,
        ] {
            let hover_transitions = Rc::new(RefCell::new(Vec::new()));
            let (_, mut cx) = cx.add_window_view(|_, _| View {
                mode,
                hover_transitions: hover_transitions.clone(),
            });
            let cx = &mut cx;
            let position = point(px(30.), px(10.));
            let tap = |cx: &mut VisualTestContext| {
                for phase in [TouchPhase::Started, TouchPhase::Ended] {
                    cx.simulate_event(TouchEvent {
                        id: TouchId(1),
                        phase,
                        position,
                        predicted_position: None,
                        force: None,
                        timestamp: None,
                    });
                }
            };

            tap(cx);
            assert_eq!(*hover_transitions.borrow(), [false; 0], "{mode:?}");

            cx.simulate_mouse_move(position, None, Modifiers::none());
            assert_eq!(*hover_transitions.borrow(), [true], "{mode:?}");

            tap(cx);
            assert_eq!(*hover_transitions.borrow(), [true, false], "{mode:?}");
        }
    }

    struct HoverListenerModeLayoutTestView {
        target_left: Pixels,
        hover_transitions: Rc<RefCell<Vec<bool>>>,
    }

    impl Render for HoverListenerModeLayoutTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let hover_transitions = self.hover_transitions.clone();
            div().relative().size_full().child(
                div()
                    .id("hover-target")
                    .absolute()
                    .left(self.target_left)
                    .top_0()
                    .size(px(20.))
                    .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
                    .on_hover(move |is_hovered, _, _| {
                        hover_transitions.borrow_mut().push(*is_hovered);
                    }),
            )
        }
    }

    #[gpui::test]
    fn input_modality_independent_hover_listener_updates_after_key_press(cx: &mut TestAppContext) {
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let hover_transitions = hover_transitions.clone();
            move |_, _| HoverListenerModeLayoutTestView {
                target_left: px(40.),
                hover_transitions,
            }
        });
        let any_window = AnyWindowHandle::from(window);
        let pointer_position = point(px(10.), px(10.));

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx);
            window.dispatch_mouse_move(pointer_position, cx);
        })
        .unwrap();
        assert!(hover_transitions.borrow().is_empty());

        key_down(cx, any_window, "a");
        window
            .update(cx, |view, _, cx| {
                view.target_left = px(0.);
                cx.notify();
            })
            .unwrap();
        cx.update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        key_down(cx, any_window, "b");
        cx.update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_mouse_move(point(px(30.), px(10.)), cx);
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true, false]);

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_mouse_move(pointer_position, cx);
            window.dispatch_event(
                MouseExitEvent {
                    position: pointer_position,
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true, false, true, false]);
    }

    #[gpui::test]
    fn touch_gestures_do_not_leave_hover_listeners_hovered(cx: &mut TestAppContext) {
        // Away from the origin, where the simulated mouse starts.
        const ON_TARGET: Point<Pixels> = point(px(50.), px(10.));

        fn check<V: Render>(
            cx: &mut TestAppContext,
            hover_transitions: Rc<RefCell<Vec<bool>>>,
            touch_path: &[Point<Pixels>],
            view: V,
        ) {
            let window = AnyWindowHandle::from(cx.add_window(|_, _| view));
            let started = touch_path
                .first()
                .map(|start| (TouchPhase::Started, *start));
            let moved = touch_path.iter().skip(1).map(|to| (TouchPhase::Moved, *to));
            let ended = touch_path.last().map(|end| (TouchPhase::Ended, *end));
            cx.update_window(window, |_, window, cx| {
                window.draw(cx);
                for (phase, position) in started.into_iter().chain(moved).chain(ended) {
                    window.dispatch_event(
                        TouchEvent {
                            id: TouchId(1),
                            phase,
                            position,
                            predicted_position: None,
                            force: None,
                            timestamp: None,
                        }
                        .to_platform_input(),
                        cx,
                    );
                }
                window.draw(cx);
            })
            .unwrap();
            cx.run_until_parked();
            assert_eq!(*hover_transitions.borrow(), [] as [bool; 0]);

            // Input from another device doesn't bring the touch back.
            cx.simulate_keystrokes(window, "a");
            cx.update_window(window, |_, window, cx| window.draw(cx))
                .unwrap();
            cx.run_until_parked();
            assert_eq!(*hover_transitions.borrow(), [] as [bool; 0]);

            // The mouse still hovers the element.
            cx.update_window(window, |_, window, cx| {
                window.dispatch_mouse_move(ON_TARGET, cx);
            })
            .unwrap();
            assert_eq!(*hover_transitions.borrow(), [true]);
        }

        let tap: &[_] = &[ON_TARGET];
        let pan: &[_] = &[ON_TARGET, point(px(50.), px(60.)), ON_TARGET];
        for touch_path in [tap, pan] {
            let hover_transitions = Rc::new(RefCell::new(Vec::new()));
            let view = HoverListenerLayoutTestView {
                target_left: px(40.),
                hover_transitions: hover_transitions.clone(),
            };
            check(cx, hover_transitions, touch_path, view);

            let hover_transitions = Rc::new(RefCell::new(Vec::new()));
            let view = HoverListenerModeLayoutTestView {
                target_left: px(40.),
                hover_transitions: hover_transitions.clone(),
            };
            check(cx, hover_transitions, touch_path, view);
        }
    }

    #[gpui::test]
    fn default_hover_listener_remains_hovered_during_stationary_mouse_press(
        cx: &mut TestAppContext,
    ) {
        let hover_transitions = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let hover_transitions = hover_transitions.clone();
            move |_, _| HoverListenerLayoutTestView {
                target_left: px(0.),
                hover_transitions,
            }
        });
        let any_window = AnyWindowHandle::from(window);
        let mouse_position = point(px(10.), px(10.));

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx);
            window.dispatch_mouse_move(mouse_position, cx);
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    position: mouse_position,
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx);
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    position: mouse_position,
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx);
        })
        .unwrap();
        assert_eq!(*hover_transitions.borrow(), [true]);
    }

    struct TestTooltipView;

    impl Render for TestTooltipView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(20.)).h(px(20.)).child("tooltip")
        }
    }

    type CapturedActiveTooltip = Rc<RefCell<Option<Weak<RefCell<Option<ActiveTooltip>>>>>>;

    struct TooltipCaptureElement {
        child: AnyElement,
        captured_active_tooltip: CapturedActiveTooltip,
    }

    impl Element for TooltipCaptureElement {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            window: &mut Window,
            cx: &mut App,
        ) -> (LayoutId, Self::RequestLayoutState) {
            (self.child.request_layout(window, cx), ())
        }

        fn prepaint(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            window: &mut Window,
            cx: &mut App,
        ) -> Self::PrepaintState {
            self.child.prepaint(window, cx);
        }

        fn paint(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            _prepaint: &mut Self::PrepaintState,
            window: &mut Window,
            cx: &mut App,
        ) {
            self.child.paint(window, cx);
            window.with_global_id("target".into(), |global_id, window| {
                window.with_element_state::<InteractiveElementState, _>(
                    global_id,
                    |state, _window| {
                        let state = state.unwrap();
                        *self.captured_active_tooltip.borrow_mut() =
                            state.active_tooltip.as_ref().map(Rc::downgrade);
                        ((), state)
                    },
                )
            });
        }
    }

    struct TooltipOwner {
        captured_active_tooltip: CapturedActiveTooltip,
        show_delay_override: Option<Duration>,
        target_top: Pixels,
        clip_height: Option<Pixels>,
        hoverable: bool,
    }

    impl Render for TooltipOwner {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            TooltipCaptureElement {
                child: div()
                    .size_full()
                    .when_some(self.clip_height, |parent, height| {
                        parent.h(height).overflow_hidden()
                    })
                    .child(
                        div()
                            .id("target")
                            .mt(self.target_top)
                            .w(px(50.))
                            .h(px(50.))
                            .map(|target| {
                                let build = |_: &mut Window, cx: &mut App| {
                                    cx.new(|_| TestTooltipView).into()
                                };
                                if self.hoverable {
                                    target.hoverable_tooltip(build)
                                } else {
                                    target.tooltip(build)
                                }
                            })
                            .when_some(self.show_delay_override, |this, delay| {
                                this.tooltip_show_delay(delay)
                            }),
                    )
                    .into_any_element(),
                captured_active_tooltip: self.captured_active_tooltip.clone(),
            }
        }
    }

    struct DebuggedTooltip;

    impl Render for DebuggedTooltip {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(20.))
                .h(px(20.))
                .debug_selector(|| "tooltip".into())
        }
    }

    struct TooltipUnderPointer {
        hidden: bool,
    }

    impl Render for TooltipUnderPointer {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div()
                    .id("target")
                    .w(px(50.))
                    .h(px(50.))
                    .tooltip(|_, cx| cx.new(|_| DebuggedTooltip).into())
                    .when(self.hidden, |target| target.invisible()),
            )
        }
    }

    #[gpui::test]
    fn tooltip_goes_away_when_the_pointer_leaves_the_window(cx: &mut TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| TooltipUnderPointer { hidden: false });
        let cx = &mut cx;
        let position = point(px(10.), px(10.));
        let exit = MouseExitEvent {
            position,
            ..Default::default()
        };

        for leave_before_shown in [true, false] {
            cx.simulate_mouse_move(position, None, Modifiers::default());
            if leave_before_shown {
                cx.simulate_event(exit.clone());
            }
            cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
            cx.run_until_parked_with_frame();
            if !leave_before_shown {
                assert!(cx.debug_bounds("tooltip").is_some());
                cx.simulate_event(exit.clone());
                cx.run_frame();
            }
            assert_eq!(cx.debug_bounds("tooltip"), None);
        }
    }

    #[gpui::test]
    fn long_press_tooltip_clears_after_hidden_owner_loses_touch(cx: &mut TestAppContext) {
        let (target, mut cx) = cx.add_window_view(|_, _| TooltipUnderPointer { hidden: false });
        let cx = &mut cx;
        let touch = |phase| TouchEvent {
            id: TouchId(1),
            phase,
            position: point(px(10.), px(10.)),
            predicted_position: None,
            force: None,
            timestamp: None,
        };
        let hide = |cx: &mut VisualTestContext, hidden| {
            target.update(cx, |target, cx| {
                target.hidden = hidden;
                cx.notify();
            });
            cx.run_until_parked();
        };
        for phase in [TouchPhase::Ended, TouchPhase::Cancelled] {
            cx.simulate_event(touch(TouchPhase::Started));
            cx.advance_clock(
                GestureTuning::default().long_press_duration + Duration::from_millis(1),
            );
            cx.run_until_parked_with_frame();
            assert!(cx.debug_bounds("tooltip").is_some());

            hide(cx, true);
            cx.simulate_event(touch(phase));
            assert_eq!(cx.debug_bounds("tooltip"), None);
            hide(cx, false);
            assert_eq!(cx.debug_bounds("tooltip"), None);
        }
    }

    #[gpui::test]
    fn long_press_release_leaves_a_new_mouse_tooltip_alone(cx: &mut TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| TooltipUnderPointer { hidden: false });
        let cx = &mut cx;
        let position = point(px(10.), px(10.));
        let press = |phase| crate::LongPressEvent {
            phase,
            start_position: position,
            position,
        };
        cx.simulate_event(press(TouchPhase::Started));
        cx.run_frame();
        assert!(cx.debug_bounds("tooltip").is_some());
        cx.simulate_event(MouseExitEvent {
            position,
            ..Default::default()
        });
        cx.run_frame();
        assert_eq!(cx.debug_bounds("tooltip"), None);
        cx.simulate_mouse_move(position, None, Modifiers::default());
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("tooltip").is_some());
        cx.simulate_event(press(TouchPhase::Ended));
        assert!(cx.debug_bounds("tooltip").is_some());
    }

    struct ScrollView(Option<AnyElement>);

    impl ScrollView {
        fn wrap(element: impl IntoElement, cx: &mut App) -> AnyElement {
            cx.new(|_| ScrollView(Some(element.into_any_element())))
                .into_any_element()
        }
    }

    impl Render for ScrollView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0.take().unwrap()
        }
    }

    #[gpui::test]
    fn scroll_to_bottom_leaves_a_visible_overflow_alone(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| crate::Empty);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let mut offset = |scrollable: fn(Stateful<Div>) -> Stateful<Div>| {
            let handle = ScrollHandle::new();
            handle.scroll_to_bottom();
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let strip = scrollable(div().id("strip").size_full())
                    .track_scroll(&handle)
                    .child(div().flex_none().size(px(300.)));
                ScrollView::wrap(strip, cx)
            });
            handle.offset()
        };
        assert_eq!(offset(|strip| strip.overflow_x_scroll()), Point::default());
        assert_eq!(
            offset(|strip| strip.overflow_hidden()),
            point(px(0.), px(-200.))
        );
    }

    #[derive(Default)]
    struct ScrollColumn {
        handle: ScrollHandle,
        origin: Point<Pixels>,
        height: Pixels,
        padding: Pixels,
        border: Pixels,
        gap: Pixels,
    }

    impl ScrollColumn {
        fn draw(&self, cx: &mut VisualTestContext, heights: &[Pixels]) {
            let rows = Rc::new(RefCell::new(Vec::new()));
            let viewport = size(px(100.), self.height);
            cx.draw(self.origin, viewport, |_, cx| {
                let column = div()
                    .id("rows")
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap(self.gap)
                    .py(self.padding)
                    .border(self.border)
                    .overflow_y_scroll()
                    .track_scroll(&self.handle)
                    .children(heights.iter().map(|&height| {
                        let rows = rows.clone();
                        canvas(
                            move |bounds, _, _| rows.borrow_mut().push(bounds),
                            |_, _, _, _| {},
                        )
                        .flex_none()
                        .h(height)
                        .w_full()
                    }));
                ScrollView::wrap(column, cx)
            });
            let handle = &self.handle;
            assert_eq!(handle.bounds(), Bounds::new(self.origin, viewport));
            assert_eq!(handle.children_count(), heights.len());
            assert_eq!(handle.bounds_for_item(heights.len()), None);
            let rows = rows.take();
            assert_eq!(rows.len(), heights.len());
            for (index, row) in rows.iter().enumerate() {
                let mut bounds = handle.bounds_for_item(index).unwrap();
                bounds.origin += handle.offset();
                assert_eq!(*row, bounds);
                assert_eq!(row.size.height, heights[index]);
            }
            let visible = |row: &Bounds<Pixels>| {
                row.size.height > px(0.)
                    && row.bottom() > self.origin.y + self.border
                    && row.top() < self.origin.y + self.height - self.border
            };
            if let Some(first) = rows.iter().position(visible) {
                let last = rows.iter().rposition(visible).unwrap();
                assert_eq!(
                    handle.logical_scroll_top(),
                    (first, rows[first].top() - self.origin.y)
                );
                assert_eq!(
                    handle.logical_scroll_bottom(),
                    (last, rows[last].bottom() - self.origin.y - self.height)
                );
            } else {
                assert_eq!(handle.logical_scroll_top(), (0, px(0.)));
                assert_eq!(handle.logical_scroll_bottom(), (0, px(0.)));
            }
        }
    }

    #[gpui::property_test]
    fn scroll_handle_matches_uniform_list(
        cx: &mut TestAppContext,
        #[strategy = 1..40usize] count: usize,
        #[strategy = 1..40u16] height: u16,
        #[strategy = 1..120u16] viewport: u16,
        target: proptest::sample::Index,
    ) {
        let cx = &mut cx.add_empty_window();
        let list = UniformListScrollHandle::new();
        let uniform = list.0.borrow().base_handle.clone();
        let column = ScrollColumn {
            height: px(f32::from(viewport)),
            ..Default::default()
        };
        let explicit = &column.handle;
        let row = px(f32::from(height));
        let rows = vec![row; count];
        let target = target.index(count);
        let draw = |cx: &mut VisualTestContext| {
            column.draw(cx, &rows);
            cx.draw(column.origin, size(px(100.), column.height), |_, cx| {
                let list = uniform_list("list", count, move |range, _, _| {
                    range.map(|_| div().h(row).w_full()).collect()
                })
                .track_scroll(&list)
                .size_full();
                ScrollView::wrap(list, cx)
            });
            assert_eq!(explicit.bounds(), uniform.bounds());
            assert_eq!(explicit.max_offset(), uniform.max_offset());
            assert_eq!(explicit.offset(), uniform.offset());
            assert_eq!(explicit.children_count(), uniform.children_count());
            for index in 0..=count {
                assert_eq!(
                    explicit.bounds_for_item(index),
                    uniform.bounds_for_item(index)
                );
            }
            assert_eq!(explicit.logical_scroll_top(), uniform.logical_scroll_top());
            assert_eq!(
                explicit.logical_scroll_bottom(),
                uniform.logical_scroll_bottom()
            );
        };
        draw(cx);
        for handle in [explicit, &uniform] {
            handle.scroll_to_top_of_item(target);
        }
        draw(cx);
        for handle in [explicit, &uniform] {
            handle.scroll_to_item(count - 1 - target);
        }
        draw(cx);
    }

    #[gpui::property_test]
    fn scroll_handle_tracks_variable_rows_across_layouts(
        cx: &mut TestAppContext,
        #[strategy = proptest::collection::vec(0..50u16, 1..20)] heights: Vec<u16>,
        #[strategy = 10..120u16] viewport: u16,
        #[strategy = 0..20u16] gap: u16,
        #[strategy = 0..5u16] padding: u16,
        #[strategy = 0..500u16] offset: u16,
    ) {
        let cx = &mut cx.add_empty_window();
        let heights = heights
            .into_iter()
            .map(|h| px(f32::from(h)))
            .collect::<Vec<_>>();
        let mut column = ScrollColumn {
            height: px(f32::from(viewport)),
            gap: px(f32::from(gap)),
            padding: px(f32::from(padding)),
            ..Default::default()
        };
        let content = heights.iter().copied().sum::<Pixels>()
            + column.gap * (heights.len() - 1) as f32
            + column.padding * 2.;
        let mut distance = px(f32::from(offset));
        column.handle.set_offset(point(px(0.), -distance));
        for height in [column.height, column.height * 2., column.height] {
            column.height = height;
            column.draw(cx, &heights);
            let max = (content - height).max(px(0.));
            distance = distance.min(max);
            assert_eq!(column.handle.max_offset().y, max);
            assert_eq!(column.handle.offset().y, -distance);
            column.origin = point(px(7.), px(31.));
        }
    }

    #[gpui::test]
    fn scroll_handle_skips_rows_outside_the_viewport(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            origin: point(px(7.), px(31.)),
            height: px(20.),
            ..Default::default()
        };
        let handle = &column.handle;
        handle.set_offset(point(px(0.), px(-10.)));
        column.draw(cx, &[px(10.), px(0.), px(20.), px(0.), px(30.)]);
        assert_eq!(handle.logical_scroll_top(), (2, px(0.)));
        assert_eq!(handle.logical_scroll_bottom(), (2, px(0.)));
        column.draw(cx, &[]);
        assert_eq!(handle.offset().y, px(0.));
        column.draw(cx, &[px(0.), px(0.)]);
        let column = ScrollColumn {
            gap: px(20.),
            ..column
        };
        column.handle.set_offset(point(px(0.), px(-10.)));
        column.draw(cx, &[px(10.), px(10.)]);
    }

    #[gpui::test]
    fn scroll_handle_skips_columns_outside_the_viewport(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        for (x, first, last) in [(-70., 1, 3), (-80., 2, 3), (-160., 4, 5)] {
            handle.set_offset(point(px(x), px(0.)));
            cx.draw(point(px(17.), px(9.)), size(px(88.), px(48.)), |_, cx| {
                let strip = div()
                    .id("strip")
                    .size_full()
                    .flex()
                    .border(px(4.))
                    .border_color(crate::red())
                    .overflow_x_scroll()
                    .track_scroll(&handle)
                    .children((0..6).map(|_| div().flex_none().size(px(40.))));
                ScrollView::wrap(strip, cx)
            });
            assert_eq!(handle.offset(), point(px(x), px(0.)));
            assert_eq!((handle.top_item(), handle.bottom_item()), (first, last));
            assert_eq!(handle.logical_scroll_top(), (first, px(4.)));
            assert_eq!(handle.logical_scroll_bottom(), (last, px(-4.)));
        }
    }

    #[gpui::test]
    fn scroll_handle_checks_both_axes_when_scrolled_diagonally(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        handle.set_offset(point(px(-40.), px(-20.)));
        cx.draw(Point::default(), size(px(40.), px(40.)), |_, cx| {
            let grid = div()
                .id("grid")
                .size_full()
                .overflow_scroll()
                .track_scroll(&handle)
                .children((0..9).map(|i| {
                    div()
                        .absolute()
                        .left(px((i % 3) as f32 * 40.))
                        .top(px((i / 3) as f32 * 40.))
                        .size(px(40.))
                }));
            ScrollView::wrap(grid, cx)
        });
        assert_eq!(handle.offset(), point(px(-40.), px(-20.)));
        assert_eq!(handle.logical_scroll_top(), (1, px(-20.)));
        assert_eq!(handle.logical_scroll_bottom(), (4, px(20.)));
    }

    #[gpui::test]
    fn scroll_handle_ignores_collapsed_rows_inside_gaps(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            height: px(23.),
            padding: px(2.),
            border: px(1.),
            gap: px(4.),
            ..Default::default()
        };
        let rows = [px(0.), px(10.), px(0.), px(20.), px(0.)];
        column.draw(cx, &rows);
        assert_eq!(column.handle.logical_scroll_top(), (1, px(7.)));
        assert_eq!(column.handle.logical_scroll_bottom(), (1, px(-6.)));
        column.handle.scroll_to_bottom();
        column.draw(cx, &rows);
    }

    #[gpui::test]
    fn scrolling_to_an_item_keeps_it_inside_the_border(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            height: px(100.),
            border: px(10.),
            ..Default::default()
        };
        let handle = &column.handle;
        let rows = [px(40.); 5];
        column.draw(cx, &rows);

        handle.scroll_to_item(4);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-120.));

        handle.scroll_to_item(1);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-40.));
        assert_eq!((handle.top_item(), handle.bottom_item()), (1, 2));

        handle.scroll_to_top_of_item(2);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-80.));
        assert_eq!(handle.top_item(), 2);

        let strip = ScrollHandle::new();
        for (item, offset) in [(4, px(-120.)), (1, px(-40.))] {
            strip.scroll_to_item(item);
            cx.draw(Point::default(), size(px(100.), px(40.)), |_, cx| {
                let items = div()
                    .id("strip")
                    .size_full()
                    .flex()
                    .border(px(10.))
                    .overflow_x_scroll()
                    .track_scroll(&strip)
                    .children((0..5).map(|_| div().flex_none().w(px(40.))));
                ScrollView::wrap(items, cx)
            });
            assert_eq!(strip.offset().x, offset);
        }
    }

    #[gpui::test]
    fn scrolling_reaches_the_margin_after_the_last_child(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
            let column = div()
                .id("column")
                .size_full()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(div().flex_none().h(px(80.)))
                .child(div().flex_none().h(px(40.)).mb(px(30.)));
            ScrollView::wrap(column, cx)
        });
        assert_eq!(handle.max_offset().y, px(50.));
    }

    #[gpui::test]
    fn scroll_to_item_scrolls_a_hidden_overflow(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        handle.scroll_to_item(4);
        cx.draw(Point::default(), size(px(100.), px(40.)), |_, cx| {
            let strip = div()
                .id("strip")
                .size_full()
                .flex()
                .overflow_hidden()
                .track_scroll(&handle)
                .children((0..5).map(|_| div().flex_none().w(px(40.))));
            ScrollView::wrap(strip, cx)
        });
        assert_eq!(handle.offset().x, px(-100.));
        assert_eq!((handle.top_item(), handle.bottom_item()), (2, 4));
    }

    #[gpui::test]
    fn scroll_handle_reveals_or_aligns_and_clamps_after_removal(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            height: px(40.),
            ..Default::default()
        };
        let handle = &column.handle;
        let rows = [px(10.), px(30.), px(20.), px(45.), px(25.)];
        handle.scroll_to_item(2);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-20.));
        handle.scroll_to_item(2);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-20.));
        handle.scroll_to_top_of_item(2);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-40.));
        handle.scroll_to_item(1);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-10.));
        handle.scroll_to_bottom();
        column.draw(cx, &rows[..4]);
        assert_eq!(handle.offset().y, px(-65.));
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-65.));
        column.draw(cx, &rows[..3]);
        assert_eq!(handle.offset().y, px(-20.));
    }

    #[gpui::test]
    fn scrolling_to_an_item_keeps_it_clear_of_the_scrollbars(cx: &mut TestAppContext) {
        struct Items {
            handle: ScrollHandle,
            in_column: bool,
            overflow: Point<Overflow>,
            scrollbar_width: f32,
        }

        impl Render for Items {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let in_column = self.in_column;
                let overflow = self.overflow;
                div()
                    .id("items")
                    .flex()
                    .when(in_column, |items| items.flex_col())
                    .size(px(100.))
                    .when(overflow.x == Overflow::Scroll, |items| {
                        items.overflow_x_scroll()
                    })
                    .when(overflow.x == Overflow::Hidden, |items| {
                        items.overflow_x_hidden()
                    })
                    .when(overflow.y == Overflow::Scroll, |items| {
                        items.overflow_y_scroll()
                    })
                    .when(overflow.y == Overflow::Hidden, |items| {
                        items.overflow_y_hidden()
                    })
                    .scrollbar_width(px(self.scrollbar_width))
                    .track_scroll(&self.handle)
                    .children((0..10).map(|_| {
                        let (width, height) = if in_column { (300., 40.) } else { (40., 300.) };
                        div().flex_none().w(px(width)).h(px(height))
                    }))
            }
        }

        for (in_column, overflow, scrollbar_width, expected_along, expected_across) in [
            (
                true,
                point(Overflow::Scroll, Overflow::Scroll),
                10.,
                px(-110.),
                px(0.),
            ),
            (
                false,
                point(Overflow::Scroll, Overflow::Scroll),
                10.,
                px(-110.),
                px(0.),
            ),
            (
                false,
                point(Overflow::Hidden, Overflow::Scroll),
                10.,
                px(-110.),
                px(0.),
            ),
            (
                true,
                point(Overflow::Scroll, Overflow::Hidden),
                10.,
                px(-110.),
                px(0.),
            ),
            (
                true,
                point(Overflow::Scroll, Overflow::Scroll),
                0.,
                px(-100.),
                px(0.),
            ),
            (
                true,
                point(Overflow::Visible, Overflow::Scroll),
                10.,
                px(-100.),
                px(0.),
            ),
            (
                false,
                point(Overflow::Scroll, Overflow::Visible),
                10.,
                px(-100.),
                px(0.),
            ),
        ] {
            let handle = ScrollHandle::new();
            handle.scroll_to_item(4);
            cx.add_window_view(|_, _| Items {
                handle: handle.clone(),
                in_column,
                overflow,
                scrollbar_width,
            });
            // The item ends at 200px, and a 10px scrollbar leaves 90px to show it in.
            let offset = handle.offset();
            let (along, across) = if in_column {
                (offset.y, offset.x)
            } else {
                (offset.x, offset.y)
            };
            assert_eq!(
                (along, across),
                (expected_along, expected_across),
                "overflow {overflow:?}, scrollbar width {scrollbar_width}"
            );
        }
    }

    #[gpui::test]
    fn scroll_anchor_aligns_nested_target_without_drift(cx: &mut TestAppContext) {
        struct Nested {
            outer: ScrollHandle,
            inner: ScrollHandle,
            anchor: ScrollAnchor,
            target: Rc<Cell<Pixels>>,
        }

        impl Render for Nested {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let target = self.target.clone();
                let target = div()
                    .id("target")
                    .anchor_scroll(Some(self.anchor.clone()))
                    .child(
                        canvas(
                            move |bounds, _, _| target.set(bounds.top()),
                            |_, _, _, _| {},
                        )
                        .h(px(10.)),
                    );
                div()
                    .id("outer")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.outer)
                    .child(div().h(px(50.)))
                    .child(
                        div()
                            .id("inner")
                            .h(px(60.))
                            .overflow_y_scroll()
                            .track_scroll(&self.inner)
                            .child(div().h(px(80.)))
                            .child(div().pt(px(15.)).child(target))
                            .child(div().h(px(100.))),
                    )
                    .child(div().h(px(100.)))
            }
        }

        let outer = ScrollHandle::new();
        let inner = ScrollHandle::new();
        let anchor = ScrollAnchor::for_handle(inner.clone());
        let target = Rc::new(Cell::new(px(0.)));
        inner.set_offset(point(px(0.), px(-20.4)));
        let (_, mut cx) = cx.add_window_view(|_, _| Nested {
            outer: outer.clone(),
            inner: inner.clone(),
            anchor: anchor.clone(),
            target: target.clone(),
        });
        cx.simulate_scale_factor_change(1.);
        let platform = cx.platform_window();
        for offset in [-25.4, -25.4, 0.] {
            outer.set_offset(point(px(0.), px(offset)));
            cx.update(|window, cx| {
                window.draw(cx);
                anchor.scroll_to(window, cx);
            });
            platform.simulate_frame_request(Default::default());
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx));
            assert_eq!(inner.bounds().top(), px(50. + offset.round()));
            assert_eq!(inner.offset().y, px(-95.));
            assert_eq!(target.get(), inner.bounds().top());
        }
    }

    #[gpui::test]
    fn set_offset_replaces_a_pending_scroll_to_bottom(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();

        handle.scroll_to_bottom();
        handle.set_offset(point(px(0.), px(-10.)));
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
            let list = div()
                .id("list")
                .size(px(100.))
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(div().h(px(300.)));
            ScrollView::wrap(list, cx)
        });

        assert_eq!(handle.offset().y, px(-10.));
    }

    #[gpui::test]
    fn set_offset_replaces_a_pending_scroll_to_item(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        let mut draw = |rows: usize| {
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let list = div()
                    .id("list")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .children((0..rows).map(|_| div().h(px(50.))));
                ScrollView::wrap(list, cx)
            });
        };
        draw(10);

        for request in [
            ScrollHandle::scroll_to_item,
            ScrollHandle::scroll_to_top_of_item,
        ] {
            request(&handle, 7);
            handle.set_offset(point(px(0.), px(-10.)));
            draw(10);
            assert_eq!(handle.offset().y, px(-10.));

            // The requested row does not exist yet.
            request(&handle, 11);
            handle.set_offset(point(px(0.), px(-20.)));
            draw(10);
            draw(12);
            assert_eq!(handle.offset().y, px(-20.));
        }
    }

    #[gpui::test]
    fn scroll_anchor_stops_inside_the_border(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        let anchor = ScrollAnchor::for_handle(handle.clone());
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let list = div()
                    .id("list")
                    .size(px(100.))
                    .border(px(10.))
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(div().h(px(50.)))
                    .child(
                        div()
                            .id("target")
                            .h(px(10.))
                            .anchor_scroll(Some(anchor.clone())),
                    )
                    .child(div().h(px(200.)));
                ScrollView::wrap(list, cx)
            });
        };

        draw(cx);
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        cx.platform_window()
            .simulate_frame_request(Default::default());
        cx.run_until_parked_with_frame();

        assert_eq!(handle.offset().y, px(-50.));
    }

    #[gpui::test]
    fn scroll_handle_aligns_oversized_child_to_top_left(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        let handle = ScrollHandle::new();
        let origin = point(px(7.), px(11.));
        handle.scroll_to_item(0);
        cx.draw(origin, size(px(80.), px(80.)), |_, cx| {
            let child = canvas(
                move |bounds, _, _| {
                    assert_eq!(bounds, Bounds::new(origin, size(px(200.), px(200.))))
                },
                |_, _, _, _| {},
            )
            .size(px(200.));
            let viewport = div()
                .id("viewport")
                .size_full()
                .overflow_scroll()
                .track_scroll(&handle)
                .pl(px(25.))
                .pt(px(35.))
                .child(child);
            ScrollView::wrap(viewport, cx)
        });
        assert_eq!(handle.offset(), point(px(-25.), px(-35.)));
    }

    #[test]
    fn long_press_shows_tooltip_until_touch_ends() {
        let (mut test_app, any_window, captured_active_tooltip) = create_tooltip_owner_test(None);
        let active_tooltip = captured_active_tooltip
            .borrow()
            .clone()
            .unwrap()
            .upgrade()
            .unwrap();
        let touch_id = TouchId(1);
        let touch_position = point(px(49.), px(10.));

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    TouchEvent {
                        id: touch_id,
                        phase: TouchPhase::Started,
                        position: touch_position,
                        predicted_position: None,
                        force: None,
                        timestamp: None,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();
        test_app
            .advance_clock(GestureTuning::default().long_press_duration + Duration::from_millis(1));
        test_app.run_until_parked();

        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        let moved_position = point(px(55.), px(10.));
        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    TouchEvent {
                        id: touch_id,
                        phase: TouchPhase::Moved,
                        position: moved_position,
                        predicted_position: None,
                        force: None,
                        timestamp: None,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.draw(cx);
            })
            .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    TouchEvent {
                        id: touch_id,
                        phase: TouchPhase::Ended,
                        position: moved_position,
                        predicted_position: None,
                        force: None,
                        timestamp: None,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

        assert!(active_tooltip.borrow().is_none());
    }

    fn setup_tooltip_owner_test(
        show_delay_override: Option<Duration>,
    ) -> (
        TestAppContext,
        crate::AnyWindowHandle,
        CapturedActiveTooltip,
    ) {
        let (mut test_app, any_window, captured_active_tooltip) =
            create_tooltip_owner_test(show_delay_override);

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(10.), px(10.)),
                        modifiers: Default::default(),
                        pressed_button: None,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

        test_app
            .update_window(any_window, |_, window, cx| {
                window.draw(cx);
            })
            .unwrap();

        (test_app, any_window, captured_active_tooltip)
    }

    fn create_tooltip_owner_test(
        show_delay_override: Option<Duration>,
    ) -> (
        TestAppContext,
        crate::AnyWindowHandle,
        CapturedActiveTooltip,
    ) {
        let mut test_app = TestAppContext::single();
        let captured_active_tooltip: CapturedActiveTooltip = Rc::new(RefCell::new(None));
        let window = test_app.add_window({
            let captured_active_tooltip = captured_active_tooltip.clone();
            move |_, _| TooltipOwner {
                captured_active_tooltip,
                show_delay_override,
                target_top: px(0.),
                clip_height: None,
                hoverable: false,
            }
        });
        let any_window = window.into();

        test_app
            .update_window(any_window, |_, window, cx| {
                window.draw(cx);
            })
            .unwrap();

        (test_app, any_window, captured_active_tooltip)
    }

    #[test]
    fn tooltip_waiting_for_show_is_released_when_its_owner_disappears() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app
            .update_window(any_window, |_, window, _| {
                window.remove_window();
            })
            .unwrap();
        test_app.run_until_parked();
        drop(active_tooltip);

        assert!(weak_active_tooltip.upgrade().is_none());
    }

    #[test]
    fn tooltip_respects_custom_show_delay() {
        let extra_delay = Duration::from_secs(1);
        let show_delay_override = DEFAULT_TOOLTIP_SHOW_DELAY + extra_delay;
        let (test_app, _any_window, captured_active_tooltip) =
            setup_tooltip_owner_test(Some(show_delay_override));

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();

        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();

        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app.advance_clock(extra_delay);
        test_app.run_until_parked();

        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));
    }

    #[test]
    fn tooltip_is_released_when_its_owner_disappears() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();

        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();

        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        test_app
            .update_window(any_window, |_, window, _| {
                window.remove_window();
            })
            .unwrap();
        test_app.run_until_parked();
        drop(active_tooltip);

        assert!(weak_active_tooltip.upgrade().is_none());
    }

    #[test]
    fn tooltip_waiting_for_show_is_cancelled_by_scroll() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    ScrollEvent {
                        position: point(px(10.), px(10.)),
                        delta: ScrollDelta::Lines(point(0., -1.)),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

        assert!(active_tooltip.borrow().is_none());

        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();

        assert!(active_tooltip.borrow().is_none());
    }

    #[test]
    fn tooltip_stays_while_fingers_rest_on_the_touchpad() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);
        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();
        let scroll = |test_app: &mut TestAppContext, touch_phase, distance| {
            let event = ScrollEvent {
                position: point(px(10.), px(10.)),
                delta: ScrollDelta::Pixels(point(px(0.), distance)),
                touch_phase,
                ..Default::default()
            };
            test_app
                .update_window(any_window, |_, window, cx| {
                    window.dispatch_event(event.to_platform_input(), cx);
                })
                .unwrap();
        };

        scroll(&mut test_app, TouchPhase::Started, px(0.));
        scroll(&mut test_app, TouchPhase::Ended, px(0.));
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();
        scroll(&mut test_app, TouchPhase::Started, px(0.));
        scroll(&mut test_app, TouchPhase::Cancelled, px(0.));
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        scroll(&mut test_app, TouchPhase::Moved, px(-10.));
        assert!(active_tooltip.borrow().is_none());
    }

    #[test]
    fn tooltip_waiting_for_show_is_cancelled_by_mouse_press() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    MouseDownEvent {
                        position: point(px(10.), px(10.)),
                        button: MouseButton::Left,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseUpEvent {
                        position: point(px(10.), px(10.)),
                        button: MouseButton::Left,
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();
        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();

        assert!(active_tooltip.borrow().is_none());
    }

    #[test]
    fn tooltip_hides_when_parent_clips_the_pointer() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);
        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();

        let active_tooltip = captured_active_tooltip
            .borrow()
            .as_ref()
            .unwrap()
            .upgrade()
            .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        test_app
            .update_window(any_window, |root_view, window, cx| {
                root_view
                    .downcast::<TooltipOwner>()
                    .unwrap()
                    .update(cx, |owner, _| owner.clip_height = Some(px(5.)));
                window.draw(cx);
            })
            .unwrap();
        assert!(active_tooltip.borrow().is_none());
    }

    #[gpui::test]
    fn tooltip_is_not_shown_over_an_element_that_covers_its_target(cx: &mut TestAppContext) {
        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(10.)).debug_selector(|| "tooltip".into())
            }
        }

        struct View {
            menu_open: bool,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .id("target")
                            .size(px(50.))
                            .tooltip(|_, cx| cx.new(|_| Tooltip).into()),
                    )
                    .when(self.menu_open, |this| {
                        this.child(crate::deferred(
                            div().absolute().top_0().size(px(100.)).occlude(),
                        ))
                    })
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, _| View { menu_open: false });
        let cx = &mut cx;
        let set_menu_open = |cx: &mut VisualTestContext, menu_open| {
            view.update(cx, |view, cx| {
                view.menu_open = menu_open;
                cx.notify();
            });
            cx.run_until_parked();
        };
        let wait = |cx: &mut VisualTestContext| {
            cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
            cx.run_until_parked();
        };

        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        wait(cx);
        cx.run_frame();
        assert!(cx.debug_bounds("tooltip").is_some());
        set_menu_open(cx, true);
        cx.run_frame();
        assert!(cx.debug_bounds("tooltip").is_none(), "kept over the menu");

        set_menu_open(cx, false);
        cx.simulate_mouse_move(point(px(12.), px(10.)), None, Modifiers::none());
        set_menu_open(cx, true);
        wait(cx);
        assert!(cx.debug_bounds("tooltip").is_none(), "shown over the menu");
    }

    #[gpui::test]
    fn pending_tooltip_describes_the_element_when_it_is_shown(cx: &mut TestAppContext) {
        struct Tooltip(&'static str);

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let text = self.0;
                div().size(px(10.)).debug_selector(move || text.into())
            }
        }

        struct Player {
            action: &'static str,
        }

        impl Render for Player {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let action = self.action;
                div()
                    .id("toggle")
                    .size(px(50.))
                    .tooltip(move |_, cx| cx.new(|_| Tooltip(action)).into())
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, _| Player { action: "play" });
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY / 2);
        view.update(cx, |view, cx| {
            view.action = "pause";
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY / 2);
        cx.run_until_parked_with_frame();

        assert!(cx.debug_bounds("play").is_none());
        assert!(cx.debug_bounds("pause").is_some());
    }

    #[test]
    fn pending_hoverable_tooltip_does_not_show_after_target_moves() {
        let (mut test_app, any_window, captured_active_tooltip) = create_tooltip_owner_test(None);
        test_app
            .update_window(any_window, |root_view, window, cx| {
                root_view
                    .downcast::<TooltipOwner>()
                    .unwrap()
                    .update(cx, |owner, _| owner.hoverable = true);
                window.draw(cx);
                window.dispatch_mouse_move(point(px(10.), px(10.)), cx);
            })
            .unwrap();
        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        test_app
            .update_window(any_window, |root_view, window, cx| {
                root_view
                    .downcast::<TooltipOwner>()
                    .unwrap()
                    .update(cx, |owner, _| owner.target_top = px(100.));
                window.draw(cx);
            })
            .unwrap();
        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();
        test_app
            .update_window(any_window, |_, window, cx| window.draw(cx))
            .unwrap();
        assert!(active_tooltip.borrow().is_none());
    }

    #[test]
    fn tooltip_hides_after_mouse_leaves_origin() {
        let (mut test_app, any_window, captured_active_tooltip) = setup_tooltip_owner_test(None);

        let weak_active_tooltip = captured_active_tooltip.borrow().clone().unwrap();
        let active_tooltip = weak_active_tooltip.upgrade().unwrap();

        test_app.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        test_app.run_until_parked();
        test_app.run_frame();

        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        test_app
            .update_window(any_window, |_, window, cx| {
                window.dispatch_event(
                    MouseMoveEvent {
                        position: point(px(75.), px(75.)),
                        modifiers: Default::default(),
                        pressed_button: None,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

        test_app.run_frame();
        assert!(active_tooltip.borrow().is_none());
    }

    #[gpui::test]
    fn hoverable_tooltip_follows_the_pointer_when_its_element_is_not_painted(
        cx: &mut TestAppContext,
    ) {
        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(200.)).debug_selector(|| "tooltip".into())
            }
        }

        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div().group("row").w(px(100.)).h(px(50.)).child(
                        div()
                            .invisible()
                            .group_hover("row", |style| style.visible())
                            .child(
                                div()
                                    .id("button")
                                    .size(px(50.))
                                    .hoverable_tooltip(|_, cx| cx.new(|_| Tooltip).into()),
                            ),
                    ),
                )
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        let move_to = |cx: &mut VisualTestContext, x, y| {
            cx.simulate_mouse_move(point(px(x), px(y)), None, Modifiers::none());
        };
        let wait = |cx: &mut VisualTestContext| {
            cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
            cx.run_until_parked_with_frame();
        };
        let is_shown = |cx: &mut VisualTestContext| cx.debug_bounds("tooltip").is_some();
        let show = |cx: &mut VisualTestContext| {
            // The first move paints the button, so only the second one reaches it.
            move_to(cx, 20., 25.);
            move_to(cx, 25., 25.);
            wait(cx);
            assert!(is_shown(cx));
        };

        // Outside the row, the button isn't painted and has no mouse listeners.
        show(cx);
        move_to(cx, 150., 150.);
        wait(cx);
        assert!(is_shown(cx));
        move_to(cx, 400., 400.);
        cx.run_frame();
        wait(cx);
        let kept_after_leaving = is_shown(cx);

        // The pointer leaves the row before it enters the tooltip.
        show(cx);
        move_to(cx, 10., 60.);
        move_to(cx, 150., 150.);
        cx.run_frame();
        wait(cx);
        let hidden_under_pointer = !is_shown(cx);

        // The pointer leaves the window from the tooltip.
        show(cx);
        move_to(cx, 150., 150.);
        cx.simulate_event(MouseExitEvent {
            position: point(px(150.), px(150.)),
            pressed_button: None,
            modifiers: Modifiers::none(),
        });
        cx.run_frame();
        wait(cx);
        let kept_after_window_exit = is_shown(cx);

        assert_eq!(
            (
                kept_after_leaving,
                hidden_under_pointer,
                kept_after_window_exit
            ),
            (false, false, false)
        );
    }

    #[gpui::test]
    fn tooltip_goes_away_when_its_element_turns_invisible(cx: &mut TestAppContext) {
        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        struct View {
            invisible: bool,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .id("target")
                        .size(px(50.))
                        .when(self.invisible, |this| this.invisible())
                        .tooltip(|_, cx| cx.new(|_| Tooltip).into()),
                )
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, _| View { invisible: false });
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("tooltip").is_some());

        view.update(cx, |view, cx| {
            view.invisible = true;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("tooltip"), None);
    }

    #[gpui::test]
    fn tooltip_is_not_shown_by_a_hover_during_a_drag(cx: &mut TestAppContext) {
        struct Preview;

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(10.))
            }
        }

        struct Tooltip;

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(20.)).debug_selector(|| "tooltip".into())
            }
        }

        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .child(
                        div()
                            .id("source")
                            .size(px(50.))
                            .on_drag((), |_, _, _, cx| cx.new(|_| Preview)),
                    )
                    .child(
                        div()
                            .id("target")
                            .size(px(50.))
                            .tooltip(|_, cx| cx.new(|_| Tooltip).into()),
                    )
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        cx.simulate_mouse_down(
            point(px(25.), px(25.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        for x in [35., 60.] {
            cx.simulate_mouse_move(
                point(px(x), px(25.)),
                Some(MouseButton::Left),
                Modifiers::none(),
            );
        }
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        cx.simulate_mouse_up(
            point(px(60.), px(25.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert!(cx.debug_bounds("tooltip").is_none());

        cx.simulate_mouse_move(point(px(70.), px(25.)), None, Modifiers::none());
        cx.advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked_with_frame();
        assert!(cx.debug_bounds("tooltip").is_some());
    }

    #[gpui::test]
    fn mouse_down_out_uses_the_same_fractional_clip_edge_as_mouse_down(cx: &mut TestAppContext) {
        struct Field {
            inside: Rc<Cell<bool>>,
            outside: Rc<Cell<bool>>,
        }

        impl Render for Field {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let inside = self.inside.clone();
                let outside = self.outside.clone();
                div()
                    .w(px(16.))
                    .h(px(32.))
                    .border_l(px(5.6))
                    .border_r(px(0.8))
                    .border_color(crate::white())
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(32.))
                            .h(px(32.))
                            .on_mouse_down(MouseButton::Left, move |_, _, _| inside.set(true))
                            .on_mouse_down_out(move |_, _, _| outside.set(true)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(20.))
                            .left_0()
                            .size(px(32.))
                            .occlude(),
                    )
            }
        }

        let inside = Rc::new(Cell::new(false));
        let outside = Rc::new(Cell::new(false));
        let (_, mut cx) = cx.add_window_view(|_, _| Field {
            inside: inside.clone(),
            outside: outside.clone(),
        });
        let cx = &mut cx;
        cx.update(|window, app| {
            window.set_scale_factor(1.25);
            window.draw(app).clear(app);
        });
        let result = [18., 19., 20.].map(|device_x| {
            let position = point(px(device_x / 1.25), px(12.));
            cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
            (inside.replace(false), outside.replace(false))
        });
        assert_eq!(result, [(true, false), (false, true), (false, true)]);

        // An overlapping sibling blocks the inside listener, but is not outside the element.
        cx.simulate_mouse_down(
            point(px(18. / 1.25), px(24.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert_eq!((inside.get(), outside.get()), (false, false));
    }

    #[gpui::test]
    fn mouse_down_out_fires_on_the_clipped_part_of_an_element(cx: &mut TestAppContext) {
        struct Clipped(Rc<Cell<usize>>);

        impl Render for Clipped {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let count = self.0.clone();
                div().h(px(50.)).w(px(50.)).overflow_hidden().child(
                    div()
                        .h(px(100.))
                        .on_mouse_down_out(move |_, _, _| count.set(count.get() + 1)),
                )
            }
        }

        let count = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view({
            let count = count.clone();
            move |_, _| Clipped(count)
        });
        let cx = &mut cx;

        cx.simulate_mouse_down(
            point(px(25.), px(25.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert_eq!(count.get(), 0);
        cx.simulate_mouse_down(
            point(px(25.), px(75.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert_eq!(count.get(), 1);
    }

    struct MouseDownOutOwner {
        mouse_down_out_count: Rc<RefCell<usize>>,
    }

    impl Render for MouseDownOutOwner {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let mouse_down_out_count = self.mouse_down_out_count.clone();
            div()
                .size_full()
                .child(div().id("target").w(px(50.)).h(px(50.)).on_mouse_down_out(
                    move |_, _, _| {
                        *mouse_down_out_count.borrow_mut() += 1;
                    },
                ))
        }
    }

    #[test]
    fn mouse_down_out_is_suppressed_while_window_prompt_is_active() {
        let mut test_app = TestAppContext::single();
        let mouse_down_out_count = Rc::new(RefCell::new(0));
        let window = test_app.add_window({
            let mouse_down_out_count = mouse_down_out_count.clone();
            move |_, _| MouseDownOutOwner {
                mouse_down_out_count,
            }
        });
        let any_window: AnyWindowHandle = window.into();

        fn dispatch_mouse_down_outside_target(
            test_app: &mut TestAppContext,
            any_window: AnyWindowHandle,
        ) {
            test_app
                .update_window(any_window, |_, window, cx| {
                    window.dispatch_event(
                        MouseDownEvent {
                            position: point(px(75.), px(75.)),
                            button: MouseButton::Left,
                            modifiers: Default::default(),
                            click_count: 1,
                            first_mouse: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .unwrap();
        }

        test_app
            .update_window(any_window, |_, window, cx| {
                window.draw(cx);
            })
            .unwrap();

        dispatch_mouse_down_outside_target(&mut test_app, any_window);
        assert_eq!(
            *mouse_down_out_count.borrow(),
            1,
            "mouse down outside the element should fire mouse-down-out listeners"
        );

        test_app
            .update_window(any_window, |_, window, cx| {
                cx.set_prompt_builder(crate::fallback_prompt_renderer);
                let _receiver =
                    window.prompt(crate::PromptLevel::Warning, "message", None, &["Ok"], cx);
                assert!(window.has_active_prompt());
                window.draw(cx);
            })
            .unwrap();

        dispatch_mouse_down_outside_target(&mut test_app, any_window);
        assert_eq!(
            *mouse_down_out_count.borrow(),
            1,
            "mouse down over an active prompt should not fire mouse-down-out listeners"
        );
    }

    #[test]
    fn touch_tap_out_fires_once_after_release() {
        let mut test_app = TestAppContext::single();
        let mouse_down_out_count = Rc::new(RefCell::new(0));
        let window = test_app.add_window({
            let mouse_down_out_count = mouse_down_out_count.clone();
            move |_, _| MouseDownOutOwner {
                mouse_down_out_count,
            }
        });
        let any_window: AnyWindowHandle = window.into();

        test_app
            .update_window(any_window, |_, window, cx| {
                window.draw(cx);
                let started = TouchEvent {
                    id: TouchId(1),
                    phase: TouchPhase::Started,
                    position: point(px(75.), px(75.)),
                    force: None,
                    predicted_position: None,
                    timestamp: None,
                };
                window.dispatch_event(started.clone().to_platform_input(), cx);
                assert_eq!(*mouse_down_out_count.borrow(), 0);
                window.dispatch_event(
                    TouchEvent {
                        phase: TouchPhase::Ended,
                        ..started
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

        assert_eq!(
            *mouse_down_out_count.borrow(),
            1,
            "a touch tap outside the element should use mouse-down-out listeners"
        );
    }

    #[crate::test]
    fn touch_pan_and_cancel_do_not_fire_mouse_down_out(cx: &mut TestAppContext) {
        let mouse_down_out_count = Rc::new(RefCell::new(0));
        let window = cx.add_window({
            let mouse_down_out_count = mouse_down_out_count.clone();
            move |_, _| MouseDownOutOwner {
                mouse_down_out_count,
            }
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx);
            for (id, samples) in [
                (
                    TouchId(1),
                    [
                        (TouchPhase::Started, 100.),
                        (TouchPhase::Moved, 75.),
                        (TouchPhase::Ended, 75.),
                    ],
                ),
                (
                    TouchId(2),
                    [
                        (TouchPhase::Started, 100.),
                        (TouchPhase::Moved, 100.),
                        (TouchPhase::Cancelled, 100.),
                    ],
                ),
            ] {
                for (phase, vertical_position) in samples {
                    window.dispatch_event(
                        TouchEvent {
                            id,
                            phase,
                            position: point(px(75.), px(vertical_position)),
                            predicted_position: None,
                            force: None,
                            timestamp: None,
                        }
                        .to_platform_input(),
                        cx,
                    );
                }
            }
        })
        .unwrap();
        assert_eq!(*mouse_down_out_count.borrow(), 0);
    }

    #[test]
    fn test_accessibility_id_builder_writes_author_id() {
        let mut element = div()
            .id("buffer-font-size")
            .accessibility_id("settings.buffer-font-size");
        let mut node = accesskit::Node::new(accesskit::Role::SpinButton);

        element.interactivity().write_a11y_info(&mut node);

        assert_eq!(node.author_id(), Some("settings.buffer-font-size"));
    }

    #[test]
    fn test_aria_disabled_builder_writes_disabled_flag() {
        let default_element = div().id("switch").role(accesskit::Role::Switch);
        let mut default_node = accesskit::Node::new(accesskit::Role::Switch);
        default_element.write_a11y_info(&mut default_node);
        assert!(!default_node.is_disabled());

        let disabled_element = div()
            .id("switch")
            .role(accesskit::Role::Switch)
            .aria_disabled(true);
        let mut disabled_node = accesskit::Node::new(accesskit::Role::Switch);
        disabled_element.write_a11y_info(&mut disabled_node);
        assert!(disabled_node.is_disabled());

        let reenabled_element = div()
            .id("switch")
            .role(accesskit::Role::Switch)
            .aria_disabled(true)
            .aria_disabled(false);
        let mut reenabled_node = accesskit::Node::new(accesskit::Role::Switch);
        reenabled_element.write_a11y_info(&mut reenabled_node);
        assert!(!reenabled_node.is_disabled());
    }

    #[test]
    fn test_write_a11y_info_string_and_numeric_properties() {
        let element = div()
            .id("spin")
            .accessibility_id("settings.buffer-font-size")
            .aria_label("Buffer Font Size")
            .aria_value("15")
            .aria_placeholder("Search")
            .aria_numeric_value(15.0)
            .aria_min_numeric_value(6.0)
            .aria_max_numeric_value(72.0)
            .aria_numeric_value_step(1.0);

        let mut node = accesskit::Node::new(accesskit::Role::SpinButton);
        element.write_a11y_info(&mut node);

        assert_eq!(node.author_id(), Some("settings.buffer-font-size"));
        assert_eq!(node.label(), Some("Buffer Font Size"));
        assert_eq!(node.value(), Some("15"));
        assert_eq!(node.placeholder(), Some("Search"));
        assert_eq!(node.numeric_value(), Some(15.0));
        assert_eq!(node.min_numeric_value(), Some(6.0));
        assert_eq!(node.max_numeric_value(), Some(72.0));
        assert_eq!(node.numeric_value_step(), Some(1.0));
    }

    #[test]
    fn test_write_a11y_info_position_and_size_of_set() {
        let first_item = div()
            .id("item-1")
            .role(accesskit::Role::ListItem)
            .aria_position_in_set(1);
        let mut first_node = accesskit::Node::new(accesskit::Role::ListItem);
        first_item.write_a11y_info(&mut first_node);
        assert_eq!(first_node.position_in_set(), Some(0));

        let third_item = div()
            .id("item-3")
            .role(accesskit::Role::ListItem)
            .aria_position_in_set(3);
        let mut third_node = accesskit::Node::new(accesskit::Role::ListItem);
        third_item.write_a11y_info(&mut third_node);
        assert_eq!(third_node.position_in_set(), Some(2));

        let zero_item = div()
            .id("item-0")
            .role(accesskit::Role::ListItem)
            .aria_position_in_set(0);
        let mut zero_node = accesskit::Node::new(accesskit::Role::ListItem);
        zero_item.write_a11y_info(&mut zero_node);
        assert_eq!(zero_node.position_in_set(), None);

        let list = div()
            .id("task-list")
            .role(accesskit::Role::List)
            .aria_size_of_set(3);
        let mut list_node = accesskit::Node::new(accesskit::Role::List);
        list.write_a11y_info(&mut list_node);
        assert_eq!(list_node.size_of_set(), Some(3));
    }

    #[test]
    fn test_write_a11y_info_level() {
        for (level, expected) in [(1, Some(0)), (3, Some(2)), (0, None)] {
            let heading = div()
                .id("heading")
                .role(accesskit::Role::Heading)
                .aria_level(level);
            let mut node = accesskit::Node::new(accesskit::Role::Heading);
            heading.write_a11y_info(&mut node);
            assert_eq!(node.level(), expected, "aria_level({level})");
        }
    }

    #[gpui::test]
    fn test_a11y_hides_the_nodes_of_hidden_elements(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let button = |label: &'static str| {
                    div()
                        .id(label)
                        .role(accesskit::Role::Button)
                        .aria_label(label)
                        .size(px(20.))
                };

                div()
                    .id("toolbar")
                    .role(accesskit::Role::Toolbar)
                    .aria_label("toolbar")
                    .child(button("shown"))
                    .child(button("invisible").invisible())
                    .child(button("hidden").hidden())
                    // Has no node, so hiding it must not hide its parent's node.
                    .child(div().id("no-role").hidden())
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.draw(cx);
            let update = window.last_a11y_tree_update().unwrap();
            for (label, hidden) in [
                ("toolbar", false),
                ("shown", false),
                ("invisible", false),
                ("hidden", true),
            ] {
                let (_, node) = update
                    .nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .unwrap();
                assert_eq!(node.is_hidden(), hidden, "{label:?}");
            }
        });
    }

    #[gpui::test]
    fn clipping_containers_mark_their_a11y_nodes_without_hiding_children(cx: &mut TestAppContext) {
        #[derive(Clone, Copy)]
        enum OverflowCase {
            Visible,
            Hidden,
            Scroll,
            Mixed,
            SingleAxis,
        }

        struct View {
            overflow: OverflowCase,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let container = div()
                    .id("container")
                    .role(accesskit::Role::Group)
                    .aria_label("container")
                    .w(px(100.))
                    .h(px(40.))
                    .flex()
                    .flex_col();
                let container = match self.overflow {
                    OverflowCase::Visible => container,
                    OverflowCase::Hidden => container.overflow_hidden(),
                    OverflowCase::Scroll => container.overflow_scroll(),
                    OverflowCase::Mixed => container.overflow_x_hidden().overflow_y_scroll(),
                    OverflowCase::SingleAxis => container.overflow_y_scroll(),
                };

                container.children((1..=3).map(|index| {
                    div()
                        .id(format!("row-{index}"))
                        .role(accesskit::Role::Button)
                        .aria_label(format!("row-{index}"))
                        .w_full()
                        .h(px(20.))
                        // An element without a role has no node, so the row must not be marked.
                        .child(div().id("picture").size(px(10.)).overflow_hidden())
                }))
            }
        }

        for (case, clips_children) in [
            (OverflowCase::Visible, false),
            (OverflowCase::Hidden, true),
            (OverflowCase::Scroll, true),
            (OverflowCase::Mixed, true),
            (OverflowCase::SingleAxis, false),
        ] {
            let (_, mut cx) = cx.add_window_view(|_, _| View { overflow: case });
            cx.simulate_accessibility_activation();
            cx.update(|window, cx| window.draw(cx));

            cx.update(|window, _| {
                let update = window.last_a11y_tree_update().unwrap();
                let node = |label| {
                    update
                        .nodes
                        .iter()
                        .find(|(_, node)| node.label() == Some(label))
                        .map(|(_, node)| node)
                        .unwrap()
                };

                assert_eq!(node("container").clips_children(), clips_children);
                assert!(
                    !node("row-3").is_hidden(),
                    "row after the viewport is hidden"
                );
                assert!(!node("row-3").clips_children());
            });
        }
    }

    #[gpui::test]
    fn hiding_a_focused_button_returns_accessibility_focus_to_the_window(cx: &mut TestAppContext) {
        struct Toolbar {
            focus: FocusHandle,
            hidden: Option<&'static str>,
        }

        impl Render for Toolbar {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("toolbar")
                    .role(accesskit::Role::Toolbar)
                    .when(self.hidden == Some("toolbar"), |toolbar| toolbar.hidden())
                    .child(
                        div()
                            .id("save")
                            .role(accesskit::Role::Button)
                            .aria_label("Save")
                            .track_focus(&self.focus)
                            .when(self.hidden == Some("save"), |button| button.hidden()),
                    )
            }
        }

        let (view, mut cx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            Toolbar {
                focus,
                hidden: None,
            }
        });
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        for hidden in [None, Some("save"), None, Some("toolbar")] {
            view.update(cx, |toolbar, cx| {
                toolbar.hidden = hidden;
                cx.notify();
            });
            cx.update(|window, cx| {
                window.draw(cx);
                assert!(view.read(cx).focus.is_focused(window));
                let update = window.last_a11y_tree_update().unwrap();
                if hidden.is_some() {
                    assert_eq!(
                        update.focus,
                        update.tree.as_ref().unwrap().root,
                        "{hidden:?}"
                    );
                } else {
                    let (_, focused) = update
                        .nodes
                        .iter()
                        .find(|(id, _)| *id == update.focus)
                        .unwrap();
                    assert_eq!(focused.label(), Some("Save"));
                }
            });
        }
    }

    #[gpui::test]
    fn test_a11y_live_region_roles_are_live(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let region = |label: &'static str, role: accesskit::Role| {
                    div().id(label).role(role).aria_label(label)
                };

                div()
                    .child(region("alert", accesskit::Role::Alert))
                    .child(region("status", accesskit::Role::Status))
                    .child(region("log", accesskit::Role::Log))
                    .child(region("group", accesskit::Role::Group))
                    .child(
                        region("muted", accesskit::Role::Status).a11y_synthetic_children(
                            |builder| builder.parent_node().set_live(accesskit::Live::Off),
                        ),
                    )
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.draw(cx);
            let update = window.last_a11y_tree_update().unwrap();
            for (label, live) in [
                ("alert", Some(accesskit::Live::Assertive)),
                ("status", Some(accesskit::Live::Polite)),
                ("log", Some(accesskit::Live::Polite)),
                ("group", None),
                ("muted", Some(accesskit::Live::Off)),
            ] {
                let (_, node) = update
                    .nodes
                    .iter()
                    .find(|(_, node)| node.label() == Some(label))
                    .unwrap();
                assert_eq!(node.live(), live, "{label:?}");
            }
        });
    }

    #[gpui::test]
    fn hidden_active_descendant_returns_accessibility_focus_to_combobox(cx: &mut TestAppContext) {
        struct ComboBox {
            focus: FocusHandle,
            expanded: bool,
            filtered: bool,
        }

        impl Render for ComboBox {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("cities")
                    .role(accesskit::Role::ComboBox)
                    .aria_label("City")
                    .aria_expanded(self.expanded)
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        match event.keystroke.key.as_str() {
                            "down" => this.expanded = true,
                            "escape" => this.expanded = false,
                            "x" => this.filtered = true,
                            "backspace" => this.filtered = false,
                            _ => return,
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .id("options")
                            .role(accesskit::Role::ListBox)
                            .when(!self.expanded, |list| list.hidden())
                            .child(
                                div()
                                    .id("oslo")
                                    .role(accesskit::Role::ListBoxOption)
                                    .aria_label("Oslo")
                                    .aria_active_descendant()
                                    .when(self.filtered, |option| option.hidden()),
                            ),
                    )
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| ComboBox {
            focus: cx.focus_handle(),
            expanded: false,
            filtered: false,
        });
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.focus(&view.read(cx).focus.clone(), cx);
            window.draw(cx);
        });
        for (key, expected) in [
            ("down", "Oslo"),
            ("escape", "City"),
            ("down", "Oslo"),
            ("x", "City"),
            ("backspace", "Oslo"),
        ] {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                window.draw(cx);
                assert!(view.read(cx).focus.is_focused(window));
                let update = window.last_a11y_tree_update().unwrap();
                let (_, focused) = update
                    .nodes
                    .iter()
                    .find(|(id, _)| *id == update.focus)
                    .unwrap();
                assert_eq!(focused.label(), Some(expected), "after {key}");
                assert!(!focused.is_hidden());
            });
        }
    }

    #[gpui::test]
    fn test_a11y_active_descendant_in_a_deferred_child(cx: &mut TestAppContext) {
        struct View {
            focus_handle: FocusHandle,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("combobox")
                    .role(accesskit::Role::ComboBox)
                    .track_focus(&self.focus_handle)
                    .child(crate::deferred(
                        div()
                            .id("option")
                            .role(accesskit::Role::ListBoxOption)
                            .aria_label("option")
                            .aria_active_descendant(),
                    ))
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| View {
            focus_handle: cx.focus_handle(),
        });
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            let focus_handle = view.read(cx).focus_handle.clone();
            window.focus(&focus_handle, cx);
            window.draw(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let (option, _) = update
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some("option"))
                .unwrap();
            assert_eq!(update.focus, *option);
        });
    }

    /// Two focusable, clickable elements ("a" and "b") used to exercise the
    /// Enter/Space -> synthesized click press/release pairing.
    struct KeyboardActivationTest {
        configure: fn(Stateful<Div>) -> Stateful<Div>,
        focus_a: FocusHandle,
        focus_b: FocusHandle,
        clicks: Rc<RefCell<Vec<&'static str>>>,
    }

    impl Render for KeyboardActivationTest {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let clicks_a = self.clicks.clone();
            let clicks_b = self.clicks.clone();
            div()
                .size_full()
                .child(
                    div()
                        .id("a")
                        .w(px(50.))
                        .h(px(50.))
                        .track_focus(&self.focus_a)
                        .map(self.configure)
                        .on_click(move |_, _, _| clicks_a.borrow_mut().push("a")),
                )
                .child(
                    div()
                        .id("b")
                        .w(px(50.))
                        .h(px(50.))
                        .track_focus(&self.focus_b)
                        .on_click(move |_, _, _| clicks_b.borrow_mut().push("b")),
                )
        }
    }

    type KeyboardActivationFixture = (
        TestAppContext,
        AnyWindowHandle,
        Rc<RefCell<Vec<&'static str>>>,
        FocusHandle,
        FocusHandle,
    );

    fn setup_keyboard_activation_test() -> KeyboardActivationFixture {
        setup_keyboard_activation_with(|button| button)
    }

    fn setup_keyboard_activation_with(
        configure: fn(Stateful<Div>) -> Stateful<Div>,
    ) -> KeyboardActivationFixture {
        let mut cx = TestAppContext::single();
        let (focus_a, focus_b) = cx.update(|cx| (cx.focus_handle(), cx.focus_handle()));
        let clicks: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let focus_a = focus_a.clone();
            let focus_b = focus_b.clone();
            let clicks = clicks.clone();
            move |_, _| KeyboardActivationTest {
                configure,
                focus_a,
                focus_b,
                clicks,
            }
        });
        (cx, window.into(), clicks, focus_a, focus_b)
    }

    /// Move focus to `handle`, flush effects, then paint so the newly focused
    /// element registers its key handlers for the next dispatched event.
    fn focus_and_draw(cx: &mut TestAppContext, window: AnyWindowHandle, handle: &FocusHandle) {
        cx.update_window(window, |_, window, cx| window.focus(handle, cx))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx);
        })
        .unwrap();
    }

    fn key_down(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
        let os = cx.read(|cx| cx.platform_info().os);
        let keystroke = Keystroke::parse_with_os(key, os).unwrap();
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                KeyDownEvent {
                    keystroke,
                    is_held: false,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
    }

    fn key_up(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
        let os = cx.read(|cx| cx.platform_info().os);
        let keystroke = Keystroke::parse_with_os(key, os).unwrap();
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
        })
        .unwrap();
    }

    /// A key press or auto-repeat between mouse down and mouse up must not cancel the click.
    #[test]
    fn key_down_does_not_cancel_mouse_click() {
        for is_held in [false, true] {
            let (mut cx, window, clicks, _focus_a, _focus_b) = setup_keyboard_activation_test();

            cx.update_window(window, |_, window, cx| {
                window.draw(cx);
                let position = point(px(10.), px(10.));
                window.dispatch_mouse_move(position, cx);
                window.dispatch_event(
                    MouseDownEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    KeyDownEvent {
                        keystroke: Keystroke::parse("a").expect("valid keystroke"),
                        is_held,
                        prefer_character_input: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
            })
            .unwrap();

            assert_eq!(*clicks.borrow(), vec!["a"], "is_held: {is_held}");
        }
    }

    #[test]
    fn keyboard_activation_respects_the_buttons_own_key_handlers() {
        let (mut cx, window, clicks, a, _) = setup_keyboard_activation_with(|button| {
            button
                .on_key_down(|event, window, _| {
                    if event.keystroke.key == "enter" {
                        window.prevent_default();
                    }
                })
                .on_key_up(|event, window, _| {
                    if event.keystroke.key == "space" {
                        window.prevent_default();
                    }
                })
        });
        focus_and_draw(&mut cx, window, &a);
        // The prevented Space release must not leave a press for the next Enter release.
        for key in ["enter", "space", "enter"] {
            key_down(&mut cx, window, key);
            key_up(&mut cx, window, key);
            assert!(clicks.borrow().is_empty(), "{key}");
        }
    }

    #[test]
    fn keyboard_activation_cleared_by_stopped_key_events() {
        let (mut cx, window, clicks, a, _) = setup_keyboard_activation_with(|button| {
            button
                .on_key_up(|event, window, cx| {
                    if event.keystroke.key == "escape" || event.keystroke.key == "b" {
                        if event.keystroke.key == "b" {
                            window.prevent_default();
                        }
                        cx.stop_propagation();
                    }
                })
                .on_key_down(|event, _, cx| {
                    if event.keystroke.key == "a" {
                        cx.stop_propagation();
                    }
                })
        });
        focus_and_draw(&mut cx, window, &a);
        for key in ["escape", "b"] {
            key_down(&mut cx, window, key);
            key_down(&mut cx, window, "space");
            key_up(&mut cx, window, key);
            key_up(&mut cx, window, "space");
            assert!(clicks.borrow().is_empty(), "{key} up");
        }
        key_down(&mut cx, window, "space");
        key_down(&mut cx, window, "a");
        key_up(&mut cx, window, "space");
        key_up(&mut cx, window, "a");
        assert!(clicks.borrow().is_empty(), "a down");

        key_down(&mut cx, window, "space");
        key_up(&mut cx, window, "space");
        assert_eq!(*clicks.borrow(), ["a"]);
    }

    #[test]
    fn keyboard_activation_cleared_when_key_down_moves_focus_away_and_back() {
        let (mut cx, window, clicks, a, _) = setup_keyboard_activation_with(|button| {
            button.on_key_down(|_, window, cx| {
                let original = window.focused(cx).unwrap();
                let other = cx.focus_handle();
                window.focus(&other, cx);
                window.focus(&original, cx);
            })
        });
        focus_and_draw(&mut cx, window, &a);
        key_down(&mut cx, window, "enter");
        key_up(&mut cx, window, "enter");
        assert!(clicks.borrow().is_empty());
    }

    /// Pressing and releasing Enter on the same focused element fires a click.
    #[test]
    fn keyboard_activation_fires_click_on_same_element() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "enter");
        key_up(&mut cx, window, "enter");

        assert_eq!(*clicks.borrow(), vec!["a"]);
    }

    /// A key-down whose key-up lands on a *different* element (because focus
    /// moved in between) must not leak a synthesized click onto the newly
    /// focused element. This is the core regression: previously the key-up
    /// handler fired unconditionally on whatever was focused at key-up time.
    #[test]
    fn keyboard_activation_does_not_leak_across_focus_change() {
        let (mut cx, window, clicks, focus_a, focus_b) = setup_keyboard_activation_test();

        // Enter pressed while "a" is focused...
        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "enter");

        // ...focus moves to "b" before the release (as a confirm action would)...
        focus_and_draw(&mut cx, window, &focus_b);
        key_up(&mut cx, window, "enter");

        // ...so neither element is clicked: "a" never saw the up, and "b"
        // never saw the down.
        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    #[test]
    fn keyboard_activation_repeats_do_not_start_a_new_click() {
        for key in ["enter", "space"] {
            let (mut cx, window, clicks, focus_a, focus_b) = setup_keyboard_activation_test();
            let repeat = |cx: &mut TestAppContext| {
                cx.update_window(window, |_, window, cx| {
                    window.dispatch_event(
                        KeyDownEvent {
                            keystroke: Keystroke::parse(key).unwrap(),
                            is_held: true,
                            prefer_character_input: false,
                        }
                        .to_platform_input(),
                        cx,
                    );
                })
                .unwrap();
            };

            focus_and_draw(&mut cx, window, &focus_a);
            key_down(&mut cx, window, key);
            repeat(&mut cx);
            key_up(&mut cx, window, key);
            assert_eq!(*clicks.borrow(), ["a"], "holding {key} on a");
            clicks.borrow_mut().clear();

            key_down(&mut cx, window, key);
            focus_and_draw(&mut cx, window, &focus_b);
            repeat(&mut cx);
            key_up(&mut cx, window, key);
            assert!(clicks.borrow().is_empty(), "{key} moved from a to b");

            key_down(&mut cx, window, key);
            focus_and_draw(&mut cx, window, &focus_a);
            focus_and_draw(&mut cx, window, &focus_b);
            repeat(&mut cx);
            key_up(&mut cx, window, key);
            assert!(clicks.borrow().is_empty(), "{key} returned to b");
        }
    }

    /// Repeats of another held key still cancel the activation, like its first press.
    #[test]
    fn keyboard_activation_cleared_by_repeats_of_another_key() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "a");
        key_down(&mut cx, window, "enter");
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                KeyDownEvent {
                    keystroke: Keystroke::parse("a").unwrap(),
                    is_held: true,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        key_up(&mut cx, window, "enter");

        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    /// A keydown whose flag is left pending because focus moved away before
    /// the keyup must not fire a click when focus later *returns* to the same
    /// element (the menu trigger reopening case). The stamped focus generation
    /// no longer matches, so the stale pending state is ignored.
    #[test]
    fn keyboard_activation_does_not_leak_when_focus_returns() {
        let (mut cx, window, clicks, focus_a, focus_b) = setup_keyboard_activation_test();

        // Enter pressed on "a"...
        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "enter");

        // ...focus leaves "a" before its keyup (so the pending state is never
        // consumed), then comes back to "a"...
        focus_and_draw(&mut cx, window, &focus_b);
        focus_and_draw(&mut cx, window, &focus_a);
        key_up(&mut cx, window, "enter");

        // ...and the now-stale pending keydown must not fire a click.
        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    /// The release of a key goes to the window that is active by then, so a press that another
    /// window took over must not click when a later release arrives.
    #[test]
    fn keyboard_activation_does_not_leak_when_the_window_is_reactivated() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();
        let activate = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, _| window.activate_window())
                .unwrap();
            cx.run_until_parked();
        };

        // Enter pressed on "a", then a dialog opens and gets its release...
        activate(&mut cx);
        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "enter");
        let dialog = cx.add_window(|_, _| crate::Empty).into();
        cx.update_window(dialog, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        key_up(&mut cx, dialog, "enter");

        // ...and the next Enter press closes the dialog, which leaves its release to "a".
        key_down(&mut cx, dialog, "enter");
        cx.update_window(dialog, |_, window, _| window.remove_window())
            .unwrap();
        activate(&mut cx);
        key_up(&mut cx, window, "enter");
        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());

        key_down(&mut cx, window, "enter");
        key_up(&mut cx, window, "enter");
        assert_eq!(*clicks.borrow(), ["a"]);
    }

    /// A non-activation key *released* during the press must cancel the pending
    /// activation. For the sequence escape-down, space-down, escape-up,
    /// space-up the space forms a clean down/up pair, but the intervening
    /// escape-up means this isn't a plain space activation, so no click fires.
    #[test]
    fn keyboard_activation_cleared_by_intervening_key_release() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "escape");
        key_down(&mut cx, window, "space");
        key_up(&mut cx, window, "escape");
        key_up(&mut cx, window, "space");

        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    /// The key that moved the focus to a button may come up only after Enter or Space
    /// went down there. Pressed again on the button, it cancels like any other key.
    #[test]
    fn keyboard_activation_survives_the_release_of_the_key_that_moved_the_focus() {
        crate::actions!(keyboard_activation_test, [Bound]);

        let (mut cx, window, clicks, focus_a, focus_b) = setup_keyboard_activation_with(|button| {
            button
                .capture_key_up(|event, _, cx| {
                    if event.keystroke.key == "right" {
                        cx.stop_propagation();
                    }
                })
                .on_action(|_: &Bound, _, _| {})
        });
        cx.update(|cx| cx.bind_keys([crate::KeyBinding::new("x", Bound, None)]));

        for activation in ["enter", "space"] {
            for key in ["tab", "right", "x"] {
                focus_and_draw(&mut cx, window, &focus_b);
                key_down(&mut cx, window, key);
                focus_and_draw(&mut cx, window, &focus_a);
                cx.update_window(window, |_, window, cx| {
                    let repeat = KeyDownEvent {
                        keystroke: Keystroke::parse(key).unwrap(),
                        is_held: true,
                        prefer_character_input: false,
                    };
                    window.dispatch_event(repeat.to_platform_input(), cx);
                })
                .unwrap();
                key_down(&mut cx, window, activation);
                key_up(&mut cx, window, key);
                assert!(clicks.borrow().is_empty());
                key_up(&mut cx, window, activation);
                assert_eq!(clicks.take(), ["a"], "{key}, {activation}");

                key_down(&mut cx, window, key);
                key_down(&mut cx, window, activation);
                key_up(&mut cx, window, key);
                key_up(&mut cx, window, activation);
                assert!(clicks.borrow().is_empty(), "{key}, {activation}");
            }

            // The binding takes the press, so the button only sees the release.
            key_down(&mut cx, window, activation);
            key_down(&mut cx, window, "x");
            key_up(&mut cx, window, "x");
            key_up(&mut cx, window, activation);
            assert!(clicks.borrow().is_empty(), "{activation}");
        }
    }

    /// The flag is a single activation marker, not keyed by which activation
    /// key was used, so a Space down paired with an Enter up on the same
    /// element still fires a click.
    #[test]
    fn keyboard_activation_does_not_distinguish_space_and_enter() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "space");
        key_up(&mut cx, window, "enter");

        assert_eq!(*clicks.borrow(), vec!["a"]);
    }

    /// A non-activation key pressed between the activation down and up clears
    /// the pending flag, suppressing the click.
    #[test]
    fn keyboard_activation_cleared_by_intervening_keydown() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "enter");
        key_down(&mut cx, window, "a");
        key_up(&mut cx, window, "enter");

        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    /// A modified Enter (e.g. cmd-enter) is not treated as an activation key,
    /// so it neither sets the pending flag nor fires a click on release.
    #[test]
    fn keyboard_activation_ignores_modified_keys() {
        let (mut cx, window, clicks, focus_a, _focus_b) = setup_keyboard_activation_test();

        focus_and_draw(&mut cx, window, &focus_a);
        key_down(&mut cx, window, "cmd-enter");
        key_up(&mut cx, window, "cmd-enter");

        assert!(clicks.borrow().is_empty(), "clicks: {:?}", clicks.borrow());
    }

    /// Two sibling tab groups, each a focusable container that is *not* itself a
    /// tab stop and holds a single tab stop. Mirrors how the title bar and
    /// status bar expose their controls as ARIA toolbars.
    struct TabGroupFocus {
        group_a: FocusHandle,
        item_a: FocusHandle,
        group_b: FocusHandle,
        item_b: FocusHandle,
    }

    impl Render for TabGroupFocus {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            fn group(container: &FocusHandle, item: &FocusHandle) -> Div {
                div()
                    .track_focus(container)
                    .tab_group()
                    .child(div().track_focus(item))
            }
            div()
                .child(group(&self.group_a, &self.item_a))
                .child(group(&self.group_b, &self.item_b))
        }
    }

    /// Focusing a tab-group container and pressing Tab (`focus_next`) must move
    /// focus to the first tab stop *inside that container*, as documented on
    /// [`InteractiveElement::tab_stop`].
    #[test]
    fn focus_next_from_tab_group_container_enters_that_group() {
        let mut cx = TestAppContext::single();
        let (group_a, item_a, group_b, item_b) = cx.update(|cx| {
            (
                cx.focus_handle(),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle(),
                cx.focus_handle().tab_stop(true),
            )
        });
        let window: AnyWindowHandle = cx
            .add_window({
                let (group_a, item_a, group_b, item_b) =
                    (group_a, item_a, group_b.clone(), item_b.clone());
                move |_, _| TabGroupFocus {
                    group_a,
                    item_a,
                    group_b,
                    item_b,
                }
            })
            .into();
        cx.update_window(window, |_, window, cx| window.draw(cx))
            .unwrap();

        // Focus the *second* group's container, then advance like Tab would.
        let focused = cx
            .update_window(window, |_, window, cx| {
                window.focus(&group_b, cx);
                window.focus_next(cx);
                window.focused(cx).map(|handle| handle.id)
            })
            .unwrap();

        assert_eq!(focused, Some(item_b.id));
    }

    #[gpui::test]
    fn in_focus_styles_lay_out_an_element_that_just_appeared(cx: &mut TestAppContext) {
        struct Panel {
            panel: FocusHandle,
            row: FocusHandle,
            show_row: bool,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.panel)
                    .size_full()
                    .when(self.show_row, |panel| {
                        panel.child(
                            div()
                                .debug_selector(|| "row".into())
                                .track_focus(&self.row)
                                .size(px(20.))
                                .in_focus(|row| row.h(px(40.))),
                        )
                    })
            }
        }

        let (view, mut cx) = cx.add_window_view(|window, cx| {
            let panel = cx.focus_handle();
            window.focus(&panel, cx);
            Panel {
                panel,
                row: cx.focus_handle(),
                show_row: false,
            }
        });
        let cx = &mut cx;
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.show_row = true;
            cx.notify();
        });
        cx.run_frame();
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("row").unwrap().size.height, px(40.));
    }

    #[gpui::test]
    fn in_focus_styles_lay_out_a_uniform_list_that_just_appeared(cx: &mut TestAppContext) {
        struct Panel {
            panel: FocusHandle,
            list: FocusHandle,
            show_list: bool,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.panel)
                    .size_full()
                    .when(self.show_list, |panel| {
                        panel.child(
                            crate::uniform_list("list", 1, |_, _, _| vec![div().h(px(10.))])
                                .debug_selector(|| "list".into())
                                .track_focus(&self.list)
                                .size(px(20.))
                                .in_focus(|list| list.h(px(40.))),
                        )
                    })
            }
        }

        let (view, mut cx) = cx.add_window_view(|window, cx| {
            let panel = cx.focus_handle();
            window.focus(&panel, cx);
            Panel {
                panel,
                list: cx.focus_handle(),
                show_list: false,
            }
        });
        let cx = &mut cx;
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.show_list = true;
            cx.notify();
        });
        cx.run_frame();
        cx.run_until_parked_with_frame();
        assert_eq!(cx.debug_bounds("list").unwrap().size.height, px(40.));
    }

    #[gpui::test]
    fn in_focus_styles_of_a_handle_tracked_twice_stop_redrawing(cx: &mut TestAppContext) {
        const MAX_RENDERS: usize = 20;

        struct Page {
            panel: FocusHandle,
            row: FocusHandle,
            renders: usize,
        }

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                // Without the style the test ends instead of hanging.
                let styled = self.renders < MAX_RENDERS;
                let row = || {
                    div()
                        .track_focus(&self.row)
                        .size(px(20.))
                        .when(styled, |row| row.in_focus(|row| row.h(px(40.))))
                };
                div()
                    .size_full()
                    .child(div().track_focus(&self.panel).child(row()))
                    .child(row())
            }
        }

        let (page, mut cx) = cx.add_window_view(|window, cx| {
            let panel = cx.focus_handle();
            window.focus(&panel, cx);
            Page {
                panel,
                row: cx.focus_handle(),
                renders: 0,
            }
        });
        let cx = &mut cx;
        for _ in 0..MAX_RENDERS {
            cx.update(|window, cx| window.run_next_frame_callbacks(cx));
            cx.run_until_parked();
        }
        let renders = page.read_with(cx, |page, _| page.renders);
        assert!(renders <= 3, "rendered {renders} times");
    }

    #[gpui::test]
    fn in_focus_styles_an_element_in_the_frame_it_appears(cx: &mut TestAppContext) {
        struct Panel {
            panel: FocusHandle,
            row: FocusHandle,
            show_row: bool,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.panel)
                    .size_full()
                    .when(self.show_row, |panel| {
                        panel.child(
                            div()
                                .track_focus(&self.row)
                                .size(px(20.))
                                .in_focus(|row| row.bg(crate::red())),
                        )
                    })
            }
        }

        for focus_before_first_frame in [true, false] {
            let (view, mut cx) = cx.add_window_view(|window, cx| {
                let panel = cx.focus_handle();
                if focus_before_first_frame {
                    window.focus(&panel, cx);
                }
                Panel {
                    panel,
                    row: cx.focus_handle(),
                    show_row: focus_before_first_frame,
                }
            });
            let cx = &mut cx;
            if !focus_before_first_frame {
                view.update_in(cx, |view, window, cx| window.focus(&view.panel, cx));
                cx.run_until_parked();
                view.update(cx, |view, cx| {
                    view.show_row = true;
                    cx.notify();
                });
                cx.run_frame();
            }
            cx.run_until_parked();

            let red = crate::Background::from(crate::red());
            cx.update(|window, _| {
                assert!(
                    window
                        .painted_quads()
                        .iter()
                        .any(|quad| quad.background == red),
                    "focus_before_first_frame: {focus_before_first_frame}"
                );
            });
        }
    }

    #[gpui::test]
    fn cached_in_focus_styles_follow_the_focus_handle_of_an_ancestor(cx: &mut TestAppContext) {
        struct Row(FocusHandle);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .track_focus(&self.0)
                    .size_full()
                    .in_focus(|row| row.bg(crate::red()))
            }
        }

        struct Panel {
            handle: FocusHandle,
            focusable: bool,
            row: Entity<Row>,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .when(self.focusable, |panel| panel.track_focus(&self.handle))
                    .size_full()
                    .child(
                        self.row
                            .clone()
                            .cached(StyleRefinement::default().size(px(20.))),
                    )
            }
        }

        let (view, mut cx) = cx.add_window_view(|window, cx| {
            let handle = cx.focus_handle();
            window.focus(&handle, cx);
            Panel {
                handle,
                focusable: true,
                row: cx.new(|cx| Row(cx.focus_handle())),
            }
        });
        let cx = &mut cx;
        for focusable in [true, false, true] {
            view.update_in(cx, |view, window, cx| {
                view.focusable = focusable;
                window.focus(&view.handle, cx);
                cx.notify();
            });
            cx.run_until_parked_with_frame();
            cx.update(|window, _| {
                let red = crate::Background::from(crate::red());
                let is_red = window
                    .painted_quads()
                    .iter()
                    .any(|quad| quad.background == red);
                assert_eq!(is_red, focusable);
            });
        }
    }

    #[gpui::test]
    fn tracked_focus_tab_order_uses_focus_handle_settings(cx: &mut TestAppContext) {
        struct TrackedTabOrder([FocusHandle; 3]);

        impl Render for TrackedTabOrder {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let [second, skipped, first] = &self.0;
                div()
                    .child(div().id("second").track_focus(second).tab_index(0))
                    .child(div().id("skipped").track_focus(skipped).tab_stop(true))
                    .child(div().id("first").track_focus(first).tab_index(2))
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| {
            TrackedTabOrder([
                cx.focus_handle().tab_index(2).tab_stop(true),
                cx.focus_handle().tab_index(1).tab_stop(false),
                cx.focus_handle().tab_index(0).tab_stop(true),
            ])
        });

        cx.update(|window, cx| {
            let [second, skipped, first] = view.read(cx).0.clone();
            window.draw(cx);

            for expected in [&first, &second, &first] {
                window.focus_next(cx);
                assert_eq!(window.focused(cx).as_ref(), Some(expected));
            }
            window.focus_prev(cx);
            assert_eq!(window.focused(cx).as_ref(), Some(&second));

            window.focus(&skipped, cx);
            window.focus_next(cx);
            assert_eq!(window.focused(cx).as_ref(), Some(&second));
        });
    }

    #[gpui::test]
    fn tab_navigation_leaves_a_handle_tracked_by_nested_elements(cx: &mut TestAppContext) {
        struct SharedHandle {
            shared: FocusHandle,
            other: FocusHandle,
            inner_index: isize,
            inner_is_stop: bool,
        }

        impl Render for SharedHandle {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                // Clones of a handle share its settings, so configure it separately for
                // each element, right before the element tracks it.
                let container = div().track_focus(&self.shared.clone().tab_index(0).tab_stop(true));
                let inner = div().track_focus(
                    &self
                        .shared
                        .clone()
                        .tab_index(self.inner_index)
                        .tab_stop(self.inner_is_stop),
                );
                container.child(div().track_focus(&self.other)).child(inner)
            }
        }

        for (inner_index, inner_is_stop) in [(0, true), (2, true), (0, false), (2, false)] {
            let (view, mut cx) = cx.add_window_view(|_, cx| SharedHandle {
                shared: cx.focus_handle(),
                other: cx.focus_handle().tab_index(1).tab_stop(true),
                inner_index,
                inner_is_stop,
            });

            cx.update(|window, cx| {
                let (shared, other) =
                    view.read_with(cx, |view, _| (view.shared.clone(), view.other.clone()));
                window.draw(cx);

                for navigate in [Window::focus_next, Window::focus_prev] {
                    window.focus(&shared, cx);
                    navigate(window, cx);
                    assert!(other.is_focused(window), "{inner_index} {inner_is_stop}");

                    navigate(window, cx);
                    assert_eq!(
                        shared.is_focused(window),
                        inner_is_stop,
                        "{inner_index} {inner_is_stop}"
                    );
                }
            });
        }
    }

    #[gpui::test]
    fn tracked_focus_uses_only_the_last_visible_tab_stop(cx: &mut TestAppContext) {
        struct CachedField {
            handle: FocusHandle,
            renders: usize,
        }

        impl Render for CachedField {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                div().id("early").track_focus(&self.handle)
            }
        }

        struct Form {
            cached: Entity<CachedField>,
            handles: [FocusHandle; 3],
            last_index: Option<isize>,
        }

        impl Render for Form {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [shared, first, second] = &self.handles;
                let last = div().id("late").track_focus(shared).tab_group();
                div()
                    .child(
                        self.cached
                            .clone()
                            .cached(StyleRefinement::default().size(px(20.))),
                    )
                    .child(div().id("second").track_focus(second))
                    .child(div().id("first").track_focus(first))
                    .child(match self.last_index {
                        Some(index) => last.tab_index(index),
                        None => last.hidden(),
                    })
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| {
            let shared = cx.focus_handle().tab_stop(true);
            Form {
                cached: cx.new(|_| CachedField {
                    handle: shared.clone(),
                    renders: 0,
                }),
                handles: [
                    shared,
                    cx.focus_handle().tab_index(1).tab_stop(true),
                    cx.focus_handle().tab_index(2).tab_stop(true),
                ],
                last_index: Some(3),
            }
        });
        let cx = &mut cx;

        let [shared, first, second] = cx.update(|_, cx| view.read(cx).handles.clone());
        for (last_index, start) in [(Some(3), &first), (None, &shared), (Some(0), &shared)] {
            view.update(cx, |form, cx| {
                form.last_index = last_index;
                cx.notify();
            });
            cx.update(|window, cx| {
                let cached = view.read(cx).cached.clone();
                window.draw(cx);
                let renders = cached.read(cx).renders;
                window.draw(cx);
                assert_eq!(cached.read(cx).renders, renders);
                window.focus(&shared, cx);
                for expected in [&first, &second, &shared] {
                    window.focus_next(cx);
                    assert_eq!(window.focused(cx).as_ref(), Some(expected));
                }
                for expected in [&second, &first, &shared] {
                    window.focus_prev(cx);
                    assert_eq!(window.focused(cx).as_ref(), Some(expected));
                }
                window.blur(cx);
                window.focus_next(cx);
                assert_eq!(window.focused(cx).as_ref(), Some(start));
            });
        }
    }

    #[gpui::test]
    fn removing_a_tab_index_returns_the_element_to_its_default_position(cx: &mut TestAppContext) {
        struct PinnedLast {
            pinned: bool,
            focused: Rc<Cell<Option<&'static str>>>,
        }

        impl Render for PinnedLast {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let item = |id: &'static str| {
                    let focused = self.focused.clone();
                    div()
                        .id(id)
                        .focusable()
                        .tab_stop(true)
                        .size(px(10.))
                        .on_key_down(move |_, _, _| focused.set(Some(id)))
                };
                div()
                    .child(item("first").when(self.pinned, |item| item.tab_index(1)))
                    .child(item("second"))
            }
        }

        let focused = Rc::new(Cell::new(None));
        let (view, mut cx) = cx.add_window_view({
            let focused = focused.clone();
            |_, _| PinnedLast {
                pinned: true,
                focused,
            }
        });
        let cx = &mut cx;
        let focus_order = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.blur(cx));
            [(); 2].map(|_| {
                cx.update(|window, cx| window.focus_next(cx));
                cx.simulate_keystrokes("x");
                focused.take()
            })
        };
        assert_eq!(focus_order(cx), [Some("second"), Some("first")]);

        view.update(cx, |view, cx| {
            view.pinned = false;
            cx.notify();
        });
        cx.run_frame();
        assert_eq!(focus_order(cx), [Some("first"), Some("second")]);
    }

    #[gpui::test]
    fn tab_group_container_comes_before_its_tab_stops(cx: &mut TestAppContext) {
        struct IndexedGroup([FocusHandle; 3]);

        impl Render for IndexedGroup {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [container, item, after] = &self.0;
                div()
                    .child(
                        div()
                            .track_focus(container)
                            .tab_group()
                            .child(div().track_focus(item)),
                    )
                    .child(div().track_focus(after))
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| {
            IndexedGroup([
                cx.focus_handle().tab_index(1),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_index(2).tab_stop(true),
            ])
        });
        let cx = &mut cx;

        cx.update(|window, cx| {
            let [container, item, _] = view.read(cx).0.clone();
            window.draw(cx);
            window.focus(&container, cx);
            window.focus_next(cx);
            assert_eq!(window.focused(cx).as_ref(), Some(&item));
        });
    }

    #[gpui::test]
    fn hidden_element_is_left_out_of_the_tab_order(cx: &mut TestAppContext) {
        struct HiddenTabStop {
            handles: [FocusHandle; 3],
            hidden: bool,
        }

        impl Render for HiddenTabStop {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [first, middle, last] = &self.handles;
                let middle = div().id("middle").track_focus(middle);
                div()
                    .child(div().id("first").track_focus(first))
                    .child(if self.hidden { middle.hidden() } else { middle })
                    .child(div().id("last").track_focus(last))
            }
        }

        let (view, mut cx) = cx.add_window_view(|_, cx| HiddenTabStop {
            handles: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            hidden: true,
        });
        let cx = &mut cx;
        let [first, middle, last] = cx.update(|_, cx| view.read(cx).handles.clone());

        cx.update(|window, cx| {
            window.draw(cx);
            for expected in [&first, &last, &first] {
                window.focus_next(cx);
                assert_eq!(window.focused(cx).as_ref(), Some(expected));
            }

            window.focus(&middle, cx);
            window.focus_next(cx);
            assert_eq!(window.focused(cx).as_ref(), Some(&first));
        });

        view.update(cx, |view, cx| {
            view.hidden = false;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx);
            window.focus(&first, cx);
            window.focus_next(cx);
            assert_eq!(window.focused(cx).as_ref(), Some(&middle));
        });
    }

    #[gpui::test]
    fn padding_across_zero_does_not_create_scroll_overflow(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.));
        let handle = ScrollHandle::new();
        cx.draw(Point::default(), size(px(128.), px(128.)), |_, cx| {
            let container = div()
                .id("container")
                .absolute()
                .top(crate::relative(-0.5 / 128.))
                .size(px(64.))
                .pt(px(2.))
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(div().size_full());
            ScrollView::wrap(div().size_full().child(container), cx)
        });
        let child = handle.bounds_for_item(0).unwrap();
        assert_eq!(child.top() - handle.bounds().top(), px(1.));
        assert_eq!(child.bottom(), handle.bounds().bottom());
        assert_eq!(handle.max_offset().y, px(0.));
    }

    #[gpui::test]
    fn equal_columns_scroll_to_the_end_of_their_content(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.));
        for width in 200..500 {
            for content in [0., 4.] {
                let handles = [(); 6].map(|_| ScrollHandle::new());
                cx.draw(Point::default(), size(px(600.), px(100.)), |_, cx| {
                    let columns = handles.iter().enumerate().map(|(index, handle)| {
                        div()
                            .id(index)
                            .flex_1()
                            .px(px(3.))
                            .overflow_x_scroll()
                            .track_scroll(handle)
                            .child(div().min_w(crate::relative(content)).h(px(10.)).mx(px(2.)))
                    });
                    let row = div().flex().w(px(width as f32)).children(columns);
                    ScrollView::wrap(row, cx)
                });
                for handle in handles {
                    let range = if content == 0. {
                        px(0.)
                    } else {
                        // The margin and the padding follow the content.
                        handle.bounds_for_item(0).unwrap().right() + px(5.)
                            - handle.bounds().right()
                    };
                    assert_eq!(handle.max_offset().x, range, "in {width}px");
                }
            }
        }
    }

    #[gpui::test]
    fn scroll_extent_uses_containing_width_for_percentage_padding(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        let handle = ScrollHandle::new();
        cx.draw(Point::default(), size(px(400.), px(100.)), |_, cx| {
            let container = div()
                .id("container")
                .w(px(200.))
                .h(px(100.))
                .py(crate::relative(0.1))
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(div().w_full().h(px(60.)));
            ScrollView::wrap(div().size_full().child(container), cx)
        });
        assert_eq!(handle.bounds_for_item(0).unwrap().top(), px(40.));
        assert_eq!(handle.max_offset().y, px(40.));
    }

    #[gpui::test]
    fn scroll_extent_does_not_depend_on_the_window_position(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        for origin in [point(px(0.), px(0.)), point(px(-500.), px(-500.))] {
            handle.scroll_to_bottom();
            cx.draw(origin, size(px(100.), px(100.)), |_, cx| {
                let container = div()
                    .id("container")
                    .size_full()
                    .overflow_scroll()
                    .track_scroll(&handle)
                    .child(div().size(px(200.)));
                ScrollView::wrap(container, cx)
            });
            assert_eq!(
                (handle.max_offset(), handle.offset().y),
                (point(px(100.), px(100.)), px(-100.)),
                "at {origin:?}"
            );
        }
    }

    #[gpui::test]
    fn children_before_the_content_start_do_not_extend_the_scroll_range(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        for (content, margin, max) in [(60., 0., 0.), (100., 0., 40.), (130., -10., 60.)] {
            let handle = ScrollHandle::new();
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let container = div()
                    .id("container")
                    .size_full()
                    .p(px(20.))
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(div().mt(px(margin)).h(px(content)))
                    .child(div().hidden().h(px(10.)));
                ScrollView::wrap(container, cx)
            });
            assert_eq!(handle.max_offset(), point(px(0.), px(max)));
        }
    }

    #[gpui::test]
    fn lists_use_containing_width_for_percentage_padding(cx: &mut TestAppContext) {
        let mut cx = cx.add_empty_window();
        let state = crate::ListState::new(3, crate::ListAlignment::Top, px(0.)).measure_all();
        let handle = UniformListScrollHandle::new();
        cx.draw(Point::default(), size(px(400.), px(100.)), |_, cx| {
            let list = crate::list(state.clone(), |_, _, _| div().h(px(20.)).into_any())
                .size_full()
                .py(crate::relative(0.1));
            let uniform = crate::uniform_list("rows", 3, |range, _, _| {
                range.map(|_| div().h(px(20.))).collect()
            })
            .track_scroll(&handle)
            .size_full()
            .py(crate::relative(0.1));
            ScrollView::wrap(div().size_full().flex().child(list).child(uniform), cx)
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(40.));
        assert_eq!(handle.0.borrow().base_handle.max_offset().y, px(40.));
    }

    #[gpui::test]
    fn scroll_to_item_waits_for_a_hidden_row(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        let mut draw = |hidden| {
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let rows = div()
                    .id("rows")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(div().size(px(0.)))
                    .children((0..10).map(|row| {
                        let item = div().h(px(50.));
                        if hidden && row == 6 {
                            item.hidden()
                        } else {
                            item
                        }
                    }));
                ScrollView::wrap(rows, cx)
            });
        };

        draw(false);
        for (strategy, expected) in [
            (ScrollStrategy::FirstVisible, -250.),
            (ScrollStrategy::Top, -300.),
        ] {
            handle.set_offset(point(px(0.), px(-100.)));
            // Учитываем нулевой якорь перед первой строкой.
            match strategy {
                ScrollStrategy::FirstVisible => handle.scroll_to_item(7),
                ScrollStrategy::Top => handle.scroll_to_top_of_item(7),
            }
            draw(true);
            assert_eq!(handle.offset().y, px(-100.));
            draw(false);
            assert_eq!(handle.offset().y, px(expected));
        }

        // Явная позиция важнее отложенного запроса даже при возврате к исходной.
        for expected in [-150., -100.] {
            handle.set_offset(point(px(0.), px(-100.)));
            handle.scroll_to_top_of_item(7);
            draw(true);
            handle.set_offset(point(px(0.), px(-150.)));
            handle.set_offset(point(px(0.), px(expected)));
            draw(false);
            assert_eq!(handle.offset().y, px(expected));
        }

        handle.set_offset(point(px(0.), px(-400.)));
        handle.scroll_to_top_of_item(7);
        draw(true);
        assert_eq!(handle.offset().y, px(-350.));
        draw(false);
        assert_eq!(handle.offset().y, px(-300.));

        // Видимый якорь 0×0 по-прежнему должен прокручивать к началу.
        handle.scroll_to_top_of_item(0);
        draw(false);
        assert_eq!(handle.offset().y, px(0.));
    }

    #[gpui::test]
    fn scroll_to_item_keeps_a_child_that_fills_the_viewport(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        let mut draw = || {
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let items = div()
                    .id("items")
                    .size_full()
                    .overflow_scroll()
                    .track_scroll(&handle)
                    .child(div().w(px(300.)).h(px(300.)).flex_none());
                ScrollView::wrap(items, cx)
            });
        };
        draw();

        handle.set_offset(point(px(-50.), px(-120.)));
        handle.scroll_to_item(0);
        draw();
        assert_eq!(handle.offset(), point(px(-50.), px(-120.)));
    }

    #[gpui::test]
    fn scroll_position_skips_hidden_rows(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        for row in 0..6 {
            handle.scroll_to_top_of_item(row);
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let rows = div()
                    .id("rows")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .children((0..10).map(|row| {
                        let row_element = div().h(px(50.));
                        if row >= 7 {
                            row_element.hidden()
                        } else {
                            row_element
                        }
                    }));
                ScrollView::wrap(rows, cx)
            });
            assert_eq!((handle.top_item(), handle.bottom_item()), (row, row + 1));
        }
    }

    #[gpui::test]
    fn test_fractional_padding_does_not_make_a_fitting_container_scrollable(
        cx: &mut TestAppContext,
    ) {
        let mut cx = cx.add_empty_window();
        let handle = ScrollHandle::new();
        // 4.25px of padding snaps to 4px in layout, so a 42px child fits exactly.
        cx.draw(Point::default(), size(px(100.), px(50.)), |_, cx| {
            let container = div()
                .id("container")
                .size_full()
                .py(px(4.25))
                .overflow_y_scroll()
                .track_scroll(&handle)
                .child(div().w_full().h(px(42.)));
            ScrollView::wrap(container, cx)
        });
        assert_eq!(handle.bounds().size.height, px(50.));
        assert_eq!(handle.max_offset().y, px(0.));
    }

    #[gpui::test]
    fn scroll_extent_includes_border_widths(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            height: px(100.),
            border: px(10.),
            ..Default::default()
        };
        column.draw(cx, &[px(200.)]);
        assert_eq!(column.handle.max_offset().y, px(120.));
        column.draw(cx, &[]);
        assert_eq!(column.handle.max_offset().y, px(0.));
        let padded = ScrollColumn {
            height: px(100.),
            padding: px(10.),
            ..Default::default()
        };
        padded.draw(cx, &[]);
        assert_eq!(padded.handle.max_offset().y, px(0.));

        let list = UniformListScrollHandle::new();
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
            let rows = uniform_list("rows", 1, |range, _, _| {
                range.map(|_| div().w(px(200.)).h(px(200.))).collect()
            })
            .with_horizontal_sizing_behavior(crate::ListHorizontalSizingBehavior::Unconstrained)
            .track_scroll(&list)
            .size_full()
            .border(px(10.));
            ScrollView::wrap(rows, cx)
        });
        assert_eq!(
            list.0.borrow().base_handle.max_offset(),
            point(px(120.), px(120.))
        );
    }

    #[gpui::test]
    fn scroll_extent_includes_the_scrollbar_gutter(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        for (overflow, scrollbar_width, content, max) in [
            (
                point(Overflow::Scroll, Overflow::Scroll),
                10.,
                px(200.),
                point(px(110.), px(110.)),
            ),
            (
                point(Overflow::Scroll, Overflow::Scroll),
                10.,
                px(90.),
                point(px(0.), px(0.)),
            ),
            (
                point(Overflow::Hidden, Overflow::Scroll),
                10.,
                px(200.),
                point(px(110.), px(100.)),
            ),
            (
                point(Overflow::Hidden, Overflow::Scroll),
                10.,
                px(90.),
                point(px(0.), px(0.)),
            ),
            (
                point(Overflow::Scroll, Overflow::Hidden),
                10.,
                px(200.),
                point(px(100.), px(110.)),
            ),
            (
                point(Overflow::Scroll, Overflow::Hidden),
                10.,
                px(90.),
                point(px(0.), px(0.)),
            ),
            (
                point(Overflow::Scroll, Overflow::Scroll),
                0.,
                px(200.),
                point(px(100.), px(100.)),
            ),
            (
                point(Overflow::Visible, Overflow::Scroll),
                10.,
                px(200.),
                point(px(100.), px(100.)),
            ),
            (
                point(Overflow::Scroll, Overflow::Visible),
                10.,
                px(200.),
                point(px(100.), px(100.)),
            ),
        ] {
            let handle = ScrollHandle::new();
            cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                let container = div()
                    .id("container")
                    .size_full()
                    .when(overflow.x == Overflow::Scroll, |container| {
                        container.overflow_x_scroll()
                    })
                    .when(overflow.x == Overflow::Hidden, |container| {
                        container.overflow_x_hidden()
                    })
                    .when(overflow.y == Overflow::Scroll, |container| {
                        container.overflow_y_scroll()
                    })
                    .when(overflow.y == Overflow::Hidden, |container| {
                        container.overflow_y_hidden()
                    })
                    .scrollbar_width(px(scrollbar_width))
                    .track_scroll(&handle)
                    .child(div().size(content).flex_none());
                ScrollView::wrap(container, cx)
            });
            assert_eq!(
                handle.max_offset(),
                max,
                "overflow {overflow:?}, scrollbar width {scrollbar_width}, content {content:?}"
            );
        }
    }

    #[gpui::test]
    fn scrolling_to_the_end_reveals_content_pushed_by_the_first_child_margin(
        cx: &mut TestAppContext,
    ) {
        struct Viewport;

        impl Render for Viewport {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("viewport")
                    .size(px(100.))
                    .border(px(5.))
                    .p(px(5.))
                    .overflow_scroll()
                    .child(
                        div()
                            .mt(px(20.))
                            .ml(px(30.))
                            .size(px(200.))
                            .debug_selector(|| "content".into()),
                    )
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| Viewport);
        let cx = &mut cx;
        for delta in [point(px(-500.), px(0.)), point(px(0.), px(-500.))] {
            cx.simulate_event(ScrollEvent {
                position: point(px(50.), px(50.)),
                delta: ScrollDelta::Pixels(delta),
                ..Default::default()
            });
            cx.run_frame();
        }

        // The border and padding leave the content ending 10px inside the box.
        assert_eq!(
            cx.debug_bounds("content").unwrap().bottom_right(),
            point(px(90.), px(90.))
        );
    }

    #[gpui::test]
    fn fractional_border_does_not_make_a_uniform_list_scroll_sideways(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.75));
        let list = UniformListScrollHandle::new();
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
            let rows = uniform_list("rows", 1, |range, _, _| {
                range.map(|_| div().h(px(20.))).collect()
            })
            .track_scroll(&list)
            .size_full()
            .border_1();
            ScrollView::wrap(rows, cx)
        });
        assert_eq!(list.0.borrow().base_handle.max_offset().x, px(0.));
    }

    struct ScrollStrip {
        handle: ScrollHandle,
        item_count: usize,
        rendered_offsets: Vec<Pixels>,
    }

    impl Render for ScrollStrip {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.rendered_offsets.push(self.handle.offset().x);
            div()
                .id("strip")
                .flex()
                .h(px(20.))
                .w(px(100.))
                .overflow_x_scroll()
                .track_scroll(&self.handle)
                .children((0..self.item_count).map(|_| div().flex_none().w(px(40.)).h_full()))
        }
    }

    #[gpui::test]
    fn tab_index_keeps_an_earlier_tab_stop_false(cx: &mut TestAppContext) {
        struct SkippedFirst {
            focused: Rc<Cell<Option<&'static str>>>,
        }

        impl Render for SkippedFirst {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let item = |id: &'static str| {
                    let focused = self.focused.clone();
                    div()
                        .id(id)
                        .size(px(10.))
                        .on_key_down(move |_, _, _| focused.set(Some(id)))
                };
                div()
                    .child(item("skipped").tab_stop(false).tab_index(1))
                    .child(item("reached").tab_index(2))
            }
        }

        let focused = Rc::new(Cell::new(None));
        let (_, ref mut cx) = cx.add_window_view({
            let focused = focused.clone();
            |_, _| SkippedFirst { focused }
        });
        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("x");
        assert_eq!(focused.take(), Some("reached"));
    }

    #[gpui::test]
    fn test_scrolls_to_an_item_requested_before_the_first_frame(cx: &mut TestAppContext) {
        // The handle has never been drawn, so it knows neither its element's
        // bounds nor that the element scrolls.
        let handle = ScrollHandle::new();
        handle.scroll_to_item(4);
        cx.add_window_view(|_, _| ScrollStrip {
            handle: handle.clone(),
            item_count: 5,
            rendered_offsets: Vec::new(),
        });

        // Five 40px items in a 100px strip: the last one ends at 200px.
        assert_eq!(handle.offset().x, px(-100.));
    }

    #[gpui::test]
    fn nested_scroll_content_keeps_its_place_while_the_outer_container_scrolls(
        cx: &mut TestAppContext,
    ) {
        let cx = &mut cx.add_empty_window();
        for scale_factor in [1., 1.25, 1.5, 2.] {
            cx.update(|window, _| window.set_scale_factor(scale_factor));
            let outer = ScrollHandle::new();
            let inner = ScrollHandle::new();
            inner.set_offset(point(px(0.), px(-20.3)));
            let mut places = Vec::new();
            for step in 0..20 {
                outer.set_offset(point(px(0.), px(step as f32 * -0.3)));
                cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
                    let inner = div()
                        .id("inner")
                        .h(px(60.))
                        .overflow_y_scroll()
                        .track_scroll(&inner)
                        .debug_selector(|| "inner".into())
                        .child(div().h(px(200.)).debug_selector(|| "content".into()));
                    let outer = div()
                        .id("outer")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&outer)
                        .child(inner)
                        .child(div().h(px(200.)));
                    ScrollView::wrap(outer, cx)
                });
                let content = cx.debug_bounds("content").unwrap().top();
                let place = (content - cx.debug_bounds("inner").unwrap().top()) * scale_factor;
                places.push(f32::from(place).round());
            }
            places.dedup();
            assert_eq!(places.len(), 1, "at scale {scale_factor}: {places:?}");
        }
    }

    #[gpui::test]
    fn test_render_after_a_scroll_wheel_event_reads_a_clamped_offset(cx: &mut TestAppContext) {
        // (items, wheel delta, offset afterwards, offsets the view's render
        // read). A scroll that doesn't move the offset doesn't re-render.
        for (item_count, delta_x, expected, rendered) in [
            // Two 40px items fit the 100px strip, so it can't scroll at all.
            (2, 40., px(0.), &[][..]),
            (2, -40., px(0.), &[]),
            // Five 40px items overflow it by 100px.
            (5, 40., px(0.), &[]),
            (5, -500., px(-100.), &[px(-100.)]),
            (5, -30., px(-30.), &[px(-30.)]),
        ] {
            let (strip, mut cx) = cx.add_window_view(|_, _| ScrollStrip {
                handle: ScrollHandle::new(),
                item_count,
                rendered_offsets: Vec::new(),
            });
            let mut scroll = |delta_x, rendered: &[Pixels]| {
                let before = strip.read_with(&cx, |strip, _| strip.rendered_offsets.len());
                cx.simulate_event(ScrollEvent {
                    position: point(px(50.), px(10.)),
                    delta: ScrollDelta::Pixels(point(px(delta_x), px(0.))),
                    ..Default::default()
                });
                cx.run_frame();
                strip.read_with(&cx, |strip, _| {
                    assert_eq!(
                        &strip.rendered_offsets[before..],
                        rendered,
                        "{item_count} items, scrolled by {delta_x}px"
                    );
                    assert_eq!(strip.handle.offset().x, expected);
                });
            };
            scroll(delta_x, rendered);
            if expected == px(-100.) {
                scroll(-40., &[]);
            }
        }
    }

    struct ScrollViewport {
        build: fn() -> Stateful<Div>,
    }

    impl Render for ScrollViewport {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.build)()
                .size(px(100.))
                .line_height(px(20.))
                .child(div().size(px(400.)).debug_selector(|| "content".into()))
        }
    }

    fn scroll_content(
        cx: &mut VisualTestContext,
        delta: ScrollDelta,
        touch_phase: TouchPhase,
    ) -> Point<Pixels> {
        cx.simulate_event(ScrollEvent {
            position: point(px(25.), px(25.)),
            delta,
            touch_phase,
            ..Default::default()
        });
        cx.run_frame();
        cx.debug_bounds("content").unwrap().origin
    }

    use crate::Axis as RevealAxis;

    fn check_oversized_child_reveal(cx: &mut TestAppContext, axis: RevealAxis, footer: f32) {
        use crate::Along as _;

        let mut cx = cx.add_empty_window();
        let handle = ScrollHandle::new();
        let origin = point(px(13.), px(17.));
        let mut draw = |extent: f32| {
            let viewport = size(px(100.), px(100.)).apply_along(axis, |_| px(extent));
            cx.draw(origin, viewport, |_, cx| {
                let items = div().id("items").size_full().flex().track_scroll(&handle);
                let items = match axis {
                    RevealAxis::Horizontal => items.overflow_x_scroll(),
                    RevealAxis::Vertical => items.flex_col().overflow_y_scroll(),
                };
                let items = items.children(
                    [20., 200., footer]
                        .into_iter()
                        .filter(|&length| length > 0.)
                        .map(|length| match axis {
                            RevealAxis::Horizontal => div().flex_none().w(px(length)).h_full(),
                            RevealAxis::Vertical => div().flex_none().h(px(length)).w_full(),
                        }),
                );
                ScrollView::wrap(items, cx)
            });
            assert_eq!(handle.bounds(), Bounds::new(origin, viewport));
        };

        let old_viewports: &[f32] = if footer == 0. {
            &[40.]
        } else {
            &[100., 40., 10.]
        };
        let mut offsets = Vec::new();
        for &old_viewport in old_viewports {
            let end = old_viewport - 220. - footer;
            for start in [0., -70., end] {
                draw(old_viewport);
                handle.set_offset(Point::default().apply_along(axis, |_| px(start)));
                draw(old_viewport);
                assert_eq!(handle.offset().along(axis), px(start));

                for _ in 0..2 {
                    handle.scroll_to_item(1);
                    draw(100.);
                    offsets.push(handle.offset().along(axis));
                }
            }
        }
        assert_eq!(
            offsets,
            [px(-20.), px(-20.), px(-70.), px(-70.), px(-120.), px(-120.)]
                .repeat(old_viewports.len()),
            "{axis:?}, old viewports {old_viewports:?}, footer {footer}"
        );
    }

    #[gpui::test]
    fn scroll_to_item_keeps_a_tall_child_in_view_after_resize(cx: &mut TestAppContext) {
        check_oversized_child_reveal(cx, RevealAxis::Vertical, 0.);
    }

    #[gpui::test]
    fn scroll_to_item_keeps_a_wide_child_in_view_after_resize(cx: &mut TestAppContext) {
        check_oversized_child_reveal(cx, RevealAxis::Horizontal, 0.);
    }

    #[gpui::test]
    fn scroll_to_item_reveals_a_tall_child_before_a_footer(cx: &mut TestAppContext) {
        check_oversized_child_reveal(cx, RevealAxis::Vertical, 20.);
    }

    #[gpui::test]
    fn scroll_to_item_reveals_a_wide_child_before_a_footer(cx: &mut TestAppContext) {
        check_oversized_child_reveal(cx, RevealAxis::Horizontal, 20.);
    }

    #[gpui::test]
    fn wheel_uses_container_line_height_with_plain_children(cx: &mut TestAppContext) {
        struct Rows(ScrollHandle);

        impl Render for Rows {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("rows")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.0)
                    .line_height(px(37.))
                    .child(div().size(px(400.)))
            }
        }

        let handle = ScrollHandle::new();
        let (_, mut cx) = cx.add_window_view(|_, _| Rows(handle.clone()));
        cx.simulate_event(ScrollEvent {
            position: point(px(25.), px(25.)),
            delta: ScrollDelta::Lines(point(0., -1.)),
            ..Default::default()
        });
        cx.run_frame();
        assert_eq!(handle.offset().y, px(-37.));
    }

    #[gpui::test]
    fn scroll_routes_input_to_enabled_axes(cx: &mut TestAppContext) {
        let mut check = |build, cases: &[(ScrollDelta, Point<f32>)]| {
            let (_, ref mut cx) = cx.add_window_view(|_, _| ScrollViewport { build });
            let mut origin = cx.debug_bounds("content").unwrap().origin;
            for &(delta, expected) in cases {
                let next = scroll_content(cx, delta, TouchPhase::Started);
                assert_eq!(next - origin, expected.map(px), "input: {delta:?}");
                origin = next;
            }
        };
        let horizontal = ScrollDelta::Pixels(point(px(-10.), px(0.)));
        let vertical = ScrollDelta::Pixels(point(px(0.), px(-10.)));
        let mostly_x = ScrollDelta::Pixels(point(px(-10.), px(-4.)));
        let mostly_y = ScrollDelta::Pixels(point(px(-4.), px(-10.)));
        let equal = ScrollDelta::Pixels(point(px(-8.), px(-8.)));
        let wheel = ScrollDelta::Lines(point(0., -1.));
        let page_x = ScrollDelta::Pages(point(-1., 0.));
        let page_y = ScrollDelta::Pages(point(0., -1.));
        check(
            || div().id("x").overflow_x_scroll(),
            &[
                (horizontal, point(-10., 0.)),
                (vertical, point(-10., 0.)),
                (mostly_y, point(-4., 0.)),
                (wheel, point(-20., 0.)),
                (page_x, point(-100., 0.)),
            ],
        );
        check(
            || div().id("y").overflow_y_scroll(),
            &[
                (vertical, point(0., -10.)),
                (horizontal, point(0., -10.)),
                (mostly_x, point(0., -4.)),
                (page_y, point(0., -100.)),
            ],
        );
        check(
            || div().id("x").overflow_x_scroll().restrict_scroll_to_axis(),
            &[
                (vertical, point(0., 0.)),
                (wheel, point(0., 0.)),
                (mostly_y, point(0., 0.)),
                (mostly_x, point(-10., 0.)),
                (page_y, point(0., 0.)),
            ],
        );
        check(
            || div().id("y").overflow_y_scroll().restrict_scroll_to_axis(),
            &[
                (horizontal, point(0., 0.)),
                (mostly_x, point(0., 0.)),
                (wheel, point(0., -20.)),
                (page_x, point(0., 0.)),
            ],
        );
        check(
            || div().id("both").overflow_scroll(),
            &[
                (mostly_x, point(-10., 0.)),
                (mostly_y, point(0., -10.)),
                (equal, point(0., -8.)),
                (ScrollDelta::Pixels(point(px(3.), px(-6.))), point(0., -6.)),
            ],
        );
        check(
            || {
                let mut viewport = div().id("both").overflow_scroll();
                viewport.style().allow_concurrent_scroll = Some(true);
                viewport
            },
            &[(mostly_x, point(-10., -4.)), (equal, point(-8., -8.))],
        );
    }

    #[gpui::test]
    fn touch_pan_does_not_scroll_the_other_axis(cx: &mut TestAppContext) {
        let builds: [fn() -> Stateful<Div>; 2] = [
            || div().id("x").overflow_x_scroll(),
            || div().id("y").overflow_y_scroll(),
        ];
        for (build, along) in builds.into_iter().zip([point(-10., 0.), point(0., -10.)]) {
            let (_, mut cx) = cx.add_window_view(|_, _| ScrollViewport { build });
            let cx = &mut cx;
            for (delta, expected) in [(point(along.y, along.x), point(0., 0.)), (along, along)] {
                cx.simulate_event(ScrollEvent {
                    position: point(px(25.), px(25.)),
                    delta: ScrollDelta::Pixels(delta.map(px)),
                    source: crate::ScrollSource::Touch,
                    ..Default::default()
                });
                cx.run_frame();
                let content = cx.debug_bounds("content").unwrap();
                assert_eq!(content.origin, expected.map(px), "input: {delta:?}");
            }
        }
    }

    #[gpui::test]
    fn scroll_axis_lock_survives_redraws_until_direction_changes_or_gesture_ends(
        cx: &mut TestAppContext,
    ) {
        let (_, ref mut cx) = cx.add_window_view(|_, _| ScrollViewport {
            build: || {
                let mut viewport = div().id("both").overflow_scroll().restrict_scroll_to_axis();
                viewport.style().allow_concurrent_scroll = Some(true);
                viewport
            },
        });
        let pixels = |x, y| ScrollDelta::Pixels(point(px(x), px(y)));
        for (phase, delta, expected) in [
            (TouchPhase::Started, pixels(-10., -2.), point(-10., 0.)),
            (TouchPhase::Moved, pixels(-2., -4.), point(-12., 0.)),
            (TouchPhase::Moved, pixels(-2., -10.), point(-14., -10.)),
            (TouchPhase::Ended, pixels(0., 0.), point(-14., -10.)),
            (TouchPhase::Moved, pixels(-2., -4.), point(-14., -14.)),
            (
                TouchPhase::Moved,
                ScrollDelta::Lines(point(-1., -1.)),
                point(-34., -34.),
            ),
        ] {
            assert_eq!(
                scroll_content(cx, delta, phase),
                expected.map(px),
                "{phase:?} {delta:?}"
            );
        }
    }

    #[gpui::test]
    fn scroll_axis_lock_ends_after_a_pause_on_the_executor_clock(cx: &mut TestAppContext) {
        let (_, mut cx) = cx.add_window_view(|_, _| ScrollViewport {
            build: || {
                let mut viewport = div().id("both").overflow_scroll().restrict_scroll_to_axis();
                viewport.style().allow_concurrent_scroll = Some(true);
                viewport
            },
        });
        let cx = &mut cx;
        // Platforms without touch phases report every event as a move.
        let mut scroll = |x, y| {
            let delta = ScrollDelta::Pixels(point(px(x), px(y)));
            scroll_content(cx, delta, TouchPhase::Moved)
        };
        assert_eq!(scroll(-10., -2.), point(px(-10.), px(0.)));
        assert_eq!(scroll(-2., -4.), point(px(-12.), px(0.)));

        cx.advance_clock(crate::gestures::SCROLL_EVENT_SEPARATION);
        let delta = ScrollDelta::Pixels(point(px(-2.), px(-4.)));
        assert_eq!(
            scroll_content(cx, delta, TouchPhase::Moved),
            point(px(-12.), px(-4.))
        );
    }

    #[gpui::test]
    fn redirected_page_scroll_moves_by_the_scrolled_axis_extent(cx: &mut TestAppContext) {
        struct Viewport {
            build: fn() -> Stateful<Div>,
        }

        impl Render for Viewport {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                (self.build)().child(
                    div()
                        .flex_none()
                        .size(px(2000.))
                        .debug_selector(|| "content".into()),
                )
            }
        }

        let vertical_page = ScrollDelta::Pages(point(0., -1.));
        let horizontal_page = ScrollDelta::Pages(point(-1., 0.));
        let wide: fn() -> Stateful<Div> =
            || div().id("wide").w(px(300.)).h(px(30.)).overflow_x_scroll();
        let tall: fn() -> Stateful<Div> =
            || div().id("tall").w(px(30.)).h(px(300.)).overflow_y_scroll();
        for (build, delta, expected) in [
            (wide, vertical_page, point(-300., 0.)),
            (wide, horizontal_page, point(-300., 0.)),
            (tall, horizontal_page, point(0., -300.)),
            (tall, vertical_page, point(0., -300.)),
        ] {
            let (_, ref mut cx) = cx.add_window_view(|_, _| Viewport { build });
            let before = cx.debug_bounds("content").unwrap().origin;
            let after = scroll_content(cx, delta, TouchPhase::Moved);
            assert_eq!(after - before, expected.map(px), "input: {delta:?}");
        }
    }

    #[gpui::test]
    fn scroll_bubbles_to_parent_at_child_boundary(cx: &mut TestAppContext) {
        struct Nested;

        impl Render for Nested {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("outer")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .id("inner")
                            .debug_selector(|| "inner".into())
                            .h(px(100.))
                            .overflow_y_scroll()
                            .child(div().h(px(120.)).debug_selector(|| "content".into())),
                    )
                    .child(div().h(px(100.)))
            }
        }

        let (_, ref mut cx) = cx.add_window_view(|_, _| Nested);
        for (delta, outer, inner) in [(-20., -20., -20.), (-10., -30., -20.), (10., -20., -10.)] {
            let content = scroll_content(
                cx,
                ScrollDelta::Pixels(point(px(0.), px(delta))),
                TouchPhase::Moved,
            );
            let viewport = cx.debug_bounds("inner").unwrap();
            assert_eq!(viewport.top(), px(outer));
            assert_eq!(content.y - viewport.top(), px(inner));
        }
    }

    #[gpui::test]
    fn test_scroll_preserves_pending_offset_on_stationary_axis(cx: &mut TestAppContext) {
        struct Viewport {
            handle: ScrollHandle,
            content_size: Pixels,
        }

        impl Render for Viewport {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .id("viewport")
                        .size(px(100.))
                        .overflow_scroll()
                        .track_scroll(&self.handle)
                        .child(
                            div()
                                .size(self.content_size)
                                .debug_selector(|| "content".into()),
                        ),
                )
            }
        }

        for (pending, delta, expected) in [
            (point(0., -250.), point(-30., 0.), point(-30., -250.)),
            (point(0., -250.), point(-30., -5.), point(-30., -250.)),
            (point(-250., 0.), point(0., -30.), point(-250., -30.)),
            (point(-250., -250.), point(0., 0.), point(-250., -250.)),
        ] {
            let handle = ScrollHandle::new();
            let (view, ref mut cx) = cx.add_window_view(|_, _| Viewport {
                handle: handle.clone(),
                content_size: px(200.),
            });
            assert_eq!(handle.max_offset(), point(px(100.), px(100.)));

            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.content_size = px(400.);
                    view.handle.set_offset(pending.map(px));
                    cx.notify();
                });
                window.dispatch_event(
                    ScrollEvent {
                        position: point(px(50.), px(50.)),
                        delta: ScrollDelta::Pixels(delta.map(px)),
                        ..Default::default()
                    }
                    .to_platform_input(),
                    cx,
                );
            });
            cx.run_frame();
            assert_eq!(handle.max_offset(), point(px(300.), px(300.)));
            assert_eq!(handle.offset(), expected.map(px));
            assert_eq!(cx.debug_bounds("content").unwrap().origin, expected.map(px));
        }
    }

    #[gpui::test]
    fn active_styles_can_show_and_hide_an_element(cx: &mut TestAppContext) {
        struct Card([Rc<Cell<bool>>; 3]);

        impl Render for Card {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [shown, hidden, hidden_itself] = self.0.each_ref().map(|painted| {
                    painted.set(false);
                    let painted = painted.clone();
                    canvas(|_, _, _| {}, move |_, _, _, _| painted.set(true))
                });
                div()
                    .group("card")
                    .size(px(50.))
                    .child(
                        div()
                            .id("shown")
                            .size(px(10.))
                            .invisible()
                            .group_active("card", |style| style.visible())
                            .child(shown),
                    )
                    .child(
                        div()
                            .id("hidden")
                            .size(px(10.))
                            .group_active("card", |style| style.invisible())
                            .child(hidden),
                    )
                    .child(
                        div()
                            .id("hidden-itself")
                            .size(px(10.))
                            .active(|style| style.invisible())
                            .child(hidden_itself),
                    )
            }
        }

        let painted = [(); 3].map(|_| Rc::new(Cell::new(false)));
        let (_, mut cx) = cx.add_window_view(|_, _| Card(painted.clone()));
        let cx = &mut cx;
        let painted = || painted.each_ref().map(|painted| painted.get());
        let left = MouseButton::Left;
        assert_eq!(painted(), [false, true, true]);

        for (position, while_pressed) in [
            (point(px(40.), px(40.)), [true, false, true]),
            (point(px(5.), px(25.)), [true, false, false]),
        ] {
            cx.simulate_mouse_down(position, left, Modifiers::none());
            cx.run_frame();
            assert_eq!(painted(), while_pressed);
            cx.simulate_mouse_up(position, left, Modifiers::none());
            cx.run_frame();
            assert_eq!(painted(), [false, true, true]);
        }

        // A press outside of the group changes nothing.
        cx.simulate_mouse_down(point(px(200.), px(200.)), left, Modifiers::none());
        assert_eq!(painted(), [false, true, true]);
    }

    #[gpui::test]
    fn a_group_inside_a_group_of_the_same_name_follows_the_outer_one(cx: &mut TestAppContext) {
        struct Nested([Rc<Cell<Pixels>>; 2]);

        impl Render for Nested {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [hovered, pressed] = self.0.clone().map(|width| {
                    canvas(
                        move |bounds, _, _| width.set(bounds.size.width),
                        |_, _, _, _| {},
                    )
                    .size_full()
                });
                let row = |id: &'static str| div().id(id).group("row").size(px(10.));
                div()
                    .group("row")
                    .size(px(50.))
                    .child(
                        row("hovered")
                            .group_hover("row", |style| style.w(px(30.)))
                            .child(hovered),
                    )
                    .child(
                        row("pressed")
                            .group_active("row", |style| style.w(px(30.)))
                            .child(pressed),
                    )
            }
        }

        let widths = [(); 2].map(|_| Rc::new(Cell::new(px(0.))));
        let (_, mut cx) = cx.add_window_view(|_, _| Nested(widths.clone()));
        let cx = &mut cx;
        let widths = || widths.each_ref().map(|width| f32::from(width.get()));
        // Over the outer group, but not over the rows in it.
        let position = point(px(45.), px(45.));

        cx.simulate_mouse_move(position, None, Modifiers::none());
        cx.run_frame();
        assert_eq!(widths(), [30., 10.]);

        cx.simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
        cx.run_frame();
        assert_eq!(widths(), [30., 30.]);
        cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        cx.run_frame();
        assert_eq!(widths(), [30., 10.]);
    }

    #[gpui::test]
    fn group_hover_paints_the_element_that_declares_the_group(cx: &mut TestAppContext) {
        struct Row(Rc<Cell<bool>>);

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let painted = self.0.clone();
                painted.set(false);
                // The pointer starts at the origin, so keep the row away from it.
                div().p(px(10.)).child(
                    div()
                        .id("row")
                        .group("row")
                        .invisible()
                        .size(px(50.))
                        .group_hover("row", |style| style.visible())
                        .child(canvas(|_, _, _| {}, move |_, _, _, _| painted.set(true))),
                )
            }
        }

        let painted = Rc::new(Cell::new(false));
        let (_, mut cx) = cx.add_window_view(|_, _| Row(painted.clone()));
        let cx = &mut cx;
        assert!(!painted.get());

        cx.simulate_mouse_move(point(px(25.), px(25.)), None, Modifiers::none());
        cx.run_frame();
        assert!(painted.get());
    }

    #[gpui::test]
    fn hover_styles_can_show_and_hide_an_element(cx: &mut TestAppContext) {
        struct Buttons([Rc<Cell<bool>>; 2]);

        impl Render for Buttons {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let [shown, hidden] = self.0.each_ref().map(|painted| {
                    painted.set(false);
                    let painted = painted.clone();
                    canvas(|_, _, _| {}, move |_, _, _, _| painted.set(true))
                });
                div()
                    .child(
                        div()
                            .size(px(10.))
                            .invisible()
                            .hover(|style| style.visible())
                            .child(shown),
                    )
                    .child(
                        div()
                            .id("hidden")
                            .size(px(10.))
                            .hover(|style| style.invisible())
                            .child(hidden),
                    )
            }
        }

        let painted = [(); 2].map(|_| Rc::new(Cell::new(false)));
        let (_, mut cx) = cx.add_window_view(|_, _| Buttons(painted.clone()));
        let cx = &mut cx;
        for (position, expected) in [
            (point(px(50.), px(50.)), [false, true]),
            (point(px(5.), px(5.)), [true, true]),
            (point(px(5.), px(15.)), [false, false]),
            (point(px(50.), px(50.)), [false, true]),
        ] {
            cx.simulate_mouse_move(position, None, Modifiers::none());
            cx.run_frame();
            assert_eq!(
                painted.each_ref().map(|painted| painted.get()),
                expected,
                "pointer at {position:?}"
            );
        }
    }

    #[gpui::test]
    fn active_styles_apply_to_elements_without_other_mouse_interactivity(cx: &mut TestAppContext) {
        struct View {
            element_width: Rc<Cell<Pixels>>,
            group_width: Rc<Cell<Pixels>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let element_width = self.element_width.clone();
                let group_width = self.group_width.clone();
                div()
                    .size_full()
                    .child(
                        div()
                            .id("active-target")
                            .size(px(10.))
                            .active(|style| style.size(px(20.)))
                            .child(canvas(
                                move |bounds, _, _| element_width.set(bounds.size.width),
                                |_, _, _, _| {},
                            )),
                    )
                    .child(
                        div()
                            .id("button")
                            .group("button")
                            .size(px(50.))
                            .on_click(|_, _, _| {})
                            .child(
                                div()
                                    .id("icon")
                                    .size(px(10.))
                                    .group_active("button", |style| style.size(px(30.)))
                                    .child(canvas(
                                        move |bounds, _, _| group_width.set(bounds.size.width),
                                        |_, _, _, _| {},
                                    )),
                            ),
                    )
            }
        }

        let element_width = Rc::new(Cell::new(px(0.)));
        let group_width = Rc::new(Cell::new(px(0.)));
        let window = AnyWindowHandle::from(cx.add_window({
            let element_width = element_width.clone();
            let group_width = group_width.clone();
            move |_, _| View {
                element_width,
                group_width,
            }
        }));
        cx.update_window(window, |_, window, cx| window.draw(cx))
            .unwrap();

        let press = |cx: &mut TestAppContext, position: Point<Pixels>| {
            cx.update_window(window, |_, window, cx| {
                window.dispatch_event(
                    MouseDownEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.draw(cx);
            })
            .unwrap();
        };
        let release = |cx: &mut TestAppContext, position: Point<Pixels>| {
            cx.update_window(window, |_, window, cx| {
                window.dispatch_event(
                    MouseUpEvent {
                        position,
                        button: MouseButton::Left,
                        modifiers: Modifiers::default(),
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.draw(cx);
            })
            .unwrap();
        };

        // Inside the button, outside both 10px targets.
        press(cx, point(px(30.), px(30.)));
        assert_eq!(
            group_width.get(),
            px(30.),
            "group active style while pressed"
        );
        release(cx, point(px(30.), px(30.)));
        assert_eq!(group_width.get(), px(10.));

        press(cx, point(px(5.), px(5.)));
        assert_eq!(element_width.get(), px(20.), "active style while pressed");
        release(cx, point(px(5.), px(5.)));
        assert_eq!(element_width.get(), px(10.));
    }

    #[gpui::test]
    fn a_missed_release_does_not_start_a_drag_on_reentry(cx: &mut TestAppContext) {
        struct Row;

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("row")
                    .size(px(50.))
                    .on_drag((), |_, _, _, cx| cx.new(|_| crate::Empty))
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| Row);
        let cx = &mut cx;
        let left = MouseButton::Left;
        let inside = point(px(10.), px(10.));
        let moved = point(px(30.), px(30.));
        let outside = point(px(100.), px(100.));
        let exit = MouseExitEvent {
            position: point(px(-1.), px(10.)),
            pressed_button: Some(left),
            ..Default::default()
        };

        cx.simulate_mouse_down(inside, left, Modifiers::none());
        cx.simulate_event(exit.clone());
        cx.simulate_mouse_move(moved, None, Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));

        cx.simulate_mouse_down(outside, left, Modifiers::none());
        cx.simulate_mouse_move(moved, Some(left), Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.simulate_mouse_up(inside, left, Modifiers::none());

        cx.simulate_mouse_down(inside, left, Modifiers::none());
        cx.simulate_mouse_down(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_move(moved, Some(MouseButton::Right), Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.simulate_mouse_up(inside, MouseButton::Right, Modifiers::none());
        cx.simulate_event(exit);
        cx.simulate_mouse_move(point(px(-20.), px(10.)), Some(left), Modifiers::none());
        assert!(cx.update(|_, cx| cx.has_active_drag()));
    }

    #[gpui::test]
    fn a_missed_release_is_replaced_by_a_new_press_on_reentry(cx: &mut TestAppContext) {
        let (_, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        let left = MouseButton::Left;
        cx.simulate_event(MouseExitEvent {
            position: point(px(-1.), px(10.)),
            pressed_button: Some(left),
            ..Default::default()
        });

        // Окно не получило отпускания. Следующее нажатие начинается вне элемента,
        // прежде чем окно получит движение без зажатой кнопки.
        cx.simulate_mouse_down(point(px(100.), px(100.)), left, Modifiers::none());
        let inside = point(px(30.), px(30.));
        cx.simulate_mouse_move(inside, left, Modifiers::none());
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(painted.get(), (false, false));
        cx.simulate_mouse_up(inside, left, Modifiers::none());
    }

    #[gpui::test]
    fn a_missed_release_of_another_button_keeps_the_active_styles(cx: &mut TestAppContext) {
        let (_, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        let left = MouseButton::Left;
        let right = MouseButton::Right;
        let outside = point(px(100.), px(100.));
        cx.simulate_mouse_down(outside, right, Modifiers::none());
        cx.simulate_event(MouseExitEvent {
            position: point(px(-1.), px(10.)),
            pressed_button: Some(left),
            ..Default::default()
        });
        cx.simulate_mouse_down(outside, right, Modifiers::none());
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(painted.get(), (true, true));
        cx.simulate_mouse_up(outside, right, Modifiers::none());
        cx.simulate_mouse_up(outside, left, Modifiers::none());
    }

    #[gpui::test]
    fn a_missed_release_redraws_active_styles_after_a_held_button_reentry(cx: &mut TestAppContext) {
        let (_, mut cx, painted) = press_active_style_button(cx);
        let cx = &mut cx;
        let left = MouseButton::Left;
        let right = MouseButton::Right;
        let outside = point(px(100.), px(100.));
        cx.simulate_mouse_down(outside, right, Modifiers::none());
        cx.simulate_event(MouseExitEvent {
            position: point(px(-1.), px(10.)),
            pressed_button: Some(left),
            ..Default::default()
        });
        cx.simulate_mouse_move(outside, right, Modifiers::none());

        let platform = cx.platform_window();
        platform.simulate_frame_request(Default::default());
        cx.update(|window, _| {
            assert!(!window.pointer_outside());
            assert!(!window.invalidator.is_dirty());
        });
        assert_eq!(painted.get(), (true, true));

        platform.simulate_input(
            MouseDownEvent {
                position: outside,
                button: left,
                modifiers: Modifiers::none(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
        );
        let dirty = cx.update(|window, _| window.invalidator.is_dirty());
        platform.simulate_frame_request(Default::default());
        assert_eq!((dirty, painted.get()), (true, (false, false)));

        cx.simulate_mouse_up(outside, right, Modifiers::none());
        cx.simulate_mouse_up(outside, left, Modifiers::none());
    }

    #[gpui::test]
    fn drag_offset_is_measured_from_the_mouse_down_position(cx: &mut TestAppContext) {
        struct Preview(Rc<Cell<Point<Pixels>>>);

        impl Render for Preview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let origin = self.0.clone();
                canvas(
                    move |bounds, _, _| origin.set(bounds.origin),
                    |_, _, _, _| {},
                )
                .size(px(10.))
            }
        }

        struct View {
            offset: Rc<Cell<Point<Pixels>>>,
            preview_origin: Rc<Cell<Point<Pixels>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let offset = self.offset.clone();
                let preview_origin = self.preview_origin.clone();
                div().size_full().child(
                    div()
                        .id("item")
                        .ml(px(20.))
                        .mt(px(20.))
                        .size(px(100.))
                        .on_drag((), move |_, position, _, cx| {
                            offset.set(position);
                            cx.new(|_| Preview(preview_origin.clone()))
                        }),
                )
            }
        }

        let offset = Rc::new(Cell::new(Point::default()));
        let preview_origin = Rc::new(Cell::new(Point::default()));
        let (_, mut cx) = cx.add_window_view(|_, _| View {
            offset: offset.clone(),
            preview_origin: preview_origin.clone(),
        });
        let cx = &mut cx;
        cx.simulate_mouse_down(
            point(px(30.), px(40.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(
            point(px(60.), px(80.)),
            Some(MouseButton::Left),
            Modifiers::none(),
        );
        cx.run_frame();
        assert_eq!(offset.get(), point(px(10.), px(20.)));
        assert_eq!(preview_origin.get(), point(px(50.), px(60.)));
    }

    struct ContentSizedGrid;

    impl Render for ContentSizedGrid {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let widths = [px(100.), px(200.), px(50.)];
            div().size_full().child(
                div()
                    .w_full()
                    .grid()
                    .grid_cols_max_content(widths.len() as u16)
                    .children(widths.into_iter().enumerate().map(|(index, width)| {
                        div()
                            .debug_selector(move || format!("cell-{index}"))
                            .w(width)
                            .h(px(10.))
                    })),
            )
        }
    }

    #[gpui::test]
    fn grid_cols_max_content_sizes_columns_to_their_content(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| ContentSizedGrid);
        cx.update_window(window.into(), |_, window, cx| window.draw(cx))
            .unwrap();

        let mut bounds = |selector: &'static str| {
            cx.update_window(window.into(), |_, window, _| {
                window.rendered_frame.debug_bounds.get(selector).copied()
            })
            .unwrap()
            .unwrap_or_else(|| panic!("{selector} was not rendered"))
        };

        assert_eq!(bounds("cell-0").origin.x, px(0.));
        assert_eq!(bounds("cell-1").origin.x, px(100.));
        assert_eq!(bounds("cell-2").origin.x, px(300.));
    }

    #[gpui::test]
    fn group_drag_over_alone_styles_the_element(cx: &mut TestAppContext) {
        struct DropOverlay(Rc<Cell<usize>>);

        impl Render for DropOverlay {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let paints = self.0.clone();
                div().group("dropzone").size(px(100.)).child(
                    div()
                        .invisible()
                        .size_full()
                        .group_drag_over::<ExternalPaths>("dropzone", |style| style.visible())
                        .child(
                            canvas(|_, _, _| {}, move |_, _, _, _| paints.set(paints.get() + 1))
                                .size_full(),
                        ),
                )
            }
        }

        let paints = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view({
            let paints = paints.clone();
            |_, _| DropOverlay(paints)
        });
        let cx = &mut cx;
        cx.run_until_parked();
        assert_eq!(paints.get(), 0);

        cx.simulate_event(FileDropEvent::Entered {
            position: point(px(50.), px(50.)),
            paths: ExternalPaths(smallvec::smallvec!["file.txt".into()]),
        });
        cx.run_frame();
        assert!(paints.get() > 0);
    }

    #[gpui::test]
    fn group_drag_over_in_a_cached_view_clears_under_a_new_overlay(cx: &mut TestAppContext) {
        struct Target;

        impl Render for Target {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().group("dropzone").size_full().child(
                    div()
                        .size_full()
                        .group_drag_over::<ExternalPaths>("dropzone", |style| {
                            style.bg(crate::red())
                        }),
                )
            }
        }

        struct Root {
            target: crate::Entity<Target>,
            covered: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(100.))
                    .child(
                        crate::AnyView::from(self.target.clone())
                            .cached(crate::StyleRefinement::default().size_full()),
                    )
                    .when(self.covered, |this| {
                        this.child(div().absolute().top_0().left_0().size_full().occlude())
                    })
            }
        }

        let (root, mut cx) = cx.add_window_view(|_, cx| Root {
            target: cx.new(|_| Target),
            covered: false,
        });
        let cx = &mut cx;
        let highlighted = |window: &mut Window| {
            window
                .painted_quads()
                .iter()
                .any(|quad| quad.background.as_solid() == Some(crate::red()))
        };
        cx.simulate_event(FileDropEvent::Entered {
            position: point(px(50.), px(50.)),
            paths: ExternalPaths(smallvec::smallvec!["file.txt".into()]),
        });
        cx.run_frame();
        assert!(cx.update(|window, _| highlighted(window)));

        // The overlay appears while the pointer does not move.
        root.update(cx, |root, cx| {
            root.covered = true;
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        cx.update(|window, cx| {
            window.run_next_frame_callbacks(cx);
        });
        cx.run_frame();
        cx.run_until_parked();
        assert!(!cx.update(|window, _| highlighted(window)));
    }

    #[gpui::test]
    fn scrolling_to_a_target_leaves_the_axis_that_does_not_scroll(cx: &mut TestAppContext) {
        struct Page {
            handle: ScrollHandle,
            anchor: ScrollAnchor,
        }

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("page")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.handle)
                    .child(div().w(px(300.)).h(px(80.)))
                    .child(
                        div().pl(px(25.)).child(
                            div()
                                .id("target")
                                .anchor_scroll(Some(self.anchor.clone()))
                                .h(px(10.)),
                        ),
                    )
                    .child(div().h(px(200.)))
            }
        }

        let handle = ScrollHandle::new();
        let anchor = ScrollAnchor::for_handle(handle.clone());
        let (_, mut cx) = cx.add_window_view(|_, _| Page {
            handle: handle.clone(),
            anchor: anchor.clone(),
        });
        let cx = &mut cx;
        let platform = cx.platform_window();
        cx.update(|window, cx| anchor.scroll_to(window, cx));
        platform.simulate_frame_request(Default::default());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(handle.offset(), point(px(0.), px(-80.)));

        let cx = &mut cx.add_empty_window();
        let handle = ScrollHandle::new();
        handle.scroll_to_top_of_item(2);
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, cx| {
            let item = || div().flex_none().w(px(60.));
            let strip = div()
                .id("strip")
                .size_full()
                .flex()
                .overflow_x_scroll()
                .track_scroll(&handle)
                .child(item().h(px(150.)))
                .child(item())
                .child(item().mt(px(20.)).h(px(50.)));
            ScrollView::wrap(strip, cx)
        });
        assert_eq!(handle.offset(), point(px(-80.), px(0.)));
    }

    #[gpui::test]
    fn scrolling_to_a_target_redraws_only_when_the_offset_moves(cx: &mut TestAppContext) {
        struct Page {
            handle: ScrollHandle,
            anchor: ScrollAnchor,
            renders: Rc<Cell<usize>>,
        }

        impl Render for Page {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                div()
                    .id("page")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.handle)
                    .child(div().h(px(80.)))
                    .child(
                        div()
                            .id("target")
                            .anchor_scroll(Some(self.anchor.clone()))
                            .debug_selector(|| "target".into())
                            .h(px(10.)),
                    )
                    .child(div().h(px(40.)))
            }
        }

        let handle = ScrollHandle::new();
        let anchor = ScrollAnchor::for_handle(handle.clone());
        let renders = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| Page {
            handle: handle.clone(),
            anchor: anchor.clone(),
            renders: renders.clone(),
        });
        let cx = &mut cx;
        let scroll_to_target = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| anchor.scroll_to(window, cx));
            cx.update(|window, cx| window.run_next_frame_callbacks(cx));
            cx.run_until_parked();
        };

        // The page ends 30px below the viewport, so the target cannot reach the top.
        scroll_to_target(cx);
        cx.run_frame();
        assert_eq!(cx.debug_bounds("target").unwrap().top(), px(50.));
        assert_eq!(handle.offset().y, px(-30.));

        let renders_after_scrolling = renders.get();
        scroll_to_target(cx);
        assert_eq!(renders.get(), renders_after_scrolling);
    }

    #[gpui::test]
    fn hidden_scroll_container_keeps_its_position(cx: &mut TestAppContext) {
        struct Panel {
            handle: ScrollHandle,
            tracked: bool,
            hidden: bool,
        }

        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    div()
                        .id("panel")
                        .size(px(100.))
                        .overflow_scroll()
                        .when(self.tracked, |panel| panel.track_scroll(&self.handle))
                        .when(self.hidden, |panel| panel.hidden())
                        .child(div().size(px(400.)).debug_selector(|| "content".into())),
                )
            }
        }

        for tracked in [false, true] {
            let handle = ScrollHandle::new();
            let (panel, mut cx) = cx.add_window_view(|_, _| Panel {
                handle: handle.clone(),
                tracked,
                hidden: false,
            });
            let cx = &mut cx;
            scroll_content(
                cx,
                ScrollDelta::Pixels(point(px(-30.), px(0.))),
                TouchPhase::Moved,
            );
            let scrolled = scroll_content(
                cx,
                ScrollDelta::Pixels(point(px(0.), px(-60.))),
                TouchPhase::Moved,
            );
            assert_eq!(scrolled, point(px(-30.), px(-60.)));
            let mut set_hidden = |hidden| {
                panel.update(cx, |panel, cx| {
                    panel.hidden = hidden;
                    cx.notify();
                });
                cx.run_until_parked_with_frame();
                cx.debug_bounds("content").map(|bounds| bounds.origin)
            };
            set_hidden(true);
            assert_eq!(set_hidden(false), Some(scrolled), "tracked: {tracked}");
            if tracked {
                set_hidden(true);
                assert_eq!(handle.max_offset(), Point::default());
                handle.scroll_to_bottom();
                set_hidden(true);
                assert_eq!(set_hidden(false), Some(point(px(-30.), px(-300.))));
            }
        }
    }

    #[gpui::test]
    fn last_scroll_request_before_a_draw_wins(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let column = ScrollColumn {
            height: px(40.),
            ..Default::default()
        };
        let handle = &column.handle;
        let rows = [px(30.); 5];
        handle.scroll_to_bottom();
        handle.scroll_to_item(0);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(0.));
        handle.scroll_to_bottom();
        handle.scroll_to_top_of_item(1);
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-30.));
        handle.scroll_to_item(5);
        handle.scroll_to_bottom();
        column.draw(cx, &rows);
        assert_eq!(handle.offset().y, px(-110.));
        // The bottom replaced the request for a row that did not exist yet.
        column.draw(cx, &[px(30.); 7]);
        assert_eq!(handle.offset().y, px(-110.));
    }

    #[gpui::test]
    fn consolidated_mouse_listeners_keep_listener_count_bounded(cx: &mut TestAppContext) {
        struct ClickableRow {
            focus: FocusHandle,
        }

        impl Render for ClickableRow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("row")
                    .size(px(40.))
                    .hover(|style| style.opacity(0.5))
                    .track_focus(&self.focus)
                    .on_click(|_, _, _| {})
            }
        }

        struct HoverGroupRow;

        impl Render for HoverGroupRow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().group("row").size(px(40.)).child(
                    div()
                        .id("icon")
                        .size(px(20.))
                        .hover(|style| style.opacity(0.5))
                        .group_hover("row", |style| style.opacity(0.8))
                        .on_hover(|_, _, _| {}),
                )
            }
        }

        struct ClickAndDrop;

        impl Render for ClickAndDrop {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("target")
                    .size(px(40.))
                    .on_click(|_, _, _| {})
                    .on_drop::<()>(|_, _, _| {})
            }
        }

        struct AnonymousGroupHover;

        impl Render for AnonymousGroupHover {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().group("row").size(px(40.)).child(
                    div()
                        .size(px(20.))
                        .group_hover("row", |style| style.opacity(0.8)),
                )
            }
        }

        let (_, mut cx_row) = cx.add_window_view(|_, cx| ClickableRow {
            focus: cx.focus_handle(),
        });
        let cx_row = &mut cx_row;
        let row_listeners = cx_row.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        assert_eq!(row_listeners, 3);

        let (_, mut cx_hover) = cx.add_window_view(|_, _| HoverGroupRow);
        let cx_hover = &mut cx_hover;
        let hover_listeners = cx_hover.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        assert_eq!(hover_listeners, 1);

        let (_, mut cx_drop) = cx.add_window_view(|_, _| ClickAndDrop);
        let cx_drop = &mut cx_drop;
        let drop_listeners = cx_drop.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        assert_eq!(drop_listeners, 2);

        let (_, mut cx_anon) = cx.add_window_view(|_, _| AnonymousGroupHover);
        let cx_anon = &mut cx_anon;
        let anon_listeners = cx_anon.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        assert_eq!(anon_listeners, 1);
    }

    #[gpui::test]
    fn merged_mouse_down_focus_respects_prevent_default(cx: &mut TestAppContext) {
        struct View {
            parent_focus: FocusHandle,
            child_focus: FocusHandle,
            guarded_focus: FocusHandle,
            guarded_clicks: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let guarded_clicks = self.guarded_clicks.clone();
                div()
                    .id("parent")
                    .size(px(100.))
                    .track_focus(&self.parent_focus)
                    .child(
                        div()
                            .id("child")
                            .size(px(40.))
                            .track_focus(&self.child_focus)
                            .on_click(|_, _, _| {}),
                    )
                    .child(
                        div()
                            .id("guarded")
                            .size(px(40.))
                            .track_focus(&self.guarded_focus)
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.prevent_default();
                            })
                            .on_click(move |_, _, _| {
                                guarded_clicks.set(guarded_clicks.get() + 1);
                            }),
                    )
            }
        }

        let guarded_clicks = Rc::new(Cell::new(0));
        let (view, mut cx) = cx.add_window_view(|_, cx| View {
            parent_focus: cx.focus_handle(),
            child_focus: cx.focus_handle(),
            guarded_focus: cx.focus_handle(),
            guarded_clicks: guarded_clicks.clone(),
        });
        let cx = &mut cx;
        let (parent_focus, child_focus, guarded_focus) = view.read_with(cx, |v, _| {
            (
                v.parent_focus.clone(),
                v.child_focus.clone(),
                v.guarded_focus.clone(),
            )
        });

        cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
        cx.update(|window, _| {
            assert!(child_focus.is_focused(window));
            assert!(!parent_focus.is_focused(window));
        });

        cx.simulate_click(point(px(10.), px(55.)), Modifiers::none());
        cx.update(|window, _| {
            assert_eq!(guarded_clicks.get(), 1);
            assert!(!guarded_focus.is_focused(window));
            assert!(child_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn merged_mouse_up_handles_click_active_state_and_drop(cx: &mut TestAppContext) {
        struct DragPreview;

        impl Render for DragPreview {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size(px(10.))
            }
        }

        struct View {
            active_width: Rc<Cell<Pixels>>,
            clicks: Rc<Cell<usize>>,
            drops: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let active_width = self.active_width.clone();
                let clicks = self.clicks.clone();
                let drops = self.drops.clone();
                div()
                    .size(px(120.))
                    .child(
                        div()
                            .id("source")
                            .size(px(40.))
                            .on_drag((), |_, _, _, cx| cx.new(|_| DragPreview)),
                    )
                    .child(
                        div()
                            .id("target")
                            .size(px(40.))
                            .active(|style| style.size(px(60.)))
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                            .on_drop::<()>(move |_, _, _| drops.set(drops.get() + 1))
                            .child(canvas(
                                move |bounds, _, _| active_width.set(bounds.size.width),
                                |_, _, _, _| {},
                            )),
                    )
            }
        }

        let active_width = Rc::new(Cell::new(px(0.)));
        let clicks = Rc::new(Cell::new(0));
        let drops = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| View {
            active_width: active_width.clone(),
            clicks: clicks.clone(),
            drops: drops.clone(),
        });
        let cx = &mut cx;

        let target = point(px(10.), px(55.));
        cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::none());
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(active_width.get(), px(60.));

        // Releasing another button clears active state while keeping the left click pending.
        cx.simulate_mouse_down(target, MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Right, Modifiers::none());
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(active_width.get(), px(40.));
        assert_eq!(clicks.get(), 0);

        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert_eq!(clicks.get(), 1);
        assert_eq!(drops.get(), 0);

        // Dragging from source onto target fires the drop handler without clicking target.
        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(target, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
        assert_eq!(clicks.get(), 1);
        assert_eq!(drops.get(), 1);
    }

    #[gpui::test]
    fn nested_same_name_group_hover_tracks_outer_group_and_standalone_keeps_self(
        cx: &mut TestAppContext,
    ) {
        struct NestedView {
            renders: Rc<Cell<usize>>,
            anon_color: Rc<Cell<crate::Hsla>>,
            id_width: Rc<Cell<Pixels>>,
            id_color: Rc<Cell<crate::Hsla>>,
            active_width: Rc<Cell<Pixels>>,
        }

        impl Render for NestedView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let anon_color = self.anon_color.clone();
                let id_width = self.id_width.clone();
                let id_color = self.id_color.clone();
                let active_width = self.active_width.clone();
                div()
                    .ml(px(20.))
                    .mt(px(20.))
                    .group("row")
                    .size(px(100.))
                    .child(
                        div()
                            .group("row")
                            .size(px(20.))
                            .text_color(crate::blue())
                            .group_hover("row", |style| style.text_color(crate::red()))
                            .child(
                                canvas(
                                    |_, _, _| {},
                                    move |_, _, window, _| {
                                        anon_color.set(window.text_style().color)
                                    },
                                )
                                .size_full(),
                            ),
                    )
                    .child(
                        div()
                            .id("inner")
                            .group("row")
                            .size(px(20.))
                            .text_color(crate::blue())
                            .group_hover("row", |style| style.w(px(40.)).text_color(crate::red()))
                            .child(
                                canvas(
                                    move |bounds, _, _| id_width.set(bounds.size.width),
                                    move |_, _, window, _| id_color.set(window.text_style().color),
                                )
                                .size_full(),
                            ),
                    )
                    .child(
                        div()
                            .id("pressed")
                            .group("row")
                            .size(px(20.))
                            .group_active("row", |style| style.w(px(40.)))
                            .child(
                                canvas(
                                    move |bounds, _, _| active_width.set(bounds.size.width),
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                    )
            }
        }

        let renders = Rc::new(Cell::new(0));
        let anon_color = Rc::new(Cell::new(crate::Hsla::default()));
        let id_width = Rc::new(Cell::new(px(0.)));
        let id_color = Rc::new(Cell::new(crate::Hsla::default()));
        let active_width = Rc::new(Cell::new(px(0.)));
        let (_, mut cx_nested) = cx.add_window_view(|_, _| NestedView {
            renders: renders.clone(),
            anon_color: anon_color.clone(),
            id_width: id_width.clone(),
            id_color: id_color.clone(),
            active_width: active_width.clone(),
        });
        let cx_nested = &mut cx_nested;

        assert_eq!(anon_color.get(), crate::blue());
        assert_eq!(id_width.get(), px(20.));
        assert_eq!(id_color.get(), crate::blue());
        assert_eq!(active_width.get(), px(20.));

        // Move into the outer group, outside all inner elements.
        let outer_only = point(px(100.), px(100.));
        let renders_before = renders.get();
        cx_nested.simulate_mouse_move(outer_only, None, Modifiers::none());
        cx_nested.run_frame();
        assert!(renders.get() > renders_before);
        assert_eq!(anon_color.get(), crate::red());
        assert_eq!(id_width.get(), px(40.));
        assert_eq!(id_color.get(), crate::red());

        cx_nested.simulate_mouse_down(outer_only, MouseButton::Left, Modifiers::none());
        cx_nested.run_frame();
        assert_eq!(active_width.get(), px(40.));
        cx_nested.simulate_mouse_up(outer_only, MouseButton::Left, Modifiers::none());
        cx_nested.run_frame();
        assert_eq!(active_width.get(), px(20.));

        // Leave the outer group.
        cx_nested.simulate_mouse_move(point(px(5.), px(5.)), None, Modifiers::none());
        cx_nested.run_frame();
        assert_eq!(anon_color.get(), crate::blue());
        assert_eq!(id_width.get(), px(20.));
        assert_eq!(id_color.get(), crate::blue());

        // Standalone element declaring its own group without an outer group still tracks itself.
        struct StandaloneView {
            width: Rc<Cell<Pixels>>,
        }

        impl Render for StandaloneView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let width = self.width.clone();
                div()
                    .ml(px(20.))
                    .mt(px(20.))
                    .id("solo")
                    .group("row")
                    .size(px(20.))
                    .group_hover("row", |style| style.w(px(40.)))
                    .child(
                        canvas(
                            move |bounds, _, _| width.set(bounds.size.width),
                            |_, _, _, _| {},
                        )
                        .size_full(),
                    )
            }
        }

        let solo_width = Rc::new(Cell::new(px(0.)));
        let (_, mut cx_solo) = cx.add_window_view(|_, _| StandaloneView {
            width: solo_width.clone(),
        });
        let cx_solo = &mut cx_solo;
        assert_eq!(solo_width.get(), px(20.));
        cx_solo.simulate_mouse_move(point(px(30.), px(30.)), None, Modifiers::none());
        cx_solo.run_frame();
        assert_eq!(solo_width.get(), px(40.));
        cx_solo.simulate_mouse_move(point(px(5.), px(5.)), None, Modifiers::none());
        cx_solo.run_frame();
        assert_eq!(solo_width.get(), px(20.));
    }

    #[gpui::test]
    fn group_hover_notifies_when_painted_state_differs_from_stored_state(cx: &mut TestAppContext) {
        struct OscillatingGroupView {
            with_on_hover: bool,
            renders: Rc<Cell<usize>>,
            painted_color: Rc<Cell<crate::Hsla>>,
        }

        impl Render for OscillatingGroupView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.renders.set(self.renders.get() + 1);
                let painted_color = self.painted_color.clone();
                div().flex().child(
                    div().ml(px(20.)).mt(px(20.)).group("row").child(
                        div()
                            .id("inner")
                            .w(px(100.))
                            .h(px(40.))
                            .text_color(crate::blue())
                            .group_hover("row", |style| style.w(px(20.)).text_color(crate::red()))
                            .when(self.with_on_hover, |el| el.on_hover(|_, _, _| {}))
                            .child(
                                canvas(
                                    |_, _, _| {},
                                    move |_, _, window, _| {
                                        painted_color.set(window.text_style().color)
                                    },
                                )
                                .size_full(),
                            ),
                    ),
                )
            }
        }

        for with_on_hover in [false, true] {
            let renders = Rc::new(Cell::new(0));
            let painted_color = Rc::new(Cell::new(crate::Hsla::default()));
            let (_, mut cx_view) = cx.add_window_view(|_, _| OscillatingGroupView {
                with_on_hover,
                renders: renders.clone(),
                painted_color: painted_color.clone(),
            });
            let cx_view = &mut cx_view;

            // Hover at x=80 (inside 100px [20, 120], outside 20px [20, 40]). After
            // MAX_HOVER_CORRECTIONS retries the layout stays at 20px (stored hover_state.group ==
            // true) while paint sees the pointer outside the 20px group (painted_group_hovered ==
            // false).
            cx_view.simulate_mouse_move(point(px(80.), px(40.)), None, Modifiers::none());
            cx_view.run_frame();
            assert_eq!(
                painted_color.get(),
                crate::blue(),
                "with_on_hover={with_on_hover}"
            );

            // Moving into the 20px group makes group_hovered == true, matching the stale stored
            // state but differing from painted_group_hovered, so a repaint must occur.
            let renders_before = renders.get();
            cx_view.simulate_mouse_move(point(px(30.), px(40.)), None, Modifiers::none());
            cx_view.run_frame();
            assert!(
                renders.get() > renders_before,
                "expected repaint when painted_group_hovered changed (with_on_hover={with_on_hover})"
            );
            assert_eq!(
                painted_color.get(),
                crate::red(),
                "with_on_hover={with_on_hover}"
            );
        }
    }

    #[gpui::test]
    fn stateless_identified_elements_skip_element_state_and_active_listeners(
        cx: &mut TestAppContext,
    ) {
        struct View {
            focus: FocusHandle,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size(px(200.))
                    .child(div().id("plain").size(px(20.)))
                    .child(
                        div()
                            .id("cursor-group")
                            .size(px(20.))
                            .cursor_pointer()
                            .group("g"),
                    )
                    .child(
                        div()
                            .id("focus-drop")
                            .size(px(40.))
                            .track_focus(&self.focus)
                            .on_drop::<()>(|_, _, _| {}),
                    )
                    .child(
                        div()
                            .id("hover-only")
                            .size(px(20.))
                            .hover(|style| style.opacity(0.5)),
                    )
                    .child(canvas(
                        |_, _, _| (),
                        |_, _, window, _| {
                            for id in ["plain", "cursor-group", "focus-drop"] {
                                window.with_global_id(id.into(), |global_id, window| {
                                    window.with_existing_state_mut::<InteractiveElementState, _>(
                                        Some(global_id),
                                        |state, _| {
                                            assert!(state.is_none(), "{id} allocated state");
                                        },
                                    );
                                });
                            }
                            window.with_global_id("hover-only".into(), |global_id, window| {
                                window.with_existing_state_mut::<InteractiveElementState, _>(
                                    Some(global_id),
                                    |state, _| {
                                        let state = state.expect("hover-only needs state");
                                        assert!(state.active_press.is_none());
                                    },
                                );
                            });
                        },
                    ))
            }
        }

        let focus = Rc::new(RefCell::new(None));
        let focus_slot = focus.clone();
        let (_, mut cx) = cx.add_window_view(|_, cx| {
            let handle = cx.focus_handle();
            *focus_slot.borrow_mut() = Some(handle.clone());
            View { focus: handle }
        });
        let cx = &mut cx;
        let focus = focus.borrow().clone().unwrap();

        let (state_count, listener_count) = cx.update(|window, cx| {
            window.draw(cx);
            (
                window.rendered_frame.element_states.len(),
                window.rendered_frame.records.count_mouse_listeners(),
            )
        });
        assert_eq!(state_count, 1);
        assert_eq!(listener_count, 3);

        cx.simulate_click(point(px(20.), px(60.)), Modifiers::default());
        cx.update(|window, _| {
            assert!(focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn removing_tooltip_still_clears_existing_element_state_tooltip(cx: &mut TestAppContext) {
        struct TooltipView {
            with_tooltip: bool,
            active_tooltip_present: Rc<Cell<Option<bool>>>,
        }

        impl Render for TooltipView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut el = div().id("tip-target").size(px(40.));
                if self.with_tooltip {
                    el = el.tooltip(|_, cx| cx.new(|_| TooltipText).into());
                }
                let active_tooltip_present = self.active_tooltip_present.clone();
                div().child(el).child(canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        window.with_global_id("tip-target".into(), |global_id, window| {
                            window.with_existing_state_mut::<InteractiveElementState, _>(
                                Some(global_id),
                                |state, _| {
                                    active_tooltip_present
                                        .set(state.map(|state| state.active_tooltip.is_some()));
                                },
                            );
                        });
                    },
                ))
            }
        }

        struct TooltipText;

        impl Render for TooltipText {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().child("tip")
            }
        }

        let active_tooltip_present = Rc::new(Cell::new(None));
        let (view, mut cx) = cx.add_window_view(|_, _| TooltipView {
            with_tooltip: true,
            active_tooltip_present: active_tooltip_present.clone(),
        });
        let cx = &mut cx;
        cx.simulate_mouse_move(point(px(20.), px(20.)), None, Modifiers::none());
        cx.advance_clock(Duration::from_secs(1));
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(active_tooltip_present.get(), Some(true));

        view.update(cx, |view, cx| {
            view.with_tooltip = false;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx));
        assert_eq!(active_tooltip_present.get(), Some(false));
    }

    #[gpui::test]
    fn extra_and_aria_fields_allocate_lazily_without_allocating_for_hot_handlers(cx: &mut App) {
        let mut outside = div().id("outside").group("g");
        assert!(matches!(
            outside
                .interactivity()
                .interactive()
                .and_then(|interactive| interactive.extra.as_ref()),
            Some(ElementBox::Heap(_))
        ));

        let scope = crate::window::ElementArenaScope::enter(&cx.element_arena);
        let mut hot = div()
            .id("hot")
            .hover(|s| s.bg(crate::red()))
            .on_click(|_, _, _| {})
            .on_mouse_move(|_, _, _| {})
            .tab_index(1)
            .tab_group();
        let hot_interactivity = hot.interactivity();
        let hot_interactive = hot_interactivity.interactive().unwrap();
        assert!(hot_interactive.extra.is_none());
        assert!(hot_interactive.aria.is_none());

        let mut cold = div()
            .id("cold")
            .group("row")
            .focus(|s| s.bg(crate::blue()))
            .role(accesskit::Role::Button)
            .on_a11y_action(accesskit::Action::Click, |_, _, _| {});
        let cold_interactivity = cold.interactivity();
        let cold_interactive = cold_interactivity.interactive().unwrap();
        assert!(matches!(cold_interactive.extra, Some(ElementBox::Arena(_))));
        assert!(matches!(cold_interactive.aria, Some(ElementBox::Arena(_))));

        drop(scope);
        assert_eq!(
            outside
                .interactivity()
                .extra()
                .and_then(|e| e.group.as_deref()),
            Some("g")
        );
    }

    #[gpui::test]
    fn clipped_out_row_hover_and_click_work_after_scrolling_into_view(cx: &mut TestAppContext) {
        struct ListView {
            scroll_handle: ScrollHandle,
            clicked: Rc<Cell<Option<usize>>>,
        }

        impl Render for ListView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("scroller")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .children((0..20usize).map(|ix| {
                        let clicked = self.clicked.clone();
                        div()
                            .id(("row", ix))
                            .h(px(25.))
                            .w_full()
                            .bg(crate::rgb(0x111111))
                            .hover(|s| s.bg(crate::red()))
                            .on_click(move |_, _, _| clicked.set(Some(ix)))
                    }))
            }
        }

        let scroll_handle = ScrollHandle::new();
        let clicked = Rc::new(Cell::new(None));
        let (_, mut cx) = cx.add_window_view(|_, _| ListView {
            scroll_handle: scroll_handle.clone(),
            clicked: clicked.clone(),
        });

        let initial_listeners = cx.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.records.count_mouse_listeners()
        });
        // Only the ~4 visible rows (plus scroll container) should register hover/click listeners.
        assert!(
            initial_listeners < 20,
            "expected clipped-out rows to omit root mouse listeners, got {initial_listeners}"
        );

        // Scroll row 12 (y = 300..325) into the top of the 100px viewport.
        scroll_handle.set_offset(point(px(0.), px(-300.)));
        cx.update(|window, cx| window.draw(cx));

        let target = point(px(20.), px(10.));
        cx.simulate_mouse_move(target, None, Modifiers::none());
        let has_red_quad = cx.update(|window, cx| {
            window.draw(cx);
            window
                .rendered_frame
                .scene
                .quads
                .iter()
                .any(|quad| quad.background == crate::red().into())
        });
        assert!(has_red_quad, "scrolled-in row did not apply hover style");

        cx.simulate_click(target, Modifiers::none());
        assert_eq!(clicked.get(), Some(12));
    }

    #[gpui::test]
    fn scrolling_pressed_or_hovered_row_offscreen_still_clears_state(cx: &mut TestAppContext) {
        struct ListView {
            scroll_handle: ScrollHandle,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for ListView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                div()
                    .id("scroller")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(
                        div()
                            .id("row-0")
                            .h(px(25.))
                            .w_full()
                            .bg(crate::rgb(0x111111))
                            .hover(|s| s.bg(crate::green()))
                            .active(|s| s.bg(crate::red()))
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
                    .child(div().h(px(400.)).w_full())
            }
        }

        let scroll_handle = ScrollHandle::new();
        let clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| ListView {
            scroll_handle: scroll_handle.clone(),
            clicks: clicks.clone(),
        });
        cx.update(|window, cx| window.draw(cx));

        // Hover and press row-0 while visible.
        let pos = point(px(10.), px(10.));
        cx.simulate_mouse_move(pos, None, Modifiers::none());
        cx.simulate_mouse_down(pos, MouseButton::Left, Modifiers::none());
        let is_active = cx.update(|window, cx| {
            window.draw(cx);
            window
                .rendered_frame
                .scene
                .quads
                .iter()
                .any(|quad| quad.background == crate::red().into())
        });
        assert!(is_active, "row should show active style while pressed");

        // Scroll row-0 completely off-screen, redraw, then release the mouse button.
        scroll_handle.set_offset(point(px(0.), px(-200.)));
        cx.update(|window, cx| window.draw(cx));
        cx.simulate_mouse_up(pos, MouseButton::Left, Modifiers::none());

        // Scroll back: active style must be cleared and no click should have fired while off-screen.
        scroll_handle.set_offset(point(px(0.), px(0.)));
        cx.simulate_mouse_move(point(px(90.), px(90.)), None, Modifiers::none());
        let has_red_or_green = cx.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.scene.quads.iter().any(|quad| {
                quad.background == crate::red().into() || quad.background == crate::green().into()
            })
        });
        assert!(
            !has_red_or_green,
            "active/hover state should have cleared after scrolling off-screen"
        );
        assert_eq!(clicks.get(), 0);
    }

    #[gpui::test]
    fn clipped_out_focused_row_still_activates_on_enter(cx: &mut TestAppContext) {
        struct ListView {
            scroll_handle: ScrollHandle,
            focus_handle: FocusHandle,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for ListView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                div()
                    .id("scroller")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().h(px(300.)).w_full())
                    .child(
                        div()
                            .id("offscreen-button")
                            .track_focus(&self.focus_handle)
                            .h(px(25.))
                            .w_full()
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
            }
        }

        let scroll_handle = ScrollHandle::new();
        let clicks = Rc::new(Cell::new(0));
        let (view, mut cx) = cx.add_window_view(|_, cx| ListView {
            scroll_handle,
            focus_handle: cx.focus_handle(),
            clicks: clicks.clone(),
        });
        let focus_handle = view.read_with(&cx, |view, _| view.focus_handle.clone());
        cx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.draw(cx);
        });

        cx.simulate_keystrokes("enter");
        assert_eq!(clicks.get(), 1);
    }

    #[gpui::test]
    fn cached_view_rows_keep_hover_and_click_when_scrolled_into_view(cx: &mut TestAppContext) {
        struct RowList {
            clicked: Rc<Cell<Option<usize>>>,
        }

        impl Render for RowList {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w_full().children((0..12usize).map(|ix| {
                    let clicked = self.clicked.clone();
                    div()
                        .id(("cached-row", ix))
                        .h(px(25.))
                        .w_full()
                        .bg(crate::rgb(0x111111))
                        .hover(|s| s.bg(crate::red()))
                        .on_click(move |_, _, _| clicked.set(Some(ix)))
                }))
            }
        }

        struct Container {
            scroll_handle: ScrollHandle,
            rows: Entity<RowList>,
        }

        impl Render for Container {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .id("scroller")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(
                        crate::AnyView::from(self.rows.clone())
                            .cached(StyleRefinement::default().w_full().h(px(300.))),
                    )
            }
        }

        let scroll_handle = ScrollHandle::new();
        let clicked = Rc::new(Cell::new(None));
        let rows = cx.new(|_| RowList {
            clicked: clicked.clone(),
        });
        let (_, mut cx) = cx.add_window_view(|_, _| Container {
            scroll_handle: scroll_handle.clone(),
            rows,
        });
        cx.update(|window, cx| window.draw(cx));

        // Scroll row 8 (y = 200..225) into view without re-rendering RowList.
        scroll_handle.set_offset(point(px(0.), px(-200.)));
        cx.update(|window, cx| window.draw(cx));

        let target = point(px(20.), px(10.));
        cx.simulate_mouse_move(target, None, Modifiers::none());
        let has_red_quad = cx.update(|window, cx| {
            window.draw(cx);
            window
                .rendered_frame
                .scene
                .quads
                .iter()
                .any(|quad| quad.background == crate::red().into())
        });
        assert!(has_red_quad, "cached row did not apply hover after scroll");

        cx.simulate_click(target, Modifiers::none());
        assert_eq!(clicked.get(), Some(8));
    }

    #[gpui::test]
    fn clipped_out_on_mouse_down_out_still_fires(cx: &mut TestAppContext) {
        struct View {
            scroll_handle: ScrollHandle,
            outside_clicks: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let outside_clicks = self.outside_clicks.clone();
                div()
                    .id("scroller")
                    .size(px(100.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().h(px(300.)).w_full())
                    .child(
                        div()
                            .id("offscreen-popover")
                            .h(px(25.))
                            .w_full()
                            .on_mouse_down_out(move |_, _, _| {
                                outside_clicks.set(outside_clicks.get() + 1)
                            }),
                    )
            }
        }

        let outside_clicks = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| View {
            scroll_handle: ScrollHandle::new(),
            outside_clicks: outside_clicks.clone(),
        });
        cx.update(|window, cx| window.draw(cx));

        cx.simulate_mouse_down(
            point(px(10.), px(10.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        assert_eq!(outside_clicks.get(), 1);
    }

    #[test]
    fn uniform_visible_rows_never_returns_inverted_range() {
        let children = UniformChildBounds::new(
            Bounds::new(point(px(0.), px(0.)), size(px(100.), px(0.02))),
            5,
            px(0.),
            px(0.01),
            false,
            PrecisePixels::from(px(0.09)),
        );
        let range = children.visible_rows(PrecisePixels::from(px(-0.09)));
        assert!(range.start <= range.end, "inverted range: {range:?}");
    }

    #[gpui::test]
    fn uniform_list_can_slice_rows_in_a_tiny_viewport(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(32.));
        let row = px(1. / 32.);
        for flipped in [false, true] {
            let handle = UniformListScrollHandle::new();
            handle.scroll_to_bottom();
            cx.draw(Point::default(), size(px(100.), row), |_, cx| {
                let rows = [row; 5];
                let list = uniform_list("rows", rows.len(), move |range, _, _| {
                    rows[range].iter().map(|height| div().h(*height)).collect()
                })
                .track_scroll(&handle)
                .y_flipped(flipped)
                .size_full();
                ScrollView::wrap(list, cx)
            });
            assert_eq!(handle.is_scrolled_to_end(), Some(true));
        }
    }

    #[gpui::test]
    fn group_drag_over_in_a_group_of_the_same_name_follows_the_outer_one(cx: &mut TestAppContext) {
        struct DraggedItem;
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .id("source")
                            .size(px(20.))
                            .on_drag(DraggedItem, |_, _, _, cx| cx.new(|_| crate::Empty)),
                    )
                    .child(
                        div().size(px(100.)).group("target").child(
                            div()
                                .size(px(50.))
                                .bg(crate::red())
                                .group("target")
                                .group_drag_over::<DraggedItem>("target", |style| {
                                    style.bg(crate::blue())
                                }),
                        ),
                    )
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        let left = crate::MouseButton::Left;
        cx.simulate_mouse_down(point(px(5.), px(5.)), left, Modifiers::none());
        for (position, color) in [
            (point(px(200.), px(200.)), crate::red()),
            (point(px(80.), px(100.)), crate::blue()),
            (point(px(25.), px(45.)), crate::blue()),
            (point(px(200.), px(200.)), crate::red()),
        ] {
            cx.simulate_mouse_move(position, left, Modifiers::none());
            cx.update(|window, cx| {
                assert!(cx.has_active_drag());
                window.refresh();
                window.draw(cx);
                let quads = window.painted_quads();
                assert_eq!(quads.len(), 1);
                assert_eq!(quads[0].background, color.into(), "at {position:?}");
            });
        }
    }

    #[gpui::test]
    fn on_pinch_fires_after_keyboard_input_and_respects_occlusion(cx: &mut TestAppContext) {
        struct PinchView {
            deltas: Rc<RefCell<Vec<f32>>>,
        }

        impl Render for PinchView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let deltas = self.deltas.clone();
                div()
                    .relative()
                    .size(px(100.))
                    .on_pinch(move |event, _, _| {
                        deltas.borrow_mut().push(event.delta);
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(50.))
                            .top_0()
                            .size(px(50.))
                            .occlude(),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(50.))
                            .top(px(50.))
                            .size(px(50.))
                            .block_mouse_except_scroll(),
                    )
            }
        }

        let deltas = Rc::new(RefCell::new(Vec::new()));
        let window = AnyWindowHandle::from(cx.add_window({
            let deltas = deltas.clone();
            move |_, _| PinchView { deltas }
        }));

        cx.update_window(window, |_, window, cx| {
            window.draw(cx);
        })
        .unwrap();

        // Switch input modality to keyboard before pinching without moving the mouse.
        key_down(cx, window, "a");

        let pinch_at = |position: Point<Pixels>, delta: f32| {
            PinchEvent {
                position,
                delta,
                modifiers: Modifiers::default(),
                phase: TouchPhase::Moved,
                ..Default::default()
            }
            .to_platform_input()
        };

        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(pinch_at(point(px(20.), px(20.)), 0.25), cx);
            window.dispatch_event(pinch_at(point(px(75.), px(20.)), 0.5), cx);
            window.dispatch_event(pinch_at(point(px(75.), px(75.)), 0.75), cx);
        })
        .unwrap();

        assert_eq!(*deltas.borrow(), [0.25]);
    }

    #[gpui::test]
    fn a_drop_reaches_every_matching_listener_and_removes_the_preview(cx: &mut TestAppContext) {
        struct DraggedItem;
        struct OtherItem;
        struct View {
            accepts_drop: bool,
            log: Rc<RefCell<Vec<&'static str>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                struct Preview;
                impl Render for Preview {
                    fn render(
                        &mut self,
                        _: &mut Window,
                        _: &mut Context<Self>,
                    ) -> impl IntoElement {
                        div().size(px(10.)).bg(crate::red())
                    }
                }

                let accepts_drop = self.accepts_drop;
                let log = |entry| {
                    let log = self.log.clone();
                    move || log.borrow_mut().push(entry)
                };
                let (predicate, first, other, second) =
                    (log("can_drop"), log("first"), log("other"), log("second"));
                let outer = log("outer");
                div()
                    .size_full()
                    .on_mouse_up(crate::MouseButton::Left, move |_, _, _| outer())
                    .child(
                        div()
                            .id("source")
                            .size(px(20.))
                            .on_drag(DraggedItem, |_, _, _, cx| cx.new(|_| Preview)),
                    )
                    .child(
                        div()
                            .size(px(50.))
                            .can_drop(move |_, _, _| {
                                predicate();
                                accepts_drop
                            })
                            .on_drop(move |_: &DraggedItem, _, cx| {
                                assert!(!cx.has_active_drag());
                                first();
                            })
                            .on_drop(move |_: &OtherItem, _, _| other())
                            .on_drop(move |_: &DraggedItem, _, _| second()),
                    )
            }
        }

        for (accepts_drop, expected) in [
            (true, &["can_drop", "first", "second"][..]),
            (false, &["can_drop", "outer"]),
        ] {
            let log = Rc::new(RefCell::new(Vec::new()));
            let (_, mut cx) = cx.add_window_view(|_, _| View {
                accepts_drop,
                log: log.clone(),
            });
            let previews = |cx: &mut VisualTestContext| {
                cx.run_frame();
                cx.update(|window, _| window.painted_quads().len())
            };

            let left = crate::MouseButton::Left;
            let target = point(px(25.), px(45.));
            cx.simulate_mouse_down(point(px(5.), px(5.)), left, Modifiers::none());
            cx.simulate_mouse_move(target, left, Modifiers::none());
            assert_eq!(previews(&mut cx), 1);

            // Painting drag-over styles also asks `can_drop`.
            log.borrow_mut().clear();
            cx.simulate_mouse_up(target, left, Modifiers::none());
            assert_eq!(*log.borrow(), expected, "accepts drop: {accepts_drop}");
            assert!(!cx.update(|_, cx| cx.has_active_drag()));
            assert_eq!(previews(&mut cx), 0, "accepts drop: {accepts_drop}");
        }
    }

    #[gpui::test]
    fn click_needs_the_release_of_the_pressed_button(cx: &mut TestAppContext) {
        struct View {
            aux: bool,
            clicks: Rc<RefCell<Vec<&'static str>>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let aux_clicks = self.clicks.clone();
                div()
                    .id("button")
                    .size_full()
                    .on_click(move |_, _, _| clicks.borrow_mut().push("click"))
                    .when(self.aux, |button| {
                        button.on_aux_click(move |_, _, _| aux_clicks.borrow_mut().push("aux"))
                    })
            }
        }

        let position = point(px(10.), px(10.));
        let (left, right) = (MouseButton::Left, MouseButton::Right);
        for (aux, first_release, after_first, after_second) in [
            (false, right, &[][..], &["click"][..]),
            (false, left, &["click"], &["click"]),
            (true, left, &["click"], &["click"]),
            (true, right, &[], &["click"]),
        ] {
            let case = format!("aux: {aux}, first release: {first_release:?}");
            let clicks = Rc::default();
            let (_, mut cx) = cx.add_window_view(|_, _| View {
                aux,
                clicks: Rc::clone(&clicks),
            });
            let second_release = if first_release == left { right } else { left };

            cx.simulate_mouse_down(position, left, Modifiers::none());
            cx.simulate_mouse_down(position, right, Modifiers::none());
            cx.simulate_mouse_up(position, first_release, Modifiers::none());
            assert_eq!(*clicks.borrow(), after_first, "{case}");
            cx.simulate_mouse_up(position, second_release, Modifiers::none());
            assert_eq!(*clicks.borrow(), after_second, "{case}");
        }
    }

    #[gpui::test]
    fn release_ends_a_press_the_element_no_longer_handles(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug)]
        enum Button {
            Clickable,
            /// Nothing else needs a hitbox.
            Inert,
            Hoverable,
            Hidden,
        }

        struct View {
            button: Button,
            clicks: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                let on_click = move |_: &ClickEvent, _: &mut Window, _: &mut App| {
                    clicks.set(clicks.get() + 1);
                };
                let button = div().id("button").size(px(20.));
                div().size_full().child(match self.button {
                    Button::Clickable => button.on_click(on_click),
                    Button::Inert => button,
                    Button::Hoverable => button.on_hover(|_, _, _| {}),
                    Button::Hidden => button.on_click(on_click).invisible(),
                })
            }
        }

        let inside = point(px(10.), px(10.));
        let outside = point(px(100.), px(100.));
        let left = MouseButton::Left;
        for replacement in [Button::Inert, Button::Hoverable, Button::Hidden] {
            let clicks = Rc::new(Cell::new(0));
            let (view, mut cx) = cx.add_window_view(|_, _| View {
                button: Button::Clickable,
                clicks: clicks.clone(),
            });
            let set_button = |button, cx: &mut VisualTestContext| {
                view.update(cx, |view, cx| {
                    view.button = button;
                    cx.notify();
                });
                cx.run_frame();
            };

            // Released while nothing handles clicks: the press is over.
            cx.simulate_mouse_down(inside, left, Modifiers::none());
            set_button(replacement, &mut cx);
            cx.simulate_mouse_up(inside, left, Modifiers::none());
            set_button(Button::Clickable, &mut cx);
            cx.simulate_mouse_down(outside, left, Modifiers::none());
            cx.simulate_mouse_up(inside, left, Modifiers::none());
            assert_eq!(clicks.get(), 0, "{replacement:?}: pressed elsewhere");

            // Still held when the listener returns: the press continues.
            cx.simulate_mouse_down(inside, left, Modifiers::none());
            set_button(replacement, &mut cx);
            set_button(Button::Clickable, &mut cx);
            cx.simulate_mouse_up(inside, left, Modifiers::none());
            assert_eq!(clicks.get(), 1, "{replacement:?}: still held");
        }
    }
}
