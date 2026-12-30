//! Div is the central, reusable element that most GPUI trees will be built from.
//! It functions as a container for other elements, and provides a number of
//! useful features for laying out and styling its children as well as binding
//! mouse events and action handlers. It is meant to be similar to the HTML `<div>`
//! element, but for GPUI.
//!
//! # Build your own div
//!
//! GPUI does not directly provide APIs for stateful, multi step events like `click`
//! and `drag`. We want GPUI users to be able to build their own abstractions for
//! their own needs. However, as a UI framework, we're also obliged to provide some
//! building blocks to make the process of building your own elements easier.
//! For this we have the [`Interactivity`] and the [`StyleRefinement`] structs, as well
//! as several associated traits. Together, these provide the full suite of Dom-like events
//! and Tailwind-like styling that you can use to build your own custom elements. Div is
//! constructed by combining these two systems into an all-in-one element.

use crate::{
    AnyElement, App, Bounds, Display, Element, ElementId, GlobalElementId, Hitbox,
    ImageCacheProvider, InspectorElementId, InteractiveElement, Interactivity, LayoutId, Overflow,
    ParentElement, Pixels, Size, StyleRefinement, Styled, TextStyleRefinement, Visibility, Window,
    element::{ElementBox, element_box},
    point,
    window::ClipBounds,
};
use smallvec::SmallVec;
use std::{mem, ops::Range};

#[cfg(feature = "stacker")]
type StackSafe<T> = stacksafe::StackSafe<T>;
#[cfg(not(feature = "stacker"))]
type StackSafe<T> = T;

/// Construct a new [`Div`] element
#[track_caller]
pub fn div() -> Div {
    Div {
        interactivity: Interactivity::boxed(),
        children: SmallVec::default(),
        hooks: None,
    }
}

type PrepaintListener = dyn Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App);
type PrepaintOrder = dyn Fn(&mut Window, &mut App) -> SmallVec<[usize; 8]>;

#[derive(Default)]
struct DivHooks {
    prepaint_listener: Option<ElementBox<PrepaintListener>>,
    image_cache: Option<ElementBox<dyn ImageCacheProvider>>,
    prepaint_order_fn: Option<ElementBox<PrepaintOrder>>,
}

/// A [`Div`] element, the all-in-one element for building complex UIs in GPUI
pub struct Div {
    // Kept out of line because builder methods move the `Div` by value on every call,
    // and `Interactivity` is over a kilobyte.
    interactivity: ElementBox<Interactivity>,
    children: SmallVec<[StackSafe<AnyElement>; 2]>,
    hooks: Option<ElementBox<DivHooks>>,
}

impl Div {
    #[inline]
    fn hooks_mut(&mut self) -> &mut DivHooks {
        self.hooks
            .get_or_insert_with(|| ElementBox::new_with(DivHooks::default))
    }

    /// Add a listener to be called when the children of this `Div` are prepainted.
    /// This allows you to store the [`Bounds`] of the children for later use.
    pub fn on_children_prepainted(
        mut self,
        listener: impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.hooks_mut().prepaint_listener = Some(element_box!(listener, PrepaintListener));
        self
    }

    /// Add an image cache at the location of this div in the element tree.
    pub fn image_cache(mut self, cache: impl ImageCacheProvider) -> Self {
        self.hooks_mut().image_cache = Some(element_box!(cache, dyn ImageCacheProvider));
        self
    }

    /// Specify a function that determines the order in which children are prepainted.
    ///
    /// The function is called at prepaint time and should return a vector of child indices
    /// in the desired prepaint order. Each index should appear exactly once.
    ///
    /// This is useful when the prepaint of one child affects state that another child reads.
    /// For example, in split editor views, the editor with an autoscroll request should
    /// be prepainted first so its scroll position update is visible to the other editor.
    pub fn with_dynamic_prepaint_order(
        mut self,
        order_fn: impl Fn(&mut Window, &mut App) -> SmallVec<[usize; 8]> + 'static,
    ) -> Self {
        self.hooks_mut().prepaint_order_fn = Some(element_box!(order_fn, PrepaintOrder));
        self
    }
}

enum DivChildLayouts {
    Empty,
    One(LayoutId),
    Many(Box<[LayoutId]>),
}

impl DivChildLayouts {
    fn from_smallvec(ids: SmallVec<[LayoutId; 8]>) -> Self {
        match ids.as_slice() {
            [] => Self::Empty,
            [id] => Self::One(*id),
            _ => Self::Many(ids.into_boxed_slice()),
        }
    }

    fn as_slice(&self) -> &[LayoutId] {
        match self {
            Self::Empty => &[],
            Self::One(id) => std::slice::from_ref(id),
            Self::Many(ids) => ids,
        }
    }
}

/// A frame state for a `Div` element, which contains layout IDs for its children
/// when prepaint needs them (scroll containers, `on_children_prepainted`, or inspector).
pub struct DivFrameState {
    child_layout_ids: DivChildLayouts,
    plain_has_text_style: bool,
    plain_pure_visual: bool,
    plain_inline_visual: bool,
    children_inline_visual: bool,
    children_prepaint_skipped: Option<crate::Point<Pixels>>,
}

impl DivFrameState {
    #[inline]
    pub(crate) fn is_pure_visual(&self) -> bool {
        self.plain_pure_visual
    }

