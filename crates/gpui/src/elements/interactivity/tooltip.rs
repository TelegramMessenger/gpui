use crate::{
    AnyTooltip, AnyView, App, Bounds, DispatchPhase, EntityId, FileDropEvent, HitboxId,
    LongPressEvent, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    ScrollEvent, Task, TooltipId, TouchPhase, Window,
    window::{PendingTooltipCheck, PendingTooltipUpdate},
};
use std::{
    any::{Any, TypeId},
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

pub(super) const DEFAULT_TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(500);
const HOVERABLE_TOOLTIP_HIDE_DELAY: Duration = Duration::from_millis(500);

type BuildTooltip = Rc<dyn Fn(&mut Window, &mut App) -> Option<(AnyView, bool)>>;
type CheckTooltipHover = Rc<dyn Fn(&Window, TooltipHitTest) -> bool>;

#[derive(Clone, Copy)]
pub(in crate::elements) enum TooltipHitTest {
    Hitboxes,
    Frame,
}

impl TooltipHitTest {
    pub(in crate::elements) fn is_hovered(self, hitbox: HitboxId, window: &Window) -> bool {
        match self {
            Self::Hitboxes => hitbox.is_hovered_at(window.mouse_position(), window),
            Self::Frame => hitbox.hit_test(window),
        }
    }
}

pub(in crate::elements) enum ActiveTooltip {
    /// Currently delaying before showing the tooltip.
    WaitingForShow {
        /// The builder from the latest paint, since the element can change during the delay.
        build_tooltip: BuildTooltip,
        show_delay: Duration,
        _check: Rc<PendingTooltipCheck>,
        drag_generation: u64,
        show_task: Task<()>,
        interrupted: bool,
    },
    /// Tooltip is visible, element was hovered or for hoverable tooltips, the tooltip was hovered.
    Visible {
        tooltip: AnyTooltip,
        is_hoverable: bool,
        drag_generation: u64,
    },
    /// Tooltip is visible and hoverable, but the mouse is no longer hovering. Currently delaying
    /// before hiding it.
    WaitingForHide {
        tooltip: AnyTooltip,
        drag_generation: u64,
        _task: Task<()>,
    },
}

impl ActiveTooltip {
    fn drag_generation(&self) -> u64 {
        match self {
            Self::WaitingForShow {
                drag_generation, ..
            }
            | Self::Visible {
                drag_generation, ..
            }
            | Self::WaitingForHide {
                drag_generation, ..
            } => *drag_generation,
        }
    }
}

fn clear_active_tooltip_for_drag(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    long_press_tooltip_active: &Cell<bool>,
    current_view: EntityId,
    cx: &mut App,
) {
    let drag_generation = cx.drag_generation();
    let should_clear = cx.has_active_drag()
        || active_tooltip
            .borrow()
            .as_ref()
            .is_some_and(|tooltip| tooltip.drag_generation() != drag_generation);
    if !should_clear {
        return;
    }
    long_press_tooltip_active.set(false);
    let should_notify = matches!(
        active_tooltip.borrow_mut().take(),
        Some(ActiveTooltip::Visible { .. } | ActiveTooltip::WaitingForHide { .. })
    );
    if should_notify {
        cx.notify(current_view);
    }
}

fn clear_active_tooltip(active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>, window: &mut Window) {
    let previous = active_tooltip.borrow_mut().take();
    match previous {
        None | Some(ActiveTooltip::WaitingForShow { .. }) => {}
        Some(ActiveTooltip::Visible { .. } | ActiveTooltip::WaitingForHide { .. }) => {
            window.refresh();
        }
    }
}

fn clear_active_tooltip_if_dismissible(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_id: Option<TooltipId>,
    window: &mut Window,
) {
    let should_clear = match active_tooltip.borrow().as_ref() {
        Some(ActiveTooltip::WaitingForShow { .. }) => true,
        Some(ActiveTooltip::Visible {
            is_hoverable: false,
            ..
        }) => !tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window)),
        _ => false,
    };
    if should_clear {
        clear_active_tooltip(active_tooltip, window);
    }
}

pub(in crate::elements) fn set_tooltip_on_window(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    window: &mut Window,
) -> Option<TooltipId> {
    let tooltip = match active_tooltip.borrow().as_ref() {
        None => return None,
        Some(ActiveTooltip::WaitingForShow { .. }) => return None,
        Some(ActiveTooltip::Visible { tooltip, .. }) => tooltip.clone(),
        Some(ActiveTooltip::WaitingForHide { tooltip, .. }) => tooltip.clone(),
    };
    Some(window.set_tooltip(tooltip))
}

