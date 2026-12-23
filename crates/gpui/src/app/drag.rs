use crate::{
    AnyElement, AnyView, App, AppContext, AvailableSpace, Context, CursorStyle, Empty,
    ExternalDragPayload, ExternalPaths, IntoElement, Pixels, Point, Render, Window, WindowId,
};
use std::{any::Any, mem, sync::Arc};

/// Contains state associated with an active drag operation, started by dragging an element
/// within the window or by dragging into the app from the underlying platform.
pub struct AnyDrag {
    /// The view used to render this drag
    pub view: AnyView,

    /// The value of the dragged item, to be dropped
    pub value: Arc<dyn Any>,

    /// This is used to render the dragged item in the same place
    /// on the original element that the drag was initiated
    pub cursor_offset: Point<Pixels>,

    /// The cursor style to use while dragging
    pub cursor_style: Option<CursorStyle>,

    /// Resolves the payload to offer the platform if the drag leaves the window.
    /// Invoked at most once per drag gesture, at promotion time.
    pub external_payload_source: Option<ExternalDragPayloadSource>,
}

/// Lazily resolves the payload handed to the platform when an internal drag is
/// promoted to a native drag session.
pub type ExternalDragPayloadSource =
    Box<dyn FnOnce(&mut Window, &mut App) -> Option<ExternalDragPayload> + 'static>;

#[derive(Default)]
pub(super) struct DragState {
    active: Option<ActiveDrag>,
    platform: Option<PlatformDrag>,
    /// The window that last received the pointer. Other windows only know where it used to be.
    pointer_window: Option<WindowId>,
    /// Incremented whenever a local or external drag activates.
    generation: u64,
}

struct ActiveDrag {
    owner: DragOwner,
    item: AnyDrag,
}

/// Decides which window's closing ends an active drag.
#[derive(Clone, Copy)]
enum DragOwner {
    /// The window that the item was dragged from.
    Source(WindowId),
    /// The window that files from another application were last dragged into.
    ExternalTarget(WindowId),
    /// Once promoted, the platform session tracks its own source window.
    PlatformSession,
}

impl DragOwner {
    fn window(self, platform: Option<&PlatformDrag>) -> Option<WindowId> {
        match self {
            Self::Source(window) | Self::ExternalTarget(window) => Some(window),
            Self::PlatformSession => platform.map(|drag| drag.source_window),
        }
    }
}

struct PlatformDrag {
    source_window: WindowId,
    state: PlatformDragState,
}

enum PlatformDragState {
    Suspended(AnyDrag),
    /// A drop can consume the active drag before the platform ends the session.
    RestoredInSourceWindow,
}

impl Render for ExternalPaths {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // the platform will render icons for the dragged files
        Empty
    }
}

impl App {
    /// Is there currently something being dragged?
    pub fn has_active_drag(&self) -> bool {
        self.drag.active.is_some()
    }

    /// Gets the cursor style of the currently active drag operation.
    pub fn active_drag_cursor_style(&self) -> Option<CursorStyle> {
        self.drag
            .active
            .as_ref()
            .and_then(|drag| drag.item.cursor_style)
    }

    /// Stops active drag and clears any related effects.
    pub fn stop_active_drag(&mut self, window: &mut Window) -> bool {
        if !self.has_active_drag() {
            return false;
        }
        self.drag.active = None;
        if self.drag.platform.as_ref().is_some_and(|drag| {
            drag.source_window == window.window_handle().window_id()
                && matches!(&drag.state, PlatformDragState::RestoredInSourceWindow)
        }) {
            self.drag.platform = None;
        }
        self.refresh_drag_windows(window);
        true
    }

    /// Sets the cursor style for the currently active drag operation.
    pub fn set_active_drag_cursor_style(
        &mut self,
        cursor_style: CursorStyle,
        window: &mut Window,
    ) -> bool {
        let Some(drag) = &mut self.drag.active else {
            return false;
        };
        drag.item.cursor_style = Some(cursor_style);
        self.refresh_drag_windows(window);
        true
    }

    /// Redraws `window` and the window that shows the drag, which can be another one.
    fn refresh_drag_windows(&mut self, window: &mut Window) {
        window.refresh();
        let window_id = window.window_handle().window_id();
        if let Some(pointer_window) = self.drag.pointer_window.filter(|id| *id != window_id)
            && let Some(Some(pointer_window)) = self.windows.get_mut(pointer_window)
        {
            pointer_window.refresh();
        }
    }

    pub(crate) fn active_drag_value(&self) -> Option<&Arc<dyn Any>> {
        self.drag.active.as_ref().map(|drag| &drag.item.value)
    }

