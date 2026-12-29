use crate::app::AccessRecording;
use crate::window::frame_records::FrameRecordId;
use crate::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, EntityId, GlobalElementId, Pixels,
    SharedString, Size, TextStyle, Window, WindowAppearance,
};

/// What [`Window::prepaint_view`] leaves for [`Window::paint_view`].
pub struct PrepaintedView {
    /// `None` when the previous frame's output is reused.
    pub(crate) element: Option<AnyElement>,
    /// Where a cached view is recorded. A view shown in several places can have the same
    /// element state in all of them, which only keeps the record of the last one.
    record: Option<FrameRecordId>,
}

impl PrepaintedView {
    pub(crate) fn uncached(element: AnyElement) -> Self {
        Self {
            element: Some(element),
            record: None,
        }
    }
}

struct ViewRecording {
    record: FrameRecordId,
    cache_key: Option<ViewCacheKey>,
    deferred_parent_depth: Option<u32>,
    /// Reads from both phases, restored during prepaint replay so the window stays subscribed.
    accessed_entities: AccessRecording,
    corner_curve: crate::CornerCurve,
    /// A hover style can clip the view in paint and not in prepaint, or the other way round.
    painted_clip: Option<PaintedClip>,
    /// Whether the view was drawn with accessibility active and gave the tree nothing in
    /// either phase. The tree is built anew in every draw, so only such a view can be reused
    /// while accessibility is active.
    a11y_empty: bool,
}

type PaintedClip = (ContentMask<Pixels>, Option<crate::Point<Pixels>>);

#[derive(PartialEq)]
struct ViewCacheKey {
    bounds: Bounds<Pixels>,
    content_mask: ContentMask<Pixels>,
    content_clip_end: Option<crate::Point<Pixels>>,
    text_style: TextStyle,
    appearance: WindowAppearance,
    image_cache_id: Option<EntityId>,
    rem_size: Pixels,
    client_inset: Option<Pixels>,
    /// Stored as bits so that a NaN opacity still matches itself.
    opacity_bits: u32,
    font_generation: usize,
    /// Whether the view is inside the focused element, which decides its `in_focus` styles.
    within_focused: bool,
}

impl Window {
    fn deferred_groups_match(
        &self,
        record: FrameRecordId,
        parent_depth: u32,
        inherited: &dyn Fn(&SharedString) -> Option<bool>,
    ) -> bool {
        let frame = &self.rendered_frame;
        frame.records.deferred_groups_match(record, |id| {
            let draw = &frame.deferred_draws[id];
            let Some(record) = draw.record else {
                return false;
            };
            let lookup = |name: &SharedString| {
                draw.groups
                    .iter()
                    .rev()
                    .find(|group| group.depth > parent_depth && group.name == *name)
                    .map(|group| group.contains_mouse)
                    .or_else(|| inherited(name))
            };
            frame
                .records
                .outer_groups_match(record, 0, &|id| id.is_hovered(self), &|name| {
                    lookup(name).map(|inside| (0, inside))
                })
                && self.deferred_groups_match(record, 0, &lookup)
        })
    }

    #[inline(never)]
    pub(crate) fn prepaint_view(
        &mut self,
        entity_id: EntityId,
        global_id: Option<&GlobalElementId>,
        bounds: Bounds<Pixels>,
        element: &mut Option<AnyElement>,
        cx: &mut App,
        render: &mut dyn FnMut(&mut Window, &mut App) -> AnyElement,
    ) -> PrepaintedView {
        self.set_view_id(entity_id);
        self.with_rendered_view(entity_id, |window| {
            if let Some(mut element) = element.take() {
                element.prepaint(window, cx);
                return PrepaintedView::uncached(element);
            }

            window.with_element_state_mut::<ViewRecording, _>(global_id.unwrap(), |slot, window| {
                let cache_key = ViewCacheKey {
                    bounds,
                    content_mask: window.content_mask(),
                    content_clip_end: window.content_clip_end,
                    text_style: window.text_style(),
                    appearance: window.appearance(),
                    image_cache_id: window
                        .image_cache_stack
                        .last()
                        .map(|cache| cache.entity_id()),
                    rem_size: window.rem_size(),
                    client_inset: window.client_inset(),
                    opacity_bits: window.element_opacity().to_bits(),
                    font_generation: window.text_system().font_generation(),
                    within_focused: window.focus.is_some_and(|focused| {
                        window
                            .rendered_frame
                            .dispatch_tree
                            .active_path_contains_focus(focused)
                    }),
                };

                if let Some(recording) = slot.as_ref()
                    && window.rendered_frame.records.is_reusable(recording.record)
                    && recording.cache_key.as_ref() == Some(&cache_key)
                    && window.outer_groups_match(recording.record)
                    && !window.refreshing
                    // What the recording deferred must not be drawn.
                    && !window.in_invisible_element
                    // A reused view gives the accessibility tree nothing, and what it
                    // deferred is not prepainted again.
                    && (!window.is_a11y_active()
                        || (recording.a11y_empty && recording.deferred_parent_depth.is_none()))
                    && !window.is_view_dirty(entity_id)
                    && recording.deferred_parent_depth.is_none_or(|depth| {
                        depth == window.rendered_frame.records.depth() as u32
                            && window.deferred_groups_match(recording.record, depth, &|name| {
                                window
                                    .prepaint_group_hover
                                    .iter()
                                    .rev()
                                    .find(|group| group.name == *name)
                                    .map(|group| group.contains_mouse)
                            })
                    })
                {
                    window.reuse_prepaint_record(recording.record);
                    cx.replay_accessed_entities(&recording.accessed_entities);
                    return PrepaintedView {
                        element: None,
                        record: Some(recording.record),
                    };
                }

                let first_draw = window.rendered_frame.active_deferred_draws.len();
                let a11y_before = window.a11y.contributions();
                let (record, (element, accessed_entities)) = window.record_prepaint(|window| {
                    cx.detect_accessed_entities(|cx| {
                        let mut element = render(window, cx);
                        element.layout_as_root(
                            Size::<AvailableSpace>::from(bounds.size),
                            window,
                            cx,
                        );
                        element.prepaint_at(bounds.origin, window, cx);
                        element
                    })
                });

                if let Some(last) = slot.as_ref() {
                    let records = &mut window.rendered_frame.records;
                    records.repeat_lines_of(last.record, record);
                }
                *slot = Some(ViewRecording {
                    record,
                    cache_key: Some(cache_key),
                    deferred_parent_depth: (window.rendered_frame.active_deferred_draws.len()
                        > first_draw)
                        .then(|| window.rendered_frame.records.depth() as u32),
                    accessed_entities,
                    corner_curve: window.corner_curve,
                    painted_clip: None,
                    a11y_empty: window.a11y.is_active()
                        && window.a11y.contributions() == a11y_before,
                });
                PrepaintedView {
                    element: Some(element),
                    record: Some(record),
                }
            })
        })
    }