    #[inline]
    pub(crate) fn is_pure_inline_visual(&self) -> bool {
        self.plain_inline_visual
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

fn prepaint_plain_scoped(
    children: &mut [StackSafe<AnyElement>],
    known_pure_visual: bool,
    clip: Option<ClipBounds>,
    opacity: Option<f32>,
    invisible: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let mut pure_visual = true;
    let mut run_vis = |window: &mut Window| {
        if invisible {
            window.with_invisible_contents(true, |window| {
                for child in &mut *children {
                    child.prepaint(window, cx);
                    if !known_pure_visual && pure_visual {
                        pure_visual = child.is_pure_visual();
                    }
                }
            });
        } else {
            for child in &mut *children {
                child.prepaint(window, cx);
                if !known_pure_visual && pure_visual {
                    pure_visual = child.is_pure_visual();
                }
            }
        }
    };
    let run_opacity = |window: &mut Window| {
        if opacity.is_some() {
            window.with_element_opacity(opacity, run_vis);
        } else {
            run_vis(window);
        }
    };
    if clip.is_some() {
        window.with_content_clip(clip, run_opacity);
    } else {
        run_opacity(window);
    }
    pure_visual
}

impl Styled for Div {
    #[inline]
    fn style(&mut self) -> &mut StyleRefinement {
        let interactivity = &mut *self.interactivity;
        interactivity.discard_resolved_style();
        &mut interactivity.base_style
    }
}

impl InteractiveElement for Div {
    #[inline]
    fn interactivity(&mut self) -> &mut Interactivity {
        let interactivity = &mut *self.interactivity;
        interactivity.discard_resolved_style();
        interactivity
    }
}

impl ParentElement for Div {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        #[cfg(feature = "stacker")]
        self.children
            .extend(elements.into_iter().map(StackSafe::new));
        #[cfg(not(feature = "stacker"))]
        self.children.extend(elements);
    }
}

impl Div {
    pub(crate) fn needs_dispatch_node(&self) -> bool {
        self.hooks.is_some() || self.interactivity.needs_dispatch_node()
    }
}

impl Element for Div {
    type RequestLayoutState = DivFrameState;
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        self.interactivity.element_id.clone()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.interactivity.source_location()
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        self.interactivity.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        self.interactivity.write_a11y_info(node);
    }

    fn a11y_synthetic_children(
        &mut self,
        _prepaint: &mut Self::PrepaintState,
        builder: &mut crate::A11ySubtreeBuilder,
    ) {
        if let Some(f) = self.interactivity.take_a11y_synthetic_children() {
            f(builder);
        }
    }

    #[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let has_children = !self.children.is_empty();
        let interactivity = &mut *self.interactivity;
        let has_image_cache = self
            .hooks
            .as_deref()
            .is_some_and(|hooks| hooks.image_cache.is_some());
        if interactivity.is_plain()
            && global_id.is_none()
            && inspector_id.is_none()
            && !has_image_cache
        {
            let mut child_layout_ids = SmallVec::<[LayoutId; 8]>::new();
            let mut plain_has_text_style = false;
            let mut plain_inline_visual = self.hooks.is_none()
                && interactivity.base_style.mouse_cursor.is_none()
                && !window.is_inspector_picking(cx);
            if has_children {
                let text = &mut interactivity.base_style.text;
                if text.is_some() {
                    plain_has_text_style = true;
                    normalize_base_text_underline(text);
                    window.push_text_style(mem::take(text));
                    for child in &mut self.children {
                        child_layout_ids.push(child.request_layout(window, cx));
                        if plain_inline_visual {
                            plain_inline_visual = child.is_pure_inline_visual();
                        }
                    }
                    if plain_inline_visual {
                        window.pop_text_style_discard();
                        plain_has_text_style = false;
                    } else {
                        window.pop_text_style_into(text);
                    }
                } else {
                    for child in &mut self.children {
                        child_layout_ids.push(child.request_layout(window, cx));
                        if plain_inline_visual {
                            plain_inline_visual = child.is_pure_inline_visual();
                        }
                    }
                }
            }
            let layout_id = window
                .request_layout_with_style_slice(&interactivity.base_style, &child_layout_ids);
            let has_prepaint_listener = self
                .hooks
                .as_deref()
                .is_some_and(|hooks| hooks.prepaint_listener.is_some());
            let stored_ids = if has_prepaint_listener {
                DivChildLayouts::from_smallvec(child_layout_ids)
            } else {
                DivChildLayouts::Empty
            };
            return (
                layout_id,
                DivFrameState {
                    child_layout_ids: stored_ids,
                    plain_has_text_style,
                    plain_pure_visual: plain_inline_visual,
                    plain_inline_visual,
                    children_inline_visual: plain_inline_visual,
                    children_prepaint_skipped: None,
                },
            );
        }

        let mut stored_ids = DivChildLayouts::Empty;
        let mut children_inline_visual = true;
        let (image_cache, has_prepaint_listener) = match self.hooks.as_deref_mut() {
            Some(hooks) => (
                hooks
                    .image_cache
                    .as_mut()
                    .map(|provider| provider.provide(window, cx)),
                hooks.prepaint_listener.is_some(),
            ),
            None => (None, false),
        };
        let keep_for_div = has_prepaint_listener || inspector_id.is_some();
        let mut run = |window: &mut Window| {
            interactivity.request_layout_div_interactive(
                global_id,
                inspector_id,
                has_children,
                window,
                cx,
                |window, cx| {
                    let mut child_layout_ids = SmallVec::<[LayoutId; 8]>::new();
                    for child in &mut self.children {
                        child_layout_ids.push(child.request_layout(window, cx));
                        if children_inline_visual {
                            children_inline_visual = child.is_pure_inline_visual();
                        }
                    }
                    child_layout_ids
                },
                |interactivity, style, child_layout_ids, window, _cx| {
                    let child_layout_ids = child_layout_ids.unwrap_or_default();
                    let layout_id =
                        window.request_layout_with_style_slice(style, &child_layout_ids);
                    if !child_layout_ids.is_empty()
                        && (keep_for_div
                            || interactivity.tracked_scroll_handle().is_some()
                            || interactivity.scroll_offset().is_some())
                    {
                        stored_ids = DivChildLayouts::from_smallvec(child_layout_ids);
                    }
                    layout_id
                },
            )
        };
        let layout_id = if image_cache.is_some() {
            window.with_image_cache(image_cache, run)
        } else {
            run(window)
        };