pub(in crate::elements) fn register_tooltip_mouse_handlers(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_id: Option<TooltipId>,
    build_tooltip: BuildTooltip,
    check_is_hovered: Rc<dyn Fn(&Window) -> bool>,
    check_tooltip_hover: CheckTooltipHover,
    long_press_tooltip_active: Rc<Cell<bool>>,
    show_delay: Option<Duration>,
    window: &mut Window,
) {
    let current_view = window.current_view();
    let show_delay = show_delay.unwrap_or(DEFAULT_TOOLTIP_SHOW_DELAY);
    let active_tooltip = active_tooltip.clone();

    if let Some(ActiveTooltip::WaitingForShow {
        build_tooltip: pending,
        show_delay: pending_delay,
        ..
    }) = active_tooltip.borrow_mut().as_mut()
    {
        *pending = build_tooltip.clone();
        *pending_delay = show_delay;
    }

    window.on_any_mouse_event(
        move |event: &dyn Any, phase: DispatchPhase, window: &mut Window, cx: &mut App| {
            let event_type = event.type_id();
            if event_type == TypeId::of::<MouseMoveEvent>() {
                handle_tooltip_mouse_move(
                    &active_tooltip,
                    &build_tooltip,
                    &check_is_hovered,
                    &check_tooltip_hover,
                    &long_press_tooltip_active,
                    tooltip_id,
                    current_view,
                    phase,
                    show_delay,
                    window,
                    cx,
                );
            } else if event_type == TypeId::of::<MouseUpEvent>()
                || event_type == TypeId::of::<FileDropEvent>()
            {
                clear_active_tooltip_for_drag(
                    &active_tooltip,
                    &long_press_tooltip_active,
                    current_view,
                    cx,
                );
            } else if event_type == TypeId::of::<MouseDownEvent>()
                || event_type == TypeId::of::<ScrollEvent>()
            {
                clear_active_tooltip_for_drag(
                    &active_tooltip,
                    &long_press_tooltip_active,
                    current_view,
                    cx,
                );
                // A press or scroll changes the target under the pointer, so cancel any pending
                // tooltip and dismiss non-hoverable tooltips when the tooltip itself isn't hovered.
                clear_active_tooltip_if_dismissible(&active_tooltip, tooltip_id, window);
            } else if event_type == TypeId::of::<MouseExitEvent>() {
                // No mouse move reports that the pointer left the window.
                clear_active_tooltip(&active_tooltip, window);
            } else if event_type == TypeId::of::<LongPressEvent>()
                && phase.bubble()
                && let Some(event) = event.downcast_ref::<LongPressEvent>()
            {
                match event.phase {
                    TouchPhase::Started
                        if !cx.has_active_drag()
                            && !window.default_prevented()
                            && check_is_hovered(window) =>
                    {
                        if show_tooltip(
                            &active_tooltip,
                            &build_tooltip,
                            &check_tooltip_hover,
                            Some(long_press_tooltip_active.clone()),
                            current_view,
                            window,
                            cx,
                        ) {
                            long_press_tooltip_active.set(true);
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled
                        if long_press_tooltip_active.get() =>
                    {
                        cx.stop_propagation();
                    }
                    TouchPhase::Started
                    | TouchPhase::Moved
                    | TouchPhase::Ended
                    | TouchPhase::Cancelled => {}
                }
            }
        },
    );
}

fn handle_tooltip_mouse_move(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    build_tooltip: &BuildTooltip,
    check_is_hovered: &Rc<dyn Fn(&Window) -> bool>,
    check_tooltip_hover: &CheckTooltipHover,
    long_press_tooltip_active: &Cell<bool>,
    tooltip_id: Option<TooltipId>,
    current_view: EntityId,
    phase: DispatchPhase,
    show_delay: Duration,
    window: &mut Window,
    cx: &mut App,
) {
    // Separates logic for what mutation should occur from applying it, to avoid overlapping
    // RefCell borrows.
    enum Action {
        None,
        CancelShow,
        ScheduleShow,
        Hide,
        CheckVisible,
    }

    clear_active_tooltip_for_drag(active_tooltip, long_press_tooltip_active, current_view, cx);
    if cx.has_active_drag() {
        return;
    }

    let action = match active_tooltip.borrow().as_ref() {
        None => {
            if phase.bubble() && check_is_hovered(window) {
                Action::ScheduleShow
            } else {
                Action::None
            }
        }
        Some(ActiveTooltip::WaitingForShow { interrupted, .. }) => {
            if *interrupted || !check_is_hovered(window) {
                Action::CancelShow
            } else {
                Action::None
            }
        }
        Some(ActiveTooltip::Visible { is_hoverable, .. }) => {
            if phase.capture()
                && !check_is_hovered(window)
                && (!*is_hoverable
                    || !tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window)))
            {
                if !*is_hoverable && !long_press_tooltip_active.get() {
                    Action::Hide
                } else {
                    Action::CheckVisible
                }
            } else {
                Action::None
            }
        }
        Some(ActiveTooltip::WaitingForHide { .. }) => {
            if phase.capture()
                && (check_is_hovered(window)
                    || tooltip_id.is_some_and(|tooltip_id| tooltip_id.is_hovered(window)))
            {
                Action::CheckVisible
            } else {
                Action::None
            }
        }
    };

    match action {
        Action::None => {}
        Action::CancelShow => {
            // Cancel waiting to show tooltip when it is no longer hovered.
            active_tooltip.borrow_mut().take();
        }
        Action::ScheduleShow => {
            schedule_tooltip_show(
                active_tooltip,
                build_tooltip,
                check_tooltip_hover,
                current_view,
                show_delay,
                window,
                cx,
            );
        }
        Action::Hide => {
            active_tooltip.borrow_mut().take();
            cx.notify(current_view);
        }
        Action::CheckVisible => cx.notify(current_view),
    }
}

