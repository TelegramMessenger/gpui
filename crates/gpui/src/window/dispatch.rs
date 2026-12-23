use crate::{Action, App, CursorHideMode, DispatchPhase, Window, key_dispatch::DispatchNodeId};
use smallvec::SmallVec;
use std::{
    any::{Any, TypeId},
    rc::Rc,
};

type ActionListener = Rc<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App)>;

impl Window {
    pub(super) fn dispatch_action_on_node(
        &mut self,
        node_id: Option<DispatchNodeId>,
        action: &dyn Action,
        cx: &mut App,
    ) {
        let path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);
        cx.propagate();
        cx.dispatch_global_action_phase(action, DispatchPhase::Capture, Some(self));
        if cx.is_propagating() && !path.is_empty() {
            let action_type = action.as_any().type_id();
            let mut listeners = SmallVec::new();
            self.dispatch_action_phase(
                action,
                action_type,
                DispatchPhase::Capture,
                path.iter().copied(),
                &mut listeners,
                cx,
            );
            if cx.is_propagating() {
                self.dispatch_action_phase(
                    action,
                    action_type,
                    DispatchPhase::Bubble,
                    path.iter().rev().copied(),
                    &mut listeners,
                    cx,
                );
            }
        }
        if cx.is_propagating() {
            cx.dispatch_global_action_phase(action, DispatchPhase::Bubble, Some(self));
        }