    pub(crate) fn drag_generation(&self) -> u64 {
        self.drag.generation
    }

    pub(crate) fn start_local_drag(&mut self, source_window: WindowId, item: AnyDrag) {
        self.drag.generation = self.drag.generation.wrapping_add(1);
        self.drag.active = Some(ActiveDrag {
            owner: DragOwner::Source(source_window),
            item,
        });
    }

    pub(super) fn close_drag_window(&mut self, window_id: WindowId) {
        let platform = self.drag.platform.as_ref();
        if self
            .drag
            .active
            .as_ref()
            .is_some_and(|drag| drag.owner.window(platform) == Some(window_id))
        {
            self.drag.active = None;
            self.refresh_windows();
        }
        self.drag
            .platform
            .take_if(|drag| drag.source_window == window_id);
    }

    pub(crate) fn move_drag_pointer(&mut self, window_id: WindowId) {
        let previous = self.drag.pointer_window.replace(window_id);
        if self.has_active_drag()
            && let Some(previous) = previous.filter(|previous| *previous != window_id)
            && let Some(Some(window)) = self.windows.get_mut(previous)
        {
            window.refresh();
        }
    }

    pub(crate) fn prepaint_drag_preview(&mut self, window: &mut Window) -> Option<AnyElement> {
        let window_id = window.window_handle().window_id();
        if window.pointer_left || self.drag.pointer_window.is_some_and(|id| id != window_id) {
            return None;
        }
        self.with_active_drag_hidden(|drag, cx| {
            let mut element = drag.view.clone().into_any_element();
            let offset = window.mouse_position() - drag.cursor_offset;
            element.prepaint_as_root(offset, AvailableSpace::min_size(), window, cx);
            element
        })
    }

    /// Evaluates drag-over styles with the drag hidden from callbacks, then restores it.
    pub(crate) fn style_drag_over(
        &mut self,
        style: impl FnOnce(&dyn Any, &mut App),
    ) -> Option<Option<CursorStyle>> {
        self.with_active_drag_hidden(|drag, cx| {
            style(drag.value.as_ref(), cx);
            drag.cursor_style
        })
    }

    fn with_active_drag_hidden<R>(
        &mut self,
        callback: impl FnOnce(&AnyDrag, &mut Self) -> R,
    ) -> Option<R> {
        let drag = self.drag.active.take()?;
        let result = callback(&drag.item, self);
        // The window can close or the platform session can end while the drag is hidden.
        if drag
            .owner
            .window(self.drag.platform.as_ref())
            .is_none_or(|id| !self.windows.contains_key(id))
        {
            self.refresh_windows();
            return None;
        }
        self.drag.active = Some(drag);
        Some(result)
    }

    /// Consumes the drag before dispatching drop predicates and listeners, even if they reject it.
    /// The platform session, if any, remains until the platform ends it.
    pub(crate) fn dispatch_drag_drop(
        &mut self,
        dispatch: impl FnOnce(&dyn Any, &mut Self),
    ) -> Option<()> {
        let drag = self.drag.active.take()?;
        dispatch(drag.item.value.as_ref(), self);
        Some(())
    }

    pub(crate) fn finish_mouse_drag(&mut self, window: &mut Window) {
        if self.has_active_drag() {
            self.drag.active = None;
            window.refresh();
        }
    }

    pub(crate) fn promote_active_drag(
        &mut self,
        window: &mut Window,
        start_platform_drag: impl FnOnce(&mut Window, &ExternalDragPayload) -> bool,
    ) {
        let Some(payload_source) = self
            .drag
            .active
            .as_mut()
            .and_then(|drag| drag.item.external_payload_source.take())
        else {
            return;
        };
        let Some(payload) = payload_source(window, self) else {
            return;
        };
        if !start_platform_drag(window, &payload) {
            return;
        }
        let Some(drag) = self.drag.active.take() else {
            return;
        };
        self.drag.platform = Some(PlatformDrag {
            source_window: window.window_handle().window_id(),
            state: PlatformDragState::Suspended(drag.item),
        });
        window.refresh();
    }