#[cold]
fn schedule_tooltip_show(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    build_tooltip: &BuildTooltip,
    check_tooltip_hover: &CheckTooltipHover,
    current_view: EntityId,
    show_delay: Duration,
    window: &mut Window,
    cx: &mut App,
) {
    let drag_generation = cx.drag_generation();
    let check: Rc<PendingTooltipCheck> = Rc::new({
        let weak_active_tooltip = Rc::downgrade(active_tooltip);
        let check_tooltip_hover = check_tooltip_hover.clone();
        move |update, window, cx| {
            let Some(active_tooltip) = weak_active_tooltip.upgrade() else {
                return false;
            };
            let mut active = active_tooltip.borrow_mut();
            let Some(ActiveTooltip::WaitingForShow {
                show_delay,
                show_task,
                interrupted,
                ..
            }) = active.as_mut()
            else {
                return false;
            };
            if matches!(update, PendingTooltipUpdate::Scroll)
                || window.pointer_left
                || window.last_input_was_keyboard()
                || cx.has_active_drag()
                || cx.drag_generation() != drag_generation
            {
                active.take();
                return false;
            }
            if !check_tooltip_hover(window, TooltipHitTest::Frame) {
                *interrupted = true;
            } else if std::mem::take(interrupted) {
                *show_task = tooltip_show_task(
                    &active_tooltip,
                    &check_tooltip_hover,
                    current_view,
                    *show_delay,
                    window,
                    cx,
                );
            }
            true
        }
    });
    let show_task = tooltip_show_task(
        active_tooltip,
        check_tooltip_hover,
        current_view,
        show_delay,
        window,
        cx,
    );
    active_tooltip
        .borrow_mut()
        .replace(ActiveTooltip::WaitingForShow {
            build_tooltip: build_tooltip.clone(),
            show_delay,
            _check: check.clone(),
            drag_generation,
            show_task,
            interrupted: false,
        });
    window.track_pending_tooltip(&check);
}

fn tooltip_show_task(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    check_tooltip_hover: &CheckTooltipHover,
    current_view: EntityId,
    show_delay: Duration,
    window: &mut Window,
    cx: &mut App,
) -> Task<()> {
    let drag_generation = cx.drag_generation();
    window.spawn(cx, {
        let weak_active_tooltip = Rc::downgrade(active_tooltip);
        let check_tooltip_hover = check_tooltip_hover.clone();
        async move |cx| {
            cx.background_executor().timer(show_delay).await;
            let Some(active_tooltip) = weak_active_tooltip.upgrade() else {
                return;
            };
            cx.update(|window, cx| {
                // Tooltips aren't drawn during a drag, so one shown now would pop up as
                // soon as the drag ends.
                if cx.has_active_drag()
                    || cx.drag_generation() != drag_generation
                    || window.pointer_left
                    || !check_tooltip_hover(window, TooltipHitTest::Hitboxes)
                {
                    active_tooltip.borrow_mut().take();
                    return;
                }
                let build_tooltip = match active_tooltip.borrow().as_ref() {
                    Some(ActiveTooltip::WaitingForShow { build_tooltip, .. }) => {
                        build_tooltip.clone()
                    }
                    None
                    | Some(
                        ActiveTooltip::Visible { .. } | ActiveTooltip::WaitingForHide { .. },
                    ) => return,
                };
                show_tooltip(
                    &active_tooltip,
                    &build_tooltip,
                    &check_tooltip_hover,
                    None,
                    current_view,
                    window,
                    cx,
                );
            })
            .ok();
        }
    })
}

fn show_tooltip(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    build_tooltip: &BuildTooltip,
    check_tooltip_hover: &CheckTooltipHover,
    long_press_tooltip_active: Option<Rc<Cell<bool>>>,
    current_view: EntityId,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let drag_generation = cx.drag_generation();
    let cleanup_latch = long_press_tooltip_active.as_ref().map(Rc::downgrade);
    let new_tooltip = build_tooltip(window, cx).map(|(view, tooltip_is_hoverable)| {
        let weak_active_tooltip = Rc::downgrade(active_tooltip);
        let check_tooltip_hover = check_tooltip_hover.clone();
        ActiveTooltip::Visible {
            tooltip: AnyTooltip {
                view,
                mouse_position: window.mouse_position(),
                check_visible_and_update: Rc::new(move |tooltip_bounds, window, cx| {
                    if let Some(active) = long_press_tooltip_active.as_ref()
                        && active.get()
                    {
                        if !cx.has_active_drag() && cx.drag_generation() == drag_generation {
                            return true;
                        }
                        active.set(false);
                    }
                    let Some(active_tooltip) = weak_active_tooltip.upgrade() else {
                        return false;
                    };
                    handle_tooltip_check_visible_and_update(
                        &active_tooltip,
                        tooltip_is_hoverable,
                        &check_tooltip_hover,
                        tooltip_bounds,
                        current_view,
                        window,
                        cx,
                    )
                }),
            },
            is_hoverable: tooltip_is_hoverable,
            drag_generation,
        }
    });
    if let (Some(cleanup_latch), Some(ActiveTooltip::Visible { tooltip, .. })) =
        (cleanup_latch, new_tooltip.as_ref())
    {
        let weak_active_tooltip = Rc::downgrade(active_tooltip);
        // Пока палец удерживается, мышь может показать другую подсказку на том же элементе.
        let owner = Rc::downgrade(&tooltip.check_visible_and_update);
        window.set_long_press_cleanup(move |window| {
            if let Some(latch) = cleanup_latch.upgrade() {
                latch.set(false);
            }
            if let Some(active_tooltip) = weak_active_tooltip.upgrade() {
                let is_long_press_tooltip = match active_tooltip.borrow().as_ref() {
                    Some(
                        ActiveTooltip::Visible { tooltip, .. }
                        | ActiveTooltip::WaitingForHide { tooltip, .. },
                    ) => owner.ptr_eq(&Rc::downgrade(&tooltip.check_visible_and_update)),
                    None | Some(ActiveTooltip::WaitingForShow { .. }) => false,
                };
                if is_long_press_tooltip {
                    clear_active_tooltip(&active_tooltip, window);
                }
            }
        });
    }
    let did_show = new_tooltip.is_some();
    *active_tooltip.borrow_mut() = new_tooltip;
    window.refresh();
    did_show
}