        (
            layout_id,
            DivFrameState {
                child_layout_ids: stored_ids,
                plain_has_text_style: false,
                plain_pure_visual: false,
                plain_inline_visual: false,
                children_inline_visual,
                children_prepaint_skipped: None,
            },
        )
    }

    #[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Hitbox> {
        let interactivity = &mut *self.interactivity;
        if interactivity.is_plain()
            && global_id.is_none()
            && inspector_id.is_none()
            && self.hooks.is_none()
            && !window.is_inspector_picking(cx)
            && interactivity.base_style.mouse_cursor.is_none()
        {
            let base = &mut interactivity.base_style;
            if base.display == Some(Display::None) {
                self.children.clear();
                request_layout.plain_pure_visual = true;
                return None;
            }
            if self.children.is_empty() {
                request_layout.plain_pure_visual = true;
                return None;
            }
            let invisible = base.visibility == Some(Visibility::Hidden);
            let has_clip = base.overflow.x.is_some_and(|o| o != Overflow::Visible)
                || base.overflow.y.is_some_and(|o| o != Overflow::Visible);
            let clip = if has_clip {
                window.overflow_clip_for_refinement(bounds, base)
            } else {
                None
            };
            let opacity = base.opacity;
            let has_text_style = request_layout.plain_has_text_style;
            if has_text_style {
                window.push_text_style(mem::take(&mut base.text));
            }
            let known_pure_visual = request_layout.plain_inline_visual;
            let pure_visual = if clip.is_none() && opacity.is_none() && !invisible {
                let mut pure_visual = true;
                for child in &mut self.children {
                    child.prepaint(window, cx);
                    if !known_pure_visual && pure_visual {
                        pure_visual = child.is_pure_visual();
                    }
                }
                pure_visual
            } else {
                prepaint_plain_scoped(
                    &mut self.children,
                    known_pure_visual,
                    clip,
                    opacity,
                    invisible,
                    window,
                    cx,
                )
            };
            if has_text_style {
                window.pop_text_style_into(&mut base.text);
            }
            request_layout.plain_pure_visual = pure_visual;
            return None;
        }

        let (image_cache, has_prepaint_listener, has_prepaint_order_fn) =
            match self.hooks.as_deref_mut() {
                Some(hooks) => (
                    hooks
                        .image_cache
                        .as_mut()
                        .map(|provider| provider.provide(window, cx)),
                    hooks.prepaint_listener.is_some(),
                    hooks.prepaint_order_fn.is_some(),
                ),
                None => (None, false, false),
            };
        let has_children_or_hooks =
            !self.children.is_empty() || has_prepaint_listener || has_prepaint_order_fn;

        let needs_text_style = has_children_or_hooks
            && (!request_layout.children_inline_visual
                || has_prepaint_listener
                || has_prepaint_order_fn
                || inspector_id.is_some());
        let children_inline_visual = request_layout.children_inline_visual;
        let mut children_prepaint_skipped = None;

        interactivity.update_scroll_anchor(bounds.origin, window);
        let scroll_handle = interactivity.tracked_scroll_handle();
        let report_bounds = has_prepaint_listener || scroll_handle.is_some();
        let child_layout_ids = request_layout.child_layout_ids.as_slice();
        let mut children_bounds = Vec::new();
        let content_size = if child_layout_ids.is_empty()
            || !(report_bounds || interactivity.scroll_offset().is_some() || inspector_id.is_some())
        {
            Size::default()
        } else {
            // The content starts inside the border and padding and ends past the children's
            // margins, so that a margin before the first or after the last child is part
            // of it. Scrolling can't reach a child that starts earlier, such as a hidden
            // one, which is laid out in the element's corner.
            let insets = window.element_padding() + window.element_border();
            let content_start = bounds.origin + point(insets.left, insets.top);
            let mut child_max = content_start;
            if report_bounds {
                children_bounds.reserve_exact(child_layout_ids.len());
            }
            for child_layout_id in child_layout_ids {
                let child_bounds = window.layout_bounds(*child_layout_id);
                let margin = window.layout_end_margin(*child_layout_id);
                child_max = child_max
                    .max(&(child_bounds.bottom_right() + point(margin.width, margin.height)));
                if report_bounds {
                    children_bounds.push(child_bounds);
                }
            }
            (child_max - content_start).into()
        };
        if let Some(handle) = scroll_handle {
            let scroll_bounds = if has_prepaint_listener {
                children_bounds.clone()
            } else {
                std::mem::take(&mut children_bounds)
            };
            handle.set_children(scroll_bounds, child_layout_ids, window);
        }

        let looks_for_tab_stop = window.tab_stop_reveal.is_looking();
        let mut scroll_view = None;
        let hooks = self.hooks.as_deref();
        let hitbox = interactivity.prepaint_div_interactive(
            global_id,
            inspector_id,
            bounds,
            content_size,
            needs_text_style,
            window,
            cx,
            |display, border_widths, overflow, scroll_offset, hitbox, window, cx| {
                // A style that only applies while painting, such as a group hover under a still
                // pointer, must not paint children that were not prepainted.
                if display == Display::None {
                    self.children.clear();
                    return hitbox;
                }

                let run_in_cache = |window: &mut Window| {
                    let mut prepaint_children = |window: &mut Window| {
                        if let Some(order_fn) =
                            hooks.and_then(|hooks| hooks.prepaint_order_fn.as_ref())
                        {
                            let order = order_fn(window, cx);
                            let mut prepainted =
                                SmallVec::<[bool; 8]>::from_elem(false, self.children.len());
                            let mut a11y_groups = SmallVec::<[(usize, Range<usize>); 8]>::new();
                            for idx in order {
                                if idx >= self.children.len() || prepainted[idx] {
                                    continue;
                                }
                                prepainted[idx] = true;
                                let start = window.a11y.nodes.current_child_count();
                                self.children[idx].prepaint(window, cx);
                                let end = window.a11y.nodes.current_child_count();
                                a11y_groups.push((idx, start..end));
                            }
                            for idx in 0..self.children.len() {
                                if prepainted[idx] {
                                    continue;
                                }
                                let start = window.a11y.nodes.current_child_count();
                                self.children[idx].prepaint(window, cx);
                                let end = window.a11y.nodes.current_child_count();
                                a11y_groups.push((idx, start..end));
                            }
                            // Assistive technology reads children in element order.
                            window.a11y.nodes.reorder_current_children(&mut a11y_groups);
                        } else if hooks.is_none()
                            && children_inline_visual
                            && !self.children.is_empty()
                            && window.can_skip_pure_inline_prepaint(cx)
                        {
                            children_prepaint_skipped = Some(window.element_offset());
                        } else {
                            for child in &mut self.children {
                                child.prepaint(window, cx);
                            }
                        }
                    };
                    if scroll_offset != crate::Point::default() {
                        let scroll_offset = window.pixel_snap_point(scroll_offset);
                        window.with_element_offset(scroll_offset, prepaint_children);
                    } else {
                        prepaint_children(window);
                    }

                    if let Some(listener) = hooks.and_then(|hooks| hooks.prepaint_listener.as_ref())
                    {
                        listener(children_bounds, window, cx);
                    }
                };
                if image_cache.is_some() {
                    window.with_image_cache(image_cache, run_in_cache);
                } else {
                    run_in_cache(window);
                }

                if looks_for_tab_stop {
                    let border = border_widths.to_pixels(window.rem_size());
                    scroll_view = Some((border, overflow));
                }
                hitbox
            },
        );
        request_layout.children_prepaint_skipped = children_prepaint_skipped;
        if let Some((border, overflow)) = scroll_view {
            interactivity.scroll_to_tab_stop(bounds, border, overflow, window, cx);
        }
        hitbox
    }

    #[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Option<Hitbox>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let has_children = !self.children.is_empty();
        let interactivity = &mut *self.interactivity;
        let has_image_cache = self
            .hooks
            .as_deref()
            .is_some_and(|hooks| hooks.image_cache.is_some());
        if interactivity.is_plain()
            && global_id.is_none()
            && inspector_id.is_none()
            && hitbox.is_none()
            && !has_image_cache
        {
            let base = &mut interactivity.base_style;
            if base.visibility == Some(Visibility::Hidden) || base.display == Some(Display::None) {
                return;
            }
            let has_clip = base.overflow.x.is_some_and(|o| o != Overflow::Visible)
                || base.overflow.y.is_some_and(|o| o != Overflow::Visible);
            let opacity = base.opacity;
            let mut moved_text = if has_children
                && request_layout.plain_has_text_style
                && !request_layout.plain_pure_visual
            {
                Some(mem::take(&mut base.text))
            } else {
                None
            };
            let mut paint_body = |window: &mut Window| {
                base.paint(bounds, window, cx, |window, cx| {
                    if !has_children {
                        if has_clip {
                            window.with_content_clip(
                                window.overflow_clip_for_refinement(bounds, base),
                                |_| {},
                            );
                        }
                        return;
                    }
                    let pushed_text = if let Some(text) = moved_text.take() {
                        window.push_text_style(text);
                        true
                    } else {
                        false
                    };
                    if has_clip {
                        window.with_content_clip(
                            window.overflow_clip_for_refinement(bounds, base),
                            |window| {
                                for child in &mut self.children {
                                    child.paint(window, cx);
                                }
                            },
                        );
                    } else {
                        for child in &mut self.children {
                            child.paint(window, cx);
                        }
                    }
                    if pushed_text {
                        window.pop_text_style_discard();
                    }
                });
            };
            if opacity.is_some() {
                window.with_element_opacity(opacity, paint_body);
            } else {
                paint_body(window);
            }
            return;
        }

        let needs_text_style =
            has_children && (!request_layout.children_inline_visual || inspector_id.is_some());
        let children_prepaint_skipped = request_layout.children_prepaint_skipped;
        let image_cache = self
            .hooks
            .as_deref_mut()
            .and_then(|hooks| hooks.image_cache.as_mut())
            .map(|provider| provider.provide(window, cx));
        let mut run = |window: &mut Window| {
            interactivity.paint_div_interactive(
                global_id,
                inspector_id,
                bounds,
                hitbox.as_ref(),
                needs_text_style,
                window,
                cx,
                |window, cx| {
                    if let Some(skipped_offset) = children_prepaint_skipped {
                        if window.rendered_frame.records.is_at_root()
                            && !window.rendered_frame.scene.composite_recording()
                            && window.content_mask().bounds.is_empty()
                        {
                            return;
                        }
                        let prev_phase = window
                            .invalidator
                            .swap_phase(crate::window::DrawPhase::Prepaint);
                        window.with_absolute_element_offset(skipped_offset, |window| {
                            for child in &mut self.children {
                                child.prepaint(window, cx);
                            }
                        });
                        window.invalidator.set_phase(prev_phase);
                    }
                    for child in &mut self.children {
                        child.paint(window, cx);
                    }
                },
            );
        };
        if image_cache.is_some() {
            window.with_image_cache(image_cache, run);
        } else {
            run(window);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Bounds, Context, Div, ExternalPaths, FileDropEvent, FocusHandle, IntoElement, Modifiers,
        Pixels, Point, Render, ScrollHandle, Stateful, TestAppContext, VisualTestContext, Window,
        div, point, prelude::*, px, size,
    };
    use std::{cell::RefCell, rc::Rc};

    #[gpui::test]
    fn children_bounds_are_reported_with_a_tracked_scroll_handle(cx: &mut TestAppContext) {
        struct View(Rc<RefCell<Vec<Pixels>>>, ScrollHandle);

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let heights = self.0.clone();
                div()
                    .on_children_prepainted(move |bounds, _, _| {
                        *heights.borrow_mut() =
                            bounds.iter().map(|bounds| bounds.size.height).collect();
                    })
                    .id("scroll")
                    .track_scroll(&self.1)
                    .children([px(10.), px(20.)].map(|height| div().h(height)))
            }
        }

        let heights = Rc::new(RefCell::new(Vec::new()));
        let (_, mut cx) = cx.add_window_view(|_, _| View(heights.clone(), ScrollHandle::new()));
        let cx = &mut cx;
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(*heights.borrow(), [px(10.), px(20.)]);
    }

    #[gpui::test]
    fn a_hidden_element_can_be_shown_by_a_style_that_applies_while_painting(
        cx: &mut TestAppContext,
    ) {
        type Style = fn(Stateful<Div>) -> Stateful<Div>;

        struct Row {
            row: FocusHandle,
            actions: FocusHandle,
            show_actions: bool,
            style: Style,
        }

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let actions = div().id("actions").track_focus(&self.actions).hidden();
                div()
                    .track_focus(&self.row)
                    .group("row")
                    .size(px(50.))
                    .when(self.show_actions, |row| {
                        row.child(
                            (self.style)(actions)
                                .child(div().size(px(10.)).debug_selector(|| "action".into())),
                        )
                    })
            }
        }

        let over_row = point(px(20.), px(20.));
        // Whether the next layout knows that the style applies.
        let cases: [(Style, fn(&mut VisualTestContext, Point<Pixels>), bool); 3] = [
            (
                |actions| actions.in_focus(|style| style.flex()),
                |cx, over_row| cx.simulate_click(over_row, Modifiers::none()),
                true,
            ),
            (
                |actions| actions.group_hover("row", |style| style.flex()),
                |cx, over_row| cx.simulate_mouse_move(over_row, None, Modifiers::none()),
                true,
            ),
            (
                |actions| actions.group_drag_over::<ExternalPaths>("row", |style| style.flex()),
                |cx, over_row| {
                    cx.simulate_event(FileDropEvent::Entered {
                        position: over_row,
                        paths: ExternalPaths(Default::default()),
                    })
                },
                false,
            ),
        ];
        for (style, start, applies_to_layout) in cases {
            let (view, mut cx) = cx.add_window_view(|_, cx| Row {
                row: cx.focus_handle(),
                actions: cx.focus_handle(),
                show_actions: false,
                style,
            });
            let cx = &mut cx;
            start(cx, over_row);
            // Layout and prepaint don't know yet that the style applies to the new element.
            view.update(cx, |view, cx| {
                view.show_actions = true;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_frame();
            assert_eq!(cx.debug_bounds("action").is_some(), applies_to_layout);
        }
    }

    #[gpui::test]
    fn a11y_children_keep_element_order_with_a_dynamic_prepaint_order(cx: &mut TestAppContext) {
        struct View;

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let button = |label: &'static str| {
                    div()
                        .id(label)
                        .role(accesskit::Role::Button)
                        .aria_label(label)
                };

                div()
                    .id("toolbar")
                    .role(accesskit::Role::Toolbar)
                    .child(button("first"))
                    // Has no node, so its children join the toolbar's.
                    .child(
                        div()
                            .with_dynamic_prepaint_order(|_, _| smallvec::smallvec![2, 0, 1])
                            .child(button("a"))
                            .child(div().child(button("b")).child(button("c")))
                            .child(button("d")),
                    )
                    .child(button("last"))
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View);
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let node = |id| &update.nodes.iter().find(|(node, _)| *node == id).unwrap().1;
            let (_, toolbar) = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == accesskit::Role::Toolbar)
                .unwrap();
            let labels = toolbar
                .children()
                .iter()
                .map(|id| node(*id).label().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(labels, ["first", "a", "b", "c", "d", "last"]);
        });
    }

    fn dynamic_prepaint_order_paints_each_child_once(
        cx: &mut TestAppContext,
        order: smallvec::SmallVec<[usize; 8]>,
    ) {
        struct View {
            order: smallvec::SmallVec<[usize; 8]>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let button = |label: &'static str| {
                    div()
                        .id(label)
                        .role(accesskit::Role::Button)
                        .aria_label(label)
                };

                div()
                    .with_dynamic_prepaint_order({
                        let order = self.order.clone();
                        move |_, _| order.clone()
                    })
                    .id("toolbar")
                    .role(accesskit::Role::Toolbar)
                    .child(button("first"))
                    .child(crate::deferred(
                        button("deferred").debug_selector(|| "deferred".into()),
                    ))
                    .child(button("last"))
            }
        }

        let (_, mut cx) = cx.add_window_view(|_, _| View { order });
        let cx = &mut cx;
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let node = |id| &update.nodes.iter().find(|(node, _)| *node == id).unwrap().1;
            let (_, toolbar) = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == accesskit::Role::Toolbar)
                .unwrap();
            let labels = toolbar
                .children()
                .iter()
                .map(|id| node(*id).label().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(labels, ["first", "last"]);
        });
        assert!(cx.debug_bounds("deferred").is_some());
    }

    #[gpui::test]
    fn dynamic_prepaint_order_paints_skipped_children(cx: &mut TestAppContext) {
        dynamic_prepaint_order_paints_each_child_once(cx, smallvec::smallvec![0, 2]);
    }

    #[gpui::test]
    fn dynamic_prepaint_order_ignores_duplicate_indices(cx: &mut TestAppContext) {
        dynamic_prepaint_order_paints_each_child_once(cx, smallvec::smallvec![2, 1, 1, 0]);
    }

    #[gpui::test]
    fn dynamic_prepaint_order_ignores_out_of_bounds_indices(cx: &mut TestAppContext) {
        dynamic_prepaint_order_paints_each_child_once(cx, smallvec::smallvec![99, 2, 0]);
    }

    #[gpui::test]
    fn plain_div_fast_path_matches_interactive_div_scene_and_text_styles(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let mut draw_tree = |interactive: bool| {
            let observed_styles = Rc::new(RefCell::new(Vec::new()));
            let probe =
                |tag: &'static str, styles: &Rc<RefCell<Vec<(&'static str, crate::TextStyle)>>>| {
                    let prepaint_styles = styles.clone();
                    let paint_styles = styles.clone();
                    crate::canvas(
                        move |_, window, _| {
                            prepaint_styles
                                .borrow_mut()
                                .push((tag, window.text_style()));
                        },
                        move |_, _, window, _| {
                            paint_styles.borrow_mut().push((tag, window.text_style()));
                        },
                    )
                    .size(px(10.))
                };

            let maybe_id = |el: Div, id: &'static str| {
                if interactive {
                    el.id(id).into_any_element()
                } else {
                    el.into_any_element()
                }
            };

            let styles = observed_styles.clone();
            cx.draw(
                point(px(0.), px(0.)),
                crate::size(px(200.), px(200.)),
                move |_, _| {
                    let mut neg_zero_underline = div()
                        .flex()
                        .text_color(crate::red())
                        .text_size(px(15.))
                        .child(probe("underline", &styles));
                    neg_zero_underline.style().text.underline = Some(crate::UnderlineStyle {
                        thickness: Pixels(-0.0),
                        color: Some(crate::blue()),
                        wavy: false,
                    });

                    maybe_id(
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .bg(crate::rgb(0x101820))
                            .text_color(crate::green())
                            .child(maybe_id(
                                div()
                                    .h(px(40.))
                                    .bg(crate::rgb(0x223344))
                                    .border(px(2.))
                                    .border_color(crate::blue())
                                    .rounded(px(4.))
                                    .overflow_hidden()
                                    .opacity(0.75)
                                    .shadow(vec![
                                        crate::BoxShadow::new(px(1.), px(2.), crate::black())
                                            .blur_radius(px(3.)),
                                    ])
                                    .child(maybe_id(neg_zero_underline, "underline-div"))
                                    .child(probe("after-underline", &styles)),
                                "clipped-card",
                            ))
                            .child(maybe_id(
                                div()
                                    .h(px(20.))
                                    .bg(crate::red())
                                    .invisible()
                                    .child(probe("invisible-child", &styles)),
                                "invisible-div",
                            ))
                            .child(maybe_id(
                                div()
                                    .h(px(20.))
                                    .bg(crate::blue())
                                    .hidden()
                                    .child(probe("hidden-child", &styles)),
                                "hidden-div",
                            ))
                            .child(probe("sibling-restored", &styles)),
                        "root",
                    )
                },
            );

            let (quads, shadows) = cx.update(|window, _| {
                (
                    window.rendered_frame.scene.quads.clone(),
                    window.rendered_frame.scene.shadows.clone(),
                )
            });
            let recorded = observed_styles.borrow().clone();
            (quads, shadows, recorded)
        };

        let plain = draw_tree(false);
        let interactive = draw_tree(true);
        assert_eq!(plain.0, interactive.0, "quads diverged");
        assert_eq!(plain.1, interactive.1, "shadows diverged");
        assert_eq!(plain.2, interactive.2, "text styles diverged");
        // Verify `-0.0` underline thickness was normalized to `+0.0` on the plain path.
        let underline = plain
            .2
            .iter()
            .find(|(tag, _)| *tag == "underline")
            .unwrap()
            .1
            .underline
            .unwrap();
        assert_eq!(underline.thickness.0.to_bits(), 0.0_f32.to_bits());
    }

    #[gpui::test]
    fn div_frame_state_stores_child_layouts_for_zero_one_and_many_children(
        cx: &mut TestAppContext,
    ) {
        let cx = &mut cx.add_empty_window();
        for count in [0usize, 1, 5] {
            let reported = Rc::new(RefCell::new(Vec::new()));
            let reported_clone = reported.clone();
            cx.draw(
                point(px(0.), px(0.)),
                crate::size(px(200.), px(200.)),
                move |_, _| {
                    div()
                        .flex()
                        .flex_col()
                        .on_children_prepainted(move |bounds, _, _| {
                            *reported_clone.borrow_mut() = bounds;
                        })
                        .children((0..count).map(|i| div().w(px(50.)).h(px(10. + i as f32))))
                },
            );
            let bounds = reported.borrow();
            assert_eq!(bounds.len(), count);
            for (i, b) in bounds.iter().enumerate() {
                assert_eq!(b.size.height, px(10. + i as f32));
            }
        }
    }

    struct ScrollContainer {
        scroll_handle: Option<ScrollHandle>,
        reported: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    }

    impl Render for ScrollContainer {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let reported = self.reported.clone();
            let container = div()
                .on_children_prepainted(move |bounds, _, _| *reported.borrow_mut() = bounds)
                .id("container")
                .w(px(100.))
                .h(px(30.))
                .overflow_y_scroll()
                .children((0..3).map(|_| div().w(px(10.)).h(px(20.))));
            match &self.scroll_handle {
                Some(scroll_handle) => container.track_scroll(scroll_handle),
                None => container,
            }
        }
    }

    #[crate::test]
    fn children_prepainted_reports_children_of_a_tracked_scroll_container(cx: &mut TestAppContext) {
        let expected = [px(0.), px(20.), px(40.)]
            .map(|top| Bounds::new(point(px(0.), top), size(px(10.), px(20.))));

        for scroll_handle in [None, Some(ScrollHandle::new())] {
            let reported = Rc::new(RefCell::new(Vec::new()));
            cx.add_window_view(|_, _| ScrollContainer {
                scroll_handle: scroll_handle.clone(),
                reported: reported.clone(),
            });
            assert_eq!(
                *reported.borrow(),
                expected,
                "tracked: {}",
                scroll_handle.is_some()
            );
            if let Some(scroll_handle) = scroll_handle {
                assert_eq!(scroll_handle.bounds_for_item(2), Some(expected[2]));
            }
        }
    }

    #[test]
    fn div_and_element_box_stay_compact() {
        use super::{AnyElement, ElementBox};
        assert!(
            size_of::<Div>() <= 96,
            "Div grew to {} bytes",
            size_of::<Div>()
        );
        assert_eq!(
            size_of::<Option<crate::arena::ArenaBox<Div>>>(),
            size_of::<crate::arena::ArenaBox<Div>>(),
            "ArenaBox should benefit from NonNull niche optimization"
        );
        assert!(
            size_of::<ElementBox<Div>>() <= 16,
            "ElementBox<Div> grew to {} bytes",
            size_of::<ElementBox<Div>>()
        );
        assert!(
            size_of::<AnyElement>() <= 24,
            "AnyElement grew to {} bytes",
            size_of::<AnyElement>()
        );
    }

    #[gpui::test]
    fn clipped_pure_inline_visual_subtree_skips_prepaint_and_recovers_if_clip_widens(
        cx: &mut TestAppContext,
    ) {
        use super::{
            AnyElement, App, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId,
        };
        use crate::{ContentMask, StyledText, TextAlign, canvas, red};

        // Custom element that optionally clips its child to an empty mask in prepaint, then
        // optionally widens the clip in paint so we exercise the lazy prepaint recovery path
        // under identical paint content masks.
        struct ClipWidener {
            clip_in_prepaint: bool,
            widen_in_paint: bool,
            child: AnyElement,
        }

        impl Element for ClipWidener {
            type RequestLayoutState = ();
            type PrepaintState = ();

            fn id(&self) -> Option<ElementId> {
                None
            }

            fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                window: &mut Window,
                cx: &mut App,
            ) -> (LayoutId, ()) {
                (self.child.request_layout(window, cx), ())
            }

            fn prepaint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                window: &mut Window,
                cx: &mut App,
            ) {
                let mask_size = if self.clip_in_prepaint {
                    size(px(0.), px(0.))
                } else {
                    size(px(200.), px(200.))
                };
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: Bounds::new(point(px(0.), px(0.)), mask_size),
                    }),
                    |window| {
                        self.child.prepaint(window, cx);
                    },
                );
            }

            fn paint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut (),
                window: &mut Window,
                cx: &mut App,
            ) {
                let mask_size = if self.widen_in_paint {
                    size(px(200.), px(200.))
                } else {
                    size(px(0.), px(0.))
                };
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: Bounds::new(point(px(0.), px(0.)), mask_size),
                    }),
                    |window| {
                        self.child.paint(window, cx);
                    },
                );
            }
        }

        let cx = &mut cx.add_empty_window();

        // 1. Widening clip in paint must lazily prepaint and match an unclipped draw identically,
        //    covering both plain subtrees (`DrawPhase::PrepaintSkipped`) and interactive divs with
        //    pure-inline-visual children (`children_prepaint_skipped`).
        let build_plain = || {
            div()
                .flex()
                .flex_col()
                .w(px(120.))
                .h(px(40.))
                .bg(red())
                .text_color(crate::white())
                .child(div().w(px(80.)).h(px(20.)).bg(crate::blue()))
                .child("hello")
                .into_any_element()
        };
        let build_interactive = || {
            div()
                .id("interactive-container")
                .flex()
                .flex_col()
                .w(px(120.))
                .h(px(40.))
                .overflow_hidden()
                .bg(red())
                .text_color(crate::white())
                .child(div().w(px(80.)).h(px(20.)).bg(crate::blue()))
                .child("hello")
                .into_any_element()
        };

        for (label, build_subtree) in [
            ("plain", build_plain as fn() -> AnyElement),
            ("interactive", build_interactive as fn() -> AnyElement),
        ] {
            cx.draw(
                point(px(0.), px(0.)),
                size(px(200.), px(200.)),
                move |_, _| ClipWidener {
                    clip_in_prepaint: false,
                    widen_in_paint: true,
                    child: build_subtree(),
                },
            );
            let baseline = cx.update(|window, _| {
                (
                    window.rendered_frame.scene.quads.clone(),
                    window.rendered_frame.scene.monochrome_sprites.clone(),
                    window.rendered_frame.scene.subpixel_sprites.clone(),
                )
            });

            cx.draw(
                point(px(0.), px(0.)),
                size(px(200.), px(200.)),
                move |_, _| ClipWidener {
                    clip_in_prepaint: true,
                    widen_in_paint: true,
                    child: build_subtree(),
                },
            );
            let recovered = cx.update(|window, _| {
                (
                    window.rendered_frame.scene.quads.clone(),
                    window.rendered_frame.scene.monochrome_sprites.clone(),
                    window.rendered_frame.scene.subpixel_sprites.clone(),
                )
            });
            assert_eq!(
                recovered.0, baseline.0,
                "{label}: recovered quads must match"
            );
            assert_eq!(
                recovered.1, baseline.1,
                "{label}: recovered monochrome sprites must match"
            );
            assert_eq!(
                recovered.2, baseline.2,
                "{label}: recovered subpixel sprites must match"
            );

            // Staying clipped in paint emits zero visible primitives.
            cx.draw(
                point(px(0.), px(0.)),
                size(px(200.), px(200.)),
                move |_, _| ClipWidener {
                    clip_in_prepaint: true,
                    widen_in_paint: false,
                    child: build_subtree(),
                },
            );
            cx.update(|window, _| {
                assert!(
                    window.rendered_frame.scene.quads.is_empty(),
                    "{label}: clipped quads should be empty"
                );
                assert!(
                    window.rendered_frame.scene.monochrome_sprites.is_empty(),
                    "{label}: clipped monochrome sprites should be empty"
                );
                assert!(
                    window.rendered_frame.scene.subpixel_sprites.is_empty(),
                    "{label}: clipped subpixel sprites should be empty"
                );
            });
        }

        // 2. StyledText inside an off-screen clipped Div must NOT skip prepaint, so external
        // callers reading `StyledText::layout().bounds()` and `window.text_align()` stay intact.
        let observed_bounds = Rc::new(RefCell::new(None));
        let observed_bounds_clone = observed_bounds.clone();
        cx.draw(
            point(px(0.), px(0.)),
            size(px(200.), px(50.)),
            move |_, _| {
                let styled = StyledText::new("clipped styled text");
                let layout = styled.layout().clone();
                let observed = observed_bounds_clone;
                div()
                    .w(px(200.))
                    .h(px(50.))
                    .overflow_hidden()
                    .child(
                        div()
                            .mt(px(120.))
                            .w(px(200.))
                            .h(px(30.))
                            .overflow_hidden()
                            .text_align(TextAlign::Center)
                            .child(styled),
                    )
                    .child(canvas(
                        move |_, _, _| (),
                        move |_, _, _, _| {
                            *observed.borrow_mut() = Some(layout.bounds());
                        },
                    ))
            },
        );
        let bounds = observed_bounds.borrow().expect("canvas painted");
        assert!(
            bounds.size.width > px(0.) && bounds.origin.y >= px(120.),
            "StyledText under empty clip must still prepaint its layout bounds: {bounds:?}"
        );
    }

    #[gpui::test]
    fn interactive_div_base_style_fast_path_matches_conditional_transition(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;

        struct InteractiveRowView {
            clicks: Rc<Cell<usize>>,
        }

        impl Render for InteractiveRowView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.clicks.clone();
                div().w(px(200.)).h(px(100.)).child(
                    div()
                        .id("interactive-row")
                        .mt(px(30.))
                        .ml(px(10.))
                        .w(px(180.))
                        .h(px(40.))
                        .overflow_hidden()
                        .bg(crate::blue())
                        .border_1()
                        .border_color(crate::black())
                        .rounded(px(4.))
                        .text_color(crate::white())
                        .hover(|s| s.bg(crate::green()))
                        .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                        .child("row label"),
                )
            }
        }

        let clicks = Rc::new(Cell::new(0));
        let (_view, mut cx) = cx.add_window_view(|_, _| InteractiveRowView {
            clicks: clicks.clone(),
        });
        cx.update(|window, cx| window.draw(cx));

        let initial_bg = cx.update(|window, _| {
            assert!(
                !window.rendered_frame.scene.quads.is_empty(),
                "interactive row should paint its base style quad"
            );
            window.rendered_frame.scene.quads[0].background
        });
        assert_eq!(initial_bg, crate::blue().into());

        // Hover the row and confirm the conditional hover style path activates cleanly.
        cx.simulate_mouse_move(point(px(20.), px(45.)), None, Modifiers::none());
        let hovered_bg = cx.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.scene.quads[0].background
        });
        assert_eq!(hovered_bg, crate::green().into());

        // Clicking while hovered triggers the interactive listener.
        cx.simulate_click(point(px(20.), px(45.)), Modifiers::none());
        assert_eq!(clicks.get(), 1);

        // Moving away restores the base style fast path cleanly.
        cx.simulate_mouse_move(point(px(5.), px(5.)), None, Modifiers::none());
        let unhovered_bg = cx.update(|window, cx| {
            window.draw(cx);
            window.rendered_frame.scene.quads[0].background
        });
        assert_eq!(unhovered_bg, crate::blue().into());
    }
}