        if !cx.is_propagating()
            && cx.cursor_hide_mode == CursorHideMode::OnTypingAndAction
            && self.last_input_was_keyboard()
        {
            cx.platform.hide_cursor_until_mouse_moves();
        }
    }

    fn dispatch_action_phase(
        &mut self,
        action: &dyn Action,
        action_type: TypeId,
        phase: DispatchPhase,
        path: impl Iterator<Item = DispatchNodeId>,
        listeners: &mut SmallVec<[ActionListener; 4]>,
        cx: &mut App,
    ) {
        listeners.clear();
        for node_id in path {
            for listener in &self
                .rendered_frame
                .dispatch_tree
                .node(node_id)
                .action_listeners
            {
                if listener.action_type == action_type {
                    listeners.push(Rc::clone(&listener.listener));
                }
            }
            if listeners.is_empty() {
                continue;
            }
            for listener in listeners.drain(..) {
                self.invoke_action_handler(action, phase, cx, &*listener);
                if !cx.is_propagating() {
                    return;
                }
            }
        }
    }

    pub(crate) fn invoke_action_handler(
        &mut self,
        action: &dyn Action,
        phase: DispatchPhase,
        cx: &mut App,
        listener: impl FnOnce(&dyn Any, DispatchPhase, &mut Window, &mut App),
    ) {
        if phase.bubble() {
            cx.stop_propagation();
        }
        #[cfg(feature = "profiler")]
        self.window_profiler.begin_action_handler(action, cx);
        listener(action.as_any(), phase, self, cx);
        #[cfg(feature = "profiler")]
        self.window_profiler.end_action_handler();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Context, Div, Entity, FocusHandle, IntoElement, KeyContext, Render, SharedString,
        StyleRefinement, StyledText, TestAppContext, div, prelude::*, px, retain_all, svg,
    };
    use std::cell::{Cell, RefCell};

    actions!(window_dispatch_test, [Probe, Nested, Other]);

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        ParentCapture,
        Child(usize),
        Nested(usize),
        Mutated,
        ParentBubble,
    }

    struct DispatchView {
        focus_handle: FocusHandle,
        nested_focus: FocusHandle,
        events: Rc<RefCell<Vec<Event>>>,
        stop_at_two: Rc<Cell<bool>>,
        mutate_and_reenter: Rc<Cell<bool>>,
    }

    impl Render for DispatchView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let parent_capture_events = self.events.clone();
            let parent_bubble_events = self.events.clone();

            let mut focused = div()
                .track_focus(&self.focus_handle)
                .on_action(|_: &Other, _, _| panic!("nonmatching listener was called"));

            for index in 0..6 {
                let events = self.events.clone();
                let stop_at_two = self.stop_at_two.clone();
                let mutate_and_reenter = self.mutate_and_reenter.clone();
                let focus_handle = self.focus_handle.clone();
                let nested_focus = self.nested_focus.clone();
                focused = focused.on_action(move |_: &Probe, window, cx| {
                    events.borrow_mut().push(Event::Child(index));
                    if index == 2 && stop_at_two.get() {
                        cx.stop_propagation();
                        return;
                    }
                    cx.propagate();
                    if index == 0 && mutate_and_reenter.get() {
                        let node_id = window
                            .rendered_frame
                            .dispatch_tree
                            .focusable_node_id(focus_handle.id)
                            .unwrap();
                        window
                            .rendered_frame
                            .dispatch_tree
                            .clear_paint_state([node_id]);
                        window.rendered_frame.dispatch_tree.set_active_node(node_id);
                        let mutated_events = events.clone();
                        window.rendered_frame.dispatch_tree.on_action(
                            TypeId::of::<Probe>(),
                            Rc::new(move |_, phase, _, cx| {
                                if phase == DispatchPhase::Bubble {
                                    mutated_events.borrow_mut().push(Event::Mutated);
                                    cx.propagate();
                                }
                            }),
                        );
                        window.rendered_frame.dispatch_tree.deactivate();
                        nested_focus.dispatch_action(&Nested, window, cx);
                    }
                });
            }

            let mut nested = div()
                .track_focus(&self.nested_focus)
                .on_action(|_: &Other, _, _| panic!("nonmatching listener was called"));

            for index in 0..5 {
                let events = self.events.clone();
                nested = nested.on_action(move |_: &Nested, _, cx| {
                    events.borrow_mut().push(Event::Nested(index));
                    cx.propagate();
                });
            }

            div()
                .on_action(|_: &Other, _, _| panic!("nonmatching listener was called"))
                .capture_action(move |_: &Probe, _, _| {
                    parent_capture_events
                        .borrow_mut()
                        .push(Event::ParentCapture);
                })
                .on_action(move |_: &Probe, _, _| {
                    parent_bubble_events.borrow_mut().push(Event::ParentBubble);
                })
                .child(focused)
                .child(nested)
        }
    }

    #[gpui::test]
    fn dispatch_filters_preserves_order_snapshots_and_handles_reentrancy(cx: &mut TestAppContext) {
        let events = Rc::new(RefCell::new(Vec::new()));
        let stop_at_two = Rc::new(Cell::new(true));
        let mutate_and_reenter = Rc::new(Cell::new(false));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            let nested_focus = cx.focus_handle();
            window.focus(&focus_handle, cx);
            DispatchView {
                focus_handle,
                nested_focus,
                events: events.clone(),
                stop_at_two: stop_at_two.clone(),
                mutate_and_reenter: mutate_and_reenter.clone(),
            }
        });
        cx.run_until_parked();

        cx.dispatch_action(Probe);
        assert_eq!(
            *events.borrow(),
            [
                Event::ParentCapture,
                Event::Child(0),
                Event::Child(1),
                Event::Child(2),
            ]
        );

        events.borrow_mut().clear();
        stop_at_two.set(false);
        mutate_and_reenter.set(true);
        cx.dispatch_action(Probe);
        assert_eq!(
            *events.borrow(),
            [
                Event::ParentCapture,
                Event::Child(0),
                Event::Nested(0),
                Event::Nested(1),
                Event::Nested(2),
                Event::Nested(3),
                Event::Nested(4),
                Event::Child(1),
                Event::Child(2),
                Event::Child(3),
                Event::Child(4),
                Event::Child(5),
                Event::ParentBubble,
            ]
        );

        events.borrow_mut().clear();
        mutate_and_reenter.set(false);
        cx.dispatch_action(Probe);
        assert_eq!(
            *events.borrow(),
            [Event::ParentCapture, Event::Mutated, Event::ParentBubble]
        );
    }

    #[gpui::test]
    fn action_reaches_an_element_that_was_just_shown_and_focused(cx: &mut TestAppContext) {
        struct View {
            search_focus: FocusHandle,
            search_shown: bool,
            handled_by: Vec<&'static str>,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .on_action(cx.listener(|this, _: &Probe, _, _| this.handled_by.push("view")))
                    .when(self.search_shown, |view| {
                        view.child(div().track_focus(&self.search_focus).on_action(
                            cx.listener(|this, _: &Probe, _, _| this.handled_by.push("search")),
                        ))
                    })
            }
        }

        let (view, cx) = cx.add_window_view(|_, cx| View {
            search_focus: cx.focus_handle(),
            search_shown: false,
            handled_by: Vec::new(),
        });
        view.update_in(cx, |view, window, cx| {
            view.search_shown = true;
            cx.notify();
            window.focus(&view.search_focus, cx);
            window.dispatch_action(Box::new(Probe), cx);
        });
        view.read_with(cx, |view, _| assert_eq!(view.handled_by, ["search"]));
    }

    #[gpui::test]
    fn elements_without_focus_or_keys_share_the_node_of_an_ancestor(cx: &mut TestAppContext) {
        type HandledBy = Rc<RefCell<Vec<&'static str>>>;

        struct Row {
            focus_handle: FocusHandle,
            handled_by: HandledBy,
        }

        impl Render for Row {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let handled_by = self.handled_by.clone();
                div().child("Name").child(
                    div().id("details").child(
                        div()
                            .key_context("Row")
                            .on_action(move |_: &Probe, _, cx| {
                                handled_by.borrow_mut().push("row");
                                cx.propagate();
                            })
                            .child(div().track_focus(&self.focus_handle)),
                    ),
                )
            }
        }

        struct List {
            focus_handle: FocusHandle,
            row: Entity<Row>,
            handled_by: HandledBy,
        }

        impl Render for List {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let handled_by = self.handled_by.clone();
                let row = self.row.clone();
                div()
                    .child(
                        div().track_focus(&self.focus_handle).child(
                            div()
                                .key_context("List")
                                .on_action(move |_: &Probe, _, _| {
                                    handled_by.borrow_mut().push("list")
                                })
                                .child(
                                    div().child(
                                        row.cached(StyleRefinement::default().size(px(20.))),
                                    ),
                                )
                                .child(div().id("total").child(SharedString::from("1 row"))),
                        ),
                    )
                    .child(StyledText::new("Footer"))
                    .child(svg())
            }
        }

        let handled_by = HandledBy::default();
        let (list, cx) = cx.add_window_view(|window, cx| {
            let row = cx.new(|cx| Row {
                focus_handle: cx.focus_handle(),
                handled_by: handled_by.clone(),
            });
            let row_focus_handle = row.read(cx).focus_handle.clone();
            window.focus(&row_focus_handle, cx);
            List {
                focus_handle: cx.focus_handle(),
                row,
                handled_by: handled_by.clone(),
            }
        });
        for _ in 0..2 {
            // This keeps the cached row and gives it a new parent.
            list.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            cx.dispatch_action(Probe);
            assert_eq!(handled_by.take(), ["row", "list"]);
            list.update_in(cx, |list, window, cx| {
                assert!(list.focus_handle.contains_focused(window, cx));
                assert_eq!(
                    window.context_stack(),
                    ["List", "Row"].map(|context| KeyContext::parse(context).unwrap())
                );
                // The two views, the four elements with a focus handle or a key context, and
                // the first element of the cached view.
                assert_eq!(window.rendered_frame.records.live_dispatch_nodes().len(), 7);
            });
        }
    }

    #[gpui::test]
    fn focus_handle_set_while_prepainting_children_belongs_to_the_element(cx: &mut TestAppContext) {
        struct View {
            outer: FocusHandle,
            inner: FocusHandle,
            set_inner: fn(Div, FocusHandle) -> Div,
        }

        impl Render for View {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let element = div().child("text");
                div()
                    .track_focus(&self.outer)
                    .child((self.set_inner)(element, self.inner.clone()))
            }
        }

        let cases: [fn(Div, FocusHandle) -> Div; 2] = [
            |element, focus_handle| {
                element.on_children_prepainted(move |_, window, cx| {
                    window.set_focus_handle(&focus_handle, cx);
                })
            },
            |element, focus_handle| {
                element.with_dynamic_prepaint_order(move |window, cx| {
                    window.set_focus_handle(&focus_handle, cx);
                    [0].into_iter().collect()
                })
            },
        ];
        for set_inner in cases {
            let (view, cx) = cx.add_window_view(|window, cx| {
                let inner = cx.focus_handle();
                window.focus(&inner, cx);
                View {
                    outer: cx.focus_handle(),
                    inner,
                    set_inner,
                }
            });
            cx.run_until_parked();
            view.update_in(cx, |view, window, cx| {
                assert!(view.outer.contains_focused(window, cx));
                assert!(!view.inner.contains(&view.outer, window));
            });
        }
        // An image cache gets the window as well.
        assert!(div().image_cache(retain_all("cache")).needs_dispatch_node());
    }
}