/// Updates a visible tooltip after the pointer moved to a part of the element that can have another
/// tooltip or none. The tooltip stays where it was shown.
pub(in crate::elements) fn rebuild_visible_tooltip(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    build_tooltip: &dyn Fn(&mut Window, &mut App) -> Option<(AnyView, bool)>,
    current_view: EntityId,
    window: &mut Window,
    cx: &mut App,
) {
    let (tooltip, drag_generation) = match active_tooltip.borrow().as_ref() {
        Some(ActiveTooltip::Visible {
            tooltip,
            drag_generation,
            ..
        }) => (tooltip.clone(), *drag_generation),
        None
        | Some(ActiveTooltip::WaitingForShow { .. } | ActiveTooltip::WaitingForHide { .. }) => {
            return;
        }
    };
    if cx.has_active_drag() || cx.drag_generation() != drag_generation {
        active_tooltip.borrow_mut().take();
        cx.notify(current_view);
        return;
    }
    let new_tooltip =
        build_tooltip(window, cx).map(|(view, is_hoverable)| ActiveTooltip::Visible {
            tooltip: AnyTooltip { view, ..tooltip },
            is_hoverable,
            drag_generation,
        });
    *active_tooltip.borrow_mut() = new_tooltip;
    cx.notify(current_view);
}