    pub(crate) fn enter_platform_file_drag(
        &mut self,
        window_id: WindowId,
        position: Point<Pixels>,
        paths: ExternalPaths,
    ) {
        // The platform can enter another window before it reports the source exit.
        if let Some(platform) = &self.drag.platform
            && platform.source_window != window_id
            && self
                .drag
                .active
                .as_ref()
                .is_some_and(|drag| matches!(drag.owner, DragOwner::PlatformSession))
        {
            self.exit_platform_file_drag(platform.source_window);
        }

        let (owner, item) = if let Some(drag) = self.restore_platform_drag(window_id) {
            (DragOwner::PlatformSession, drag)
        } else if let Some(drag) = &mut self.drag.active {
            match &mut drag.owner {
                DragOwner::ExternalTarget(target) => *target = window_id,
                DragOwner::Source(_) | DragOwner::PlatformSession => {}
            }
            return;
        } else {
            (
                DragOwner::ExternalTarget(window_id),
                AnyDrag {
                    value: Arc::new(paths.clone()),
                    view: self.new(|_| paths).into(),
                    cursor_offset: position,
                    cursor_style: None,
                    external_payload_source: None,
                },
            )
        };
        self.drag.generation = self.drag.generation.wrapping_add(1);
        self.drag.active = Some(ActiveDrag { owner, item });
    }

    fn restore_platform_drag(&mut self, window_id: WindowId) -> Option<AnyDrag> {
        let platform_drag = self
            .drag
            .platform
            .as_mut()
            .filter(|drag| drag.source_window == window_id)?;
        match mem::replace(
            &mut platform_drag.state,
            PlatformDragState::RestoredInSourceWindow,
        ) {
            PlatformDragState::Suspended(drag) => Some(drag),
            PlatformDragState::RestoredInSourceWindow => None,
        }
    }