    #[inline(never)]
    pub(crate) fn paint_view(
        &mut self,
        entity_id: EntityId,
        global_id: Option<&GlobalElementId>,
        prepainted: &mut PrepaintedView,
        cx: &mut App,
    ) {
        let PrepaintedView { element, record } = prepainted;
        self.with_rendered_view(entity_id, |window| {
            let Some(record) = *record else {
                element.as_mut().unwrap().paint(window, cx);
                return;
            };

            window.with_element_state_mut::<ViewRecording, _>(
                global_id.unwrap(),
                |recording, window| {
                    // Another place that shows the view may have replaced this one's recording.
                    let recording = recording
                        .as_mut()
                        .filter(|recording| recording.record == record);

                    // Hover and drag-over styles use the current frame's hit test, which isn't
                    // known until prepaint finishes.
                    let opacity_changed = recording
                        .as_ref()
                        .and_then(|recording| recording.cache_key.as_ref())
                        .is_none_or(|key| key.opacity_bits != window.element_opacity().to_bits());
                    let corner_curve = window.corner_curve;
                    let curve_changed = recording
                        .as_ref()
                        .is_some_and(|recording| recording.corner_curve != corner_curve);
                    let clip = (window.content_mask(), window.content_clip_end);
                    let clip_changed = recording
                        .as_ref()
                        .is_some_and(|recording| recording.painted_clip.as_ref() != Some(&clip));
                    if let Some(element) = element {
                        let a11y_before = window.a11y.contributions();
                        window.record_paint(record, |window| {
                            let paint = |cx: &mut App| element.paint(window, cx);
                            match &recording {
                                Some(recording) => {
                                    cx.extend_accessed_entities(&recording.accessed_entities, paint)
                                }
                                None => cx.detect_accessed_entities(paint).0,
                            }
                        });
                        if let Some(recording) = recording {
                            recording.a11y_empty &= window.a11y.contributions() == a11y_before;
                            recording.corner_curve = corner_curve;
                            recording.painted_clip = Some(clip);
                            if opacity_changed {
                                recording.cache_key = None;
                            }
                        }
                    } else {
                        window.reuse_paint_record(record);
                        window.rebind_reused_outer_groups(record, cx);
                        if opacity_changed || curve_changed || clip_changed {
                            window.request_animation_frame();
                        }
                    }
                },
            );
        });
    }
}

#[cfg(test)]
mod a11y_reuse_tests;

#[cfg(test)]
mod corner_curve_tests;

#[cfg(test)]
mod hover_clip_tests;

#[cfg(test)]
#[gpui::test]
fn cached_view_follows_client_inset(cx: &mut crate::TestAppContext) {
    use crate::{
        AppContext, Context, Entity, IntoElement, Render, StyleRefinement, Styled, div, px,
    };

    struct Child {
        renders: usize,
        inset: Option<Pixels>,
    }

    impl Render for Child {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            self.inset = window.client_inset();
            div()
        }
    }

    struct Root(Entity<Child>);

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0
                .clone()
                .cached(StyleRefinement::default().size(px(40.)))
        }
    }

    let child = cx.new(|_| Child {
        renders: 0,
        inset: None,
    });
    let (root, mut cx) = cx.add_window_view(|_, _| Root(child.clone()));
    let cx = &mut cx;
    let mut draw = |inset| {
        cx.update(|window, _| window.set_client_inset(inset));
        root.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        child.read_with(cx, |child, _| (child.renders, child.inset))
    };

    let (initial, inset) = draw(px(4.));
    assert_eq!(inset, Some(px(4.)));
    assert_eq!(draw(px(8.)), (initial + 1, Some(px(8.))));
    assert_eq!(draw(px(8.)), (initial + 1, Some(px(8.))));
}