/// Returns a callback which will be called by window prepaint to update tooltip visibility. The
/// purpose of doing this logic here instead of the mouse move handler is that the mouse move
/// handler won't get called when the element is not painted (e.g. via use of `visible_on_hover`).
fn handle_tooltip_check_visible_and_update(
    active_tooltip: &Rc<RefCell<Option<ActiveTooltip>>>,
    tooltip_is_hoverable: bool,
    check_tooltip_hover: &CheckTooltipHover,
    tooltip_bounds: Bounds<Pixels>,
    current_view: EntityId,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let drag_generation = cx.drag_generation();
    if cx.has_active_drag()
        || active_tooltip
            .borrow()
            .as_ref()
            .is_some_and(|tooltip| tooltip.drag_generation() != drag_generation)
    {
        if active_tooltip.borrow_mut().take().is_some() {
            // Prepaint can't schedule a frame. Drop the cached request on the next draw.
            cx.defer(move |cx| cx.notify(current_view));
        }
        return false;
    }

    // Separates logic for what mutation should occur from applying it, to avoid overlapping RefCell
    // borrows.
    enum Action {
        None,
        Hide,
        ScheduleHide(AnyTooltip),
        CancelHide(AnyTooltip),
    }

    let is_hovered = !window.pointer_left
        && (check_tooltip_hover(window, TooltipHitTest::Hitboxes)
            || (tooltip_is_hoverable && tooltip_bounds.contains(&window.mouse_position())));
    let action = match active_tooltip.borrow().as_ref() {
        Some(ActiveTooltip::Visible { tooltip, .. }) => {
            if is_hovered {
                Action::None
            } else {
                if tooltip_is_hoverable {
                    Action::ScheduleHide(tooltip.clone())
                } else {
                    Action::Hide
                }
            }
        }
        Some(ActiveTooltip::WaitingForHide { tooltip, .. }) => {
            if is_hovered {
                Action::CancelHide(tooltip.clone())
            } else {
                Action::None
            }
        }
        None | Some(ActiveTooltip::WaitingForShow { .. }) => Action::None,
    };

    match action {
        Action::None => {}
        Action::Hide => {
            // Prepaint can't schedule a frame. Drop the cached request on the next draw.
            if active_tooltip.borrow_mut().take().is_some() {
                cx.defer(move |cx| cx.notify(current_view));
            }
        }
        Action::ScheduleHide(tooltip) => {
            let delayed_hide_task = window.spawn(cx, {
                let weak_active_tooltip = Rc::downgrade(active_tooltip);
                async move |cx| {
                    cx.background_executor()
                        .timer(HOVERABLE_TOOLTIP_HIDE_DELAY)
                        .await;
                    let Some(active_tooltip) = weak_active_tooltip.upgrade() else {
                        return;
                    };
                    if active_tooltip.borrow_mut().take().is_some() {
                        cx.update(|window, _cx| window.refresh()).ok();
                    }
                }
            });
            active_tooltip
                .borrow_mut()
                .replace(ActiveTooltip::WaitingForHide {
                    tooltip,
                    drag_generation,
                    _task: delayed_hide_task,
                });
        }
        Action::CancelHide(tooltip) => {
            // Cancel waiting to hide tooltip when it becomes hovered.
            active_tooltip.borrow_mut().replace(ActiveTooltip::Visible {
                tooltip,
                is_hoverable: true,
                drag_generation,
            });
        }
    }

    active_tooltip.borrow().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppContext as _, Context, ExternalPaths, InputEvent as _, InteractiveElement as _,
        IntoElement, Modifiers, MouseButton, ParentElement as _, Render, ScrollDelta,
        StatefulInteractiveElement as _, Styled as _, TestAppContext, canvas, div, point, px,
    };

    struct TooltipLabel;

    impl Render for TooltipLabel {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().child("tip")
        }
    }

    #[gpui::test]
    fn cached_view_releases_hidden_tooltips(cx: &mut TestAppContext) {
        use crate::prelude::FluentBuilder as _;

        struct Tooltip(Rc<Cell<usize>>);

        impl Render for Tooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().size(px(10.))
            }
        }

        #[derive(Clone, Default)]
        struct Target {
            tooltip: Rc<Cell<Option<crate::WeakEntity<Tooltip>>>>,
            renders: Rc<Cell<usize>>,
        }

        impl Render for Target {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let target = self.clone();
                div().id("target").size_full().tooltip(move |_, cx| {
                    let tooltip = cx.new(|_| Tooltip(target.renders.clone()));
                    target.tooltip.set(Some(tooltip.downgrade()));
                    tooltip.into()
                })
            }
        }

        struct Root {
            target: crate::Entity<Target>,
            covered: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let target = self
                    .target
                    .clone()
                    .cached(crate::StyleRefinement::default().size(px(50.)));
                div().size_full().child(target).when(self.covered, |root| {
                    root.child(crate::deferred(
                        div().absolute().top_0().size(px(100.)).occlude(),
                    ))
                })
            }
        }

        let results = [false, true].map(|cover| {
            let target = Target::default();
            let (root, cx) = cx.add_window_view(|_, cx| Root {
                target: cx.new(|_| target.clone()),
                covered: false,
            });
            cx.simulate_mouse_move(point(px(10.), px(10.)), None, Modifiers::none());
            cx.background_executor
                .advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
            cx.run_until_parked();
            let tooltip = target.tooltip.take().unwrap();
            assert!(tooltip.upgrade().is_some());
            assert!(target.renders.get() > 0);

            let mut renders = target.renders.get();
            if cover {
                root.update(cx, |root, cx| {
                    root.covered = true;
                    cx.notify();
                });
                cx.run_until_parked();
                // Prepaint lays out the tooltip before it detects the cover.
                renders = target.renders.get();
            } else {
                cx.simulate_mouse_move(point(px(80.), px(80.)), None, Modifiers::none());
            }

            for _ in 0..2 {
                root.update(cx, |_, cx| cx.notify());
                cx.run_until_parked();
            }
            (tooltip.upgrade().is_none(), target.renders.get() - renders)
        });
        assert_eq!(
            results,
            [(true, 0), (true, 0)],
            "(released, extra renders) on pointer leave and cover"
        );
    }

    enum HoverInterruption {
        Layout,
        Offset,
        Cover,
        Remove,
        ScrollEvent,
        CapturedScrollEvent,
        Keyboard,
        Visible,
    }

    fn check_tooltip_after_interruption(cx: &mut TestAppContext, interruption: HoverInterruption) {
        use crate::prelude::FluentBuilder as _;

        struct Target;

        impl Render for Target {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                struct Tooltip;

                impl Render for Tooltip {
                    fn render(
                        &mut self,
                        _: &mut Window,
                        _: &mut Context<Self>,
                    ) -> impl IntoElement {
                        div()
                            .size(px(10.))
                            .debug_selector(|| "pending-tooltip".into())
                    }
                }

                div()
                    .id("target")
                    .size_full()
                    .tooltip(|_, cx| cx.new(|_| Tooltip).into())
            }
        }

        struct Root {
            target: crate::Entity<Target>,
            scroll: crate::ScrollHandle,
            spacer: f32,
            covered: bool,
            removed: bool,
            capture_scroll: bool,
        }

        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let target = self
                    .target
                    .clone()
                    .cached(crate::StyleRefinement::default().size(px(50.)));
                div()
                    .size_full()
                    .when(self.capture_scroll, |root| {
                        root.child(
                            canvas(
                                |_, _, _| {},
                                |_, _, window, _| {
                                    window.on_mouse_event(|_: &ScrollEvent, phase, _, cx| {
                                        if phase.capture() {
                                            cx.stop_propagation();
                                        }
                                    });
                                },
                            )
                            .absolute()
                            .size(px(1.)),
                        )
                    })
                    .child(
                        div()
                            .id("scroll")
                            .size(px(50.))
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(div().h(px(self.spacer)).flex_none())
                            .child(
                                div()
                                    .h(px(50.))
                                    .flex_none()
                                    .when(!self.removed, |row| row.child(target)),
                            )
                            .child(div().h(px(100.)).flex_none()),
                    )
                    .when(self.covered, |root| {
                        root.child(crate::deferred(
                            div().absolute().top_0().size(px(100.)).occlude(),
                        ))
                    })
            }
        }

        let (root, cx) = cx.add_window_view(|_, cx| Root {
            target: cx.new(|_| Target),
            scroll: crate::ScrollHandle::new(),
            spacer: 0.,
            covered: false,
            removed: false,
            capture_scroll: matches!(interruption, HoverInterruption::CapturedScrollEvent),
        });
        let set_interrupted = |cx: &mut crate::VisualTestContext, interrupted| {
            let offset = if interrupted { px(-50.) } else { px(0.) };
            root.update(cx, |root, cx| {
                match interruption {
                    HoverInterruption::Offset => root.scroll.set_offset(point(px(0.), offset)),
                    HoverInterruption::Cover => root.covered = interrupted,
                    HoverInterruption::Remove => root.removed = interrupted,
                    HoverInterruption::Layout
                    | HoverInterruption::ScrollEvent
                    | HoverInterruption::CapturedScrollEvent
                    | HoverInterruption::Keyboard
                    | HoverInterruption::Visible => {
                        root.spacer = if interrupted { 50. } else { 0. }
                    }
                }
                cx.notify();
            });
            cx.run_until_parked();
            if matches!(interruption, HoverInterruption::Offset) {
                assert_eq!(root.read_with(cx, |root, _| root.scroll.offset().y), offset);
            }
        };

        let pointer = point(px(10.), px(10.));
        let delay = DEFAULT_TOOLTIP_SHOW_DELAY;
        let is_visible =
            |cx: &mut crate::VisualTestContext| cx.debug_bounds("pending-tooltip").is_some();
        cx.simulate_mouse_move(pointer, None, Modifiers::none());
        cx.run_until_parked();
        cx.executor()
            .advance_clock(if matches!(interruption, HoverInterruption::Visible) {
                delay
            } else {
                delay / 2
            });
        cx.run_until_parked();
        assert_eq!(
            is_visible(cx),
            matches!(interruption, HoverInterruption::Visible)
        );

        set_interrupted(cx, true);
        assert!(!is_visible(cx));
        match interruption {
            HoverInterruption::ScrollEvent | HoverInterruption::CapturedScrollEvent => {
                cx.simulate_event(ScrollEvent {
                    position: pointer,
                    ..Default::default()
                });
            }
            HoverInterruption::Keyboard => cx.simulate_keystrokes("a"),
            HoverInterruption::Layout
            | HoverInterruption::Offset
            | HoverInterruption::Cover
            | HoverInterruption::Remove
            | HoverInterruption::Visible => {}
        }
        set_interrupted(cx, false);

        let tick = Duration::from_millis(1);
        cx.executor().advance_clock(delay - tick);
        cx.run_until_parked();
        assert!(!is_visible(cx));

        cx.executor().advance_clock(tick);
        cx.run_until_parked();
        assert_eq!(
            is_visible(cx),
            matches!(
                interruption,
                HoverInterruption::Layout | HoverInterruption::Offset | HoverInterruption::Cover
            )
        );
    }

    #[gpui::test]
    fn pending_tooltip_restarts_after_layout_without_mouse_move(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::Layout);
    }

    #[gpui::test]
    fn pending_tooltip_restarts_after_programmatic_scroll_without_mouse_move(
        cx: &mut TestAppContext,
    ) {
        check_tooltip_after_interruption(cx, HoverInterruption::Offset);
    }

    #[gpui::test]
    fn pending_tooltip_restarts_after_cached_target_is_uncovered(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::Cover);
    }

    #[gpui::test]
    fn pending_tooltip_does_not_restart_after_remount(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::Remove);
    }

    #[gpui::test]
    fn pending_tooltip_does_not_restart_after_scroll_event(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::ScrollEvent);
    }

    #[gpui::test]
    fn pending_tooltip_does_not_restart_after_captured_scroll_event(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::CapturedScrollEvent);
    }

    #[gpui::test]
    fn pending_tooltip_does_not_restart_after_keyboard_input(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::Keyboard);
    }

    #[gpui::test]
    fn visible_tooltip_does_not_restart_after_layout(cx: &mut TestAppContext) {
        check_tooltip_after_interruption(cx, HoverInterruption::Visible);
    }

    #[gpui::test]
    fn tooltip_registers_single_mouse_listener(cx: &mut TestAppContext) {
        struct View {
            with_tooltip: bool,
        }

        impl Render for View {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let button = div().id("button").size(px(50.)).on_click(|_, _, _| {});
                if self.with_tooltip {
                    button.tooltip(|_, cx| cx.new(|_| TooltipLabel).into())
                } else {
                    button
                }
            }
        }

        let window = cx.add_window(|_, _| View {
            with_tooltip: false,
        });
        let view = window.root(cx).unwrap();
        let any_window = window.into();

        let without_tooltip = cx
            .update_window(any_window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.rendered_frame.records.count_mouse_listeners()
            })
            .unwrap();

        view.update(cx, |view, _| view.with_tooltip = true);
        let with_tooltip = cx
            .update_window(any_window, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.rendered_frame.records.count_mouse_listeners()
            })
            .unwrap();

        assert_eq!(with_tooltip - without_tooltip, 1);
    }

    #[gpui::test]
    fn idle_tooltip_skips_capture_hover_check_and_handles_events(cx: &mut TestAppContext) {
        struct View {
            active_tooltip: Rc<RefCell<Option<ActiveTooltip>>>,
            hovered: Rc<Cell<bool>>,
            hover_checks: Rc<Cell<usize>>,
            long_press_active: Rc<Cell<bool>>,
        }

        impl Render for View {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let active_tooltip = self.active_tooltip.clone();
                let hovered = self.hovered.clone();
                let hover_checks = self.hover_checks.clone();
                let long_press_active = self.long_press_active.clone();

                let prepaint_active_tooltip = active_tooltip.clone();
                canvas(
                    move |_, window, _| set_tooltip_on_window(&prepaint_active_tooltip, window),
                    move |_, tooltip_id, window, _| {
                        let build_tooltip = Rc::new(|_window: &mut Window, cx: &mut App| {
                            Some((cx.new(|_| TooltipLabel).into(), false))
                        });
                        let check_is_hovered = Rc::new({
                            let hovered = hovered.clone();
                            let hover_checks = hover_checks.clone();
                            move |_: &Window| {
                                hover_checks.set(hover_checks.get() + 1);
                                hovered.get()
                            }
                        });
                        let check_tooltip_hover = Rc::new({
                            let hovered = hovered.clone();
                            move |_: &Window, _| hovered.get()
                        });
                        register_tooltip_mouse_handlers(
                            &active_tooltip,
                            tooltip_id,
                            build_tooltip,
                            check_is_hovered,
                            check_tooltip_hover,
                            long_press_active,
                            None,
                            window,
                        );
                    },
                )
                .size(px(50.))
            }
        }

        let active_tooltip = Rc::new(RefCell::new(None));
        let hovered = Rc::new(Cell::new(false));
        let hover_checks = Rc::new(Cell::new(0));
        let long_press_active = Rc::new(Cell::new(false));

        let window = cx.add_window({
            let active_tooltip = active_tooltip.clone();
            let hovered = hovered.clone();
            let hover_checks = hover_checks.clone();
            move |_, _| View {
                active_tooltip,
                hovered,
                hover_checks,
                long_press_active,
            }
        });
        let any_window = window.into();

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(window.rendered_frame.records.count_mouse_listeners(), 1);
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert_eq!(hover_checks.get(), 1);
        assert!(active_tooltip.borrow().is_none());

        hovered.set(true);
        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert_eq!(hover_checks.get(), 2);
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        cx.update_window(any_window, |_, window, cx| {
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

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(10.), px(10.)),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseExitEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(400.), px(400.)),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());

        cx.update_window(any_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible { .. })
        ));

        cx.update_window(any_window, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseExitEvent {
                    position: point(px(10.), px(10.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
    }

    #[gpui::test]
    fn tooltip_drag_clears_pending_and_hoverable_tooltips(cx: &mut TestAppContext) {
        struct View {
            active_tooltip: Rc<RefCell<Option<ActiveTooltip>>>,
            hovered: Rc<Cell<bool>>,
            long_press_active: Rc<Cell<bool>>,
        }

        impl Render for View {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let active_tooltip = self.active_tooltip.clone();
                let hovered = self.hovered.clone();
                let long_press_active = self.long_press_active.clone();
                let prepaint_active_tooltip = active_tooltip.clone();
                canvas(
                    move |_, window, _| set_tooltip_on_window(&prepaint_active_tooltip, window),
                    move |_, tooltip_id, window, _| {
                        let build_tooltip = Rc::new(|_: &mut Window, cx: &mut App| {
                            Some((cx.new(|_| TooltipLabel).into(), true))
                        });
                        let check_is_hovered = {
                            let hovered = hovered.clone();
                            Rc::new(move |_: &Window| hovered.get())
                        };
                        let check_tooltip_hover = {
                            let hovered = hovered.clone();
                            Rc::new(move |_: &Window, _| hovered.get())
                        };
                        register_tooltip_mouse_handlers(
                            &active_tooltip,
                            tooltip_id,
                            build_tooltip,
                            check_is_hovered,
                            check_tooltip_hover,
                            long_press_active,
                            None,
                            window,
                        );
                    },
                )
                .size(px(50.))
            }
        }

        let active_tooltip = Rc::new(RefCell::new(None));
        let hovered = Rc::new(Cell::new(true));
        let long_press_active = Rc::new(Cell::new(false));
        let target = cx.add_window({
            let active_tooltip = active_tooltip.clone();
            let hovered = hovered.clone();
            let long_press_active = long_press_active.clone();
            move |_, _| View {
                active_tooltip,
                hovered,
                long_press_active,
            }
        });
        let target_window = target.into();
        let other_window = cx.add_window(|_, _| crate::Empty).into();
        let position = point(px(10.), px(10.));

        // Short drag (<500ms) from None must not schedule a delayed tooltip.
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
            assert!(active_tooltip.borrow().is_none());
            window.dispatch_event(
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(!cx.has_active_drag());
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        assert!(active_tooltip.borrow().is_none());

        // FileDropEvent::Entered must cancel an already-pending WaitingForShow timer.
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForShow { .. })
        ));
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(!cx.has_active_drag());
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert!(active_tooltip.borrow().is_none());

        // A visible hoverable tooltip is cleared on drag and does not reappear after drag ends.
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible {
                is_hoverable: true,
                ..
            })
        ));
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(!cx.has_active_drag());
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(active_tooltip.borrow().is_none());

        // Prepaint in another window clears a visible long-press tooltip and resets its latch.
        hovered.set(false);
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        hovered.set(true);
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                LongPressEvent {
                    phase: TouchPhase::Started,
                    start_position: position,
                    position,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(long_press_active.get());
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible {
                is_hoverable: true,
                ..
            })
        ));
        cx.update_window(other_window, |_, window, cx| {
            window.dispatch_event(
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
        })
        .unwrap();
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
        assert!(!long_press_active.get());
        cx.update_window(other_window, |_, window, cx| {
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(!cx.has_active_drag());
        })
        .unwrap();
        cx.run_until_parked();
        assert!(active_tooltip.borrow().is_none());

        // Prepaint in another window clears a WaitingForHide hoverable tooltip during drag.
        cx.update_window(target_window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::Visible {
                is_hoverable: true,
                ..
            })
        ));
        hovered.set(false);
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(matches!(
            active_tooltip.borrow().as_ref(),
            Some(ActiveTooltip::WaitingForHide { .. })
        ));
        cx.update_window(other_window, |_, window, cx| {
            window.dispatch_event(
                FileDropEvent::Entered {
                    position,
                    paths: ExternalPaths::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
        })
        .unwrap();
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
        cx.update_window(other_window, |_, window, cx| {
            window.dispatch_event(FileDropEvent::Exited.to_platform_input(), cx);
            assert!(!cx.has_active_drag());
        })
        .unwrap();
        cx.executor().advance_clock(HOVERABLE_TOOLTIP_HIDE_DELAY);
        cx.run_until_parked();
        cx.update_window(target_window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(active_tooltip.borrow().is_none());
    }

    #[gpui::test]
    fn single_move_local_drag_clears_tooltips_without_breaking_hoverable(cx: &mut TestAppContext) {
        #[derive(Clone, Copy)]
        struct DragPayload;

        struct CountingTooltip(Rc<Cell<usize>>);

        impl Render for CountingTooltip {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let paints = self.0.clone();
                canvas(
                    |_, _, _| {},
                    move |_, _, _, _| {
                        paints.set(paints.get() + 1);
                    },
                )
                .w(px(80.))
                .h(px(30.))
            }
        }

        struct View {
            source_builds: Rc<Cell<usize>>,
            source_paints: Rc<Cell<usize>>,
            target_builds: Rc<Cell<usize>>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let source_builds = self.source_builds.clone();
                let source_paints = self.source_paints.clone();
                let target_builds = self.target_builds.clone();
                div()
                    .size(px(400.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("drag-source")
                            .w(px(200.))
                            .h(px(80.))
                            .on_drag(DragPayload, |_, _, _, cx| cx.new(|_| crate::Empty))
                            .hoverable_tooltip(move |_, cx| {
                                source_builds.set(source_builds.get() + 1);
                                let paints = source_paints.clone();
                                cx.new(|_| CountingTooltip(paints)).into()
                            }),
                    )
                    .child(div().h(px(40.)))
                    .child(div().id("tooltip-target").w(px(200.)).h(px(80.)).tooltip(
                        move |_, cx| {
                            target_builds.set(target_builds.get() + 1);
                            cx.new(|_| TooltipLabel).into()
                        },
                    ))
            }
        }

        let source_builds = Rc::new(Cell::new(0));
        let source_paints = Rc::new(Cell::new(0));
        let target_builds = Rc::new(Cell::new(0));
        let window = cx
            .add_window({
                let source_builds = source_builds.clone();
                let source_paints = source_paints.clone();
                let target_builds = target_builds.clone();
                move |_, _| View {
                    source_builds,
                    source_paints,
                    target_builds,
                }
            })
            .into();

        let source_edge = point(px(40.), px(75.));
        let tooltip_hover = point(px(50.), px(90.));
        let source_start = point(px(40.), px(40.));
        let source_dragged = point(px(60.), px(40.));
        let target_pos = point(px(40.), px(150.));
        let neutral_pos = point(px(350.), px(350.));

        // Normal hoverable tooltip stays visible across non-drag click and pointer move onto it.
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_edge,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        assert_eq!(source_builds.get(), 1);
        source_paints.set(0);
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 1);

        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: source_edge,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: source_edge,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            assert!(!cx.has_active_drag());
            source_paints.set(0);
            window.draw(cx).clear(cx);
            assert_eq!(source_paints.get(), 1);
            window.dispatch_event(
                MouseMoveEvent {
                    position: tooltip_hover,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            source_paints.set(0);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 1);

        // Single-move local drag on the draggable element itself (with intermediate draw + MouseUp).
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: source_start,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_dragged,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: source_dragged,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            assert!(!cx.has_active_drag());
            source_paints.set(0);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 0);

        // Single-move local drag while WaitingForHide is active on the draggable element.
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_start,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        source_paints.set(0);
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(source_paints.get(), 1);
            // Move off the element and tooltip so it transitions into WaitingForHide.
            window.dispatch_event(
                MouseMoveEvent {
                    position: neutral_pos,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: source_start,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_dragged,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: source_dragged,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            assert!(!cx.has_active_drag());
            source_paints.set(0);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 0);

        // Single-move local drag ended programmatically without an intermediate draw or MouseUp.
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_start,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        source_paints.set(0);
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 1);

        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: source_start,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: source_dragged,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            assert!(cx.stop_active_drag(window));
            source_paints.set(0);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(source_paints.get(), 0);

        // Single-move local drag directly onto a tooltip target painted after the drag source.
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseMoveEvent {
                    position: neutral_pos,
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
            assert_eq!(target_builds.get(), 0);
            window.dispatch_event(
                MouseDownEvent {
                    button: MouseButton::Left,
                    position: source_start,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                MouseMoveEvent {
                    position: target_pos,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Modifiers::default(),
                }
                .to_platform_input(),
                cx,
            );
            assert!(cx.has_active_drag());
            window.draw(cx).clear(cx);
        })
        .unwrap();
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                MouseUpEvent {
                    button: MouseButton::Left,
                    position: target_pos,
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
            assert!(!cx.has_active_drag());
        })
        .unwrap();
        cx.executor().advance_clock(DEFAULT_TOOLTIP_SHOW_DELAY);
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(target_builds.get(), 0);
    }
}