    pub(crate) fn exit_platform_file_drag(&mut self, window_id: WindowId) {
        match self.drag.active.as_ref().map(|drag| drag.owner) {
            Some(DragOwner::ExternalTarget(target)) if target == window_id => {
                self.drag.active = None;
            }
            Some(DragOwner::PlatformSession) => {
                if let Some(platform_drag) = &mut self.drag.platform
                    && platform_drag.source_window == window_id
                    && matches!(
                        platform_drag.state,
                        PlatformDragState::RestoredInSourceWindow
                    )
                    && let Some(drag) = self.drag.active.take()
                {
                    platform_drag.state = PlatformDragState::Suspended(drag.item);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn end_platform_drag(&mut self, source_window: WindowId) -> bool {
        let Some(platform) = self
            .drag
            .platform
            .take_if(|drag| drag.source_window == source_window)
        else {
            return false;
        };
        let cleared = self.drag.active.take_if(|drag| {
            matches!(
                (&platform.state, drag.owner),
                (
                    PlatformDragState::Suspended(_),
                    DragOwner::ExternalTarget(_)
                ) | (
                    PlatformDragState::RestoredInSourceWindow,
                    DragOwner::PlatformSession,
                )
            )
        });
        if let Some(cleared) = cleared {
            let target = match cleared.owner {
                DragOwner::ExternalTarget(target) => Some(target),
                _ => None,
            };
            let pointer = self.drag.pointer_window.filter(|&id| Some(id) != target);
            for window_id in target.into_iter().chain(pointer) {
                if let Some(Some(window)) = self.windows.get_mut(window_id) {
                    window.refresh();
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FileDragPaths, FileDropEvent, InteractiveElement, Styled, TestAppContext, div, point, px,
    };
    use std::path::PathBuf;

    #[gpui::test]
    fn closing_source_during_drag_over_discards_restored_drag(cx: &mut TestAppContext) {
        let source = cx.add_window(|_, _| Empty);
        cx.update(|cx| {
            let source_window = source.window_id();
            cx.drag.platform = Some(PlatformDrag {
                source_window,
                state: PlatformDragState::Suspended(AnyDrag {
                    view: cx.new(|_| Empty).into(),
                    value: Arc::new(()),
                    cursor_offset: Point::default(),
                    cursor_style: None,
                    external_payload_source: None,
                }),
            });
            cx.enter_platform_file_drag(source_window, Point::default(), ExternalPaths::default());
            assert!(cx.has_active_drag());

            cx.style_drag_over(|_, cx| {
                source
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
            });
            assert!(!cx.has_active_drag());
        });
    }

    #[gpui::test]
    fn promoted_drag_enters_target_before_source_exit(cx: &mut TestAppContext) {
        struct Target(Option<ExternalPaths>);

        impl Render for Target {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                        this.0 = Some(paths.clone());
                    }))
            }
        }

        let mut source_cx = cx.clone();
        let source = source_cx.add_empty_window();
        let (view, target) = cx.add_window_view(|_, _| Target(None));
        let path = "file.txt";
        let paths = ExternalPaths([PathBuf::from(path)].into_iter().collect());
        let position = point(px(20.), px(20.));
        let enter = || FileDropEvent::Entered {
            position,
            paths: paths.clone(),
        };
        source.update(|window, cx| {
            let item = AnyDrag {
                view: cx.new(|_| Empty).into(),
                value: Arc::new(path),
                cursor_offset: position,
                cursor_style: None,
                external_payload_source: Some(Box::new(move |_, _| {
                    let files = FileDragPaths::new([(path.into(), false)]);
                    Some(ExternalDragPayload::Files(files))
                })),
            };
            cx.start_local_drag(window.window_handle().window_id(), item);
            cx.promote_active_drag(window, |_, _| true);
        });

        source.simulate_event(enter());
        target.simulate_event(enter());
        source.simulate_event(FileDropEvent::Exited);
        target.update(|_, cx| {
            assert!(cx.has_active_drag());
            assert_eq!(cx.active_drag_value().unwrap().downcast_ref(), Some(&paths));
        });

        source.simulate_event(enter());
        source.update(|_, cx| {
            assert_eq!(cx.active_drag_value().unwrap().downcast_ref(), Some(&path));
        });
        target.simulate_event(enter());
        source.simulate_event(FileDropEvent::Exited);
        target.simulate_event(FileDropEvent::Submit { position });
        target.update(|_, cx| assert_eq!(view.read(cx).0.as_ref(), Some(&paths)));
    }

    #[gpui::test]
    fn ending_a_promoted_drag_refreshes_the_target_window(cx: &mut TestAppContext) {
        struct DropHighlight;

        impl Render for DropHighlight {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(crate::red()))
            }
        }

        let mut source_cx = cx.clone();
        let source = source_cx.add_empty_window();
        let (_, target) = cx.add_window_view(|_, _| DropHighlight);
        let path = "file.txt";
        let paths = ExternalPaths([PathBuf::from(path)].into_iter().collect());
        let position = point(px(20.), px(20.));
        source.update(|window, cx| {
            let item = AnyDrag {
                view: cx.new(|_| Empty).into(),
                value: Arc::new(path),
                cursor_offset: position,
                cursor_style: None,
                external_payload_source: Some(Box::new(move |_, _| {
                    let files = FileDragPaths::new([(path.into(), false)]);
                    Some(ExternalDragPayload::Files(files))
                })),
            };
            cx.start_local_drag(window.window_handle().window_id(), item);
            cx.promote_active_drag(window, |_, _| true);
        });

        let has_highlight = |window: &mut crate::VisualTestContext| {
            window.update(|window, _| {
                let highlight = crate::red().into();
                window
                    .rendered_frame
                    .scene
                    .quads
                    .iter()
                    .any(|quad| quad.background == highlight)
            })
        };

        target.simulate_event(FileDropEvent::Entered { position, paths });
        assert!(has_highlight(target));

        source.simulate_event(FileDropEvent::Ended);
        assert!(!target.update(|_, cx| cx.has_active_drag()));
        assert!(!has_highlight(target));
    }

    #[gpui::test]
    fn delayed_platform_drag_end_preserves_a_new_local_drag(cx: &mut TestAppContext) {
        let mut source_cx = cx.clone();
        let source = source_cx.add_empty_window();
        let other = cx.add_empty_window();
        let path = "file.txt";
        let paths = ExternalPaths([PathBuf::from(path)].into_iter().collect());
        let position = point(px(20.), px(20.));

        for (drop_in_source, local_value) in
            [(true, "after-source-drop"), (false, "after-target-drop")]
        {
            source.update(|window, cx| {
                let item = AnyDrag {
                    view: cx.new(|_| Empty).into(),
                    value: Arc::new(path),
                    cursor_offset: position,
                    cursor_style: None,
                    external_payload_source: Some(Box::new(move |_, _| {
                        let files = FileDragPaths::new([(path.into(), false)]);
                        Some(ExternalDragPayload::Files(files))
                    })),
                };
                cx.start_local_drag(window.window_handle().window_id(), item);
                cx.promote_active_drag(window, |_, _| true);
            });

            let drop_window = if drop_in_source {
                &mut *source
            } else {
                &mut *other
            };
            drop_window.simulate_event(FileDropEvent::Entered {
                position,
                paths: paths.clone(),
            });
            drop_window.simulate_event(FileDropEvent::Submit { position });

            other.update(|window, cx| {
                let item = AnyDrag {
                    view: cx.new(|_| Empty).into(),
                    value: Arc::new(local_value),
                    cursor_offset: position,
                    cursor_style: None,
                    external_payload_source: None,
                };
                cx.start_local_drag(window.window_handle().window_id(), item);
            });

            source.simulate_event(FileDropEvent::Ended);
            other.update(|window, cx| {
                assert!(cx.drag.platform.is_none());
                assert!(cx.has_active_drag());
                assert_eq!(
                    cx.active_drag_value().unwrap().downcast_ref(),
                    Some(&local_value)
                );
                assert!(cx.stop_active_drag(window));
            });
        }
    }
}
