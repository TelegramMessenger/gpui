use crate::{Action, App, CursorHideMode, DispatchPhase, Window, key_dispatch::DispatchNodeId};
use smallvec::SmallVec;
use std::{any::Any, rc::Rc};

type ActionListener = Rc<dyn Fn(&dyn Any, DispatchPhase, &mut Window, &mut App)>;

impl Window {
    pub(super) fn dispatch_action_on_node(
        &mut self,
        node_id: Option<DispatchNodeId>,
        action: &dyn Action,
        cx: &mut App,
    ) {
        let path = self.rendered_frame.dispatch_tree.dispatch_path(node_id);
        let action_type = action.as_any().type_id();
        // A handler can redraw the window, which replaces the nodes of this path.
        let mut listeners = SmallVec::<[(DispatchNodeId, ActionListener); 4]>::new();
        for node_id in path {
            let node = self.rendered_frame.dispatch_tree.node(node_id);
            for listener in &node.action_listeners {
                if listener.action_type == action_type {
                    listeners.push((node_id, Rc::clone(&listener.listener)));
                }
            }
        }

        cx.propagate();
        cx.dispatch_global_action_phase(action, DispatchPhase::Capture, Some(self));
        if cx.is_propagating() {
            self.dispatch_action_phase(action, DispatchPhase::Capture, listeners.iter(), cx);
        }
        if cx.is_propagating() {
            let by_node = listeners.chunk_by(|(a, _), (b, _)| a == b);
            self.dispatch_action_phase(action, DispatchPhase::Bubble, by_node.rev().flatten(), cx);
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

    fn dispatch_action_phase<'a>(
        &mut self,
        action: &dyn Action,
        phase: DispatchPhase,
        listeners: impl Iterator<Item = &'a (DispatchNodeId, ActionListener)>,
        cx: &mut App,
    ) {
        for (_, listener) in listeners {
            self.invoke_action_handler(action, phase, cx, &**listener);
            if !cx.is_propagating() {
                return;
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
        Context, FocusHandle, IntoElement, Keystroke, Render, TestAppContext, div, prelude::*,
    };
    use std::{
        any::TypeId,
        cell::{Cell, RefCell},
    };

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
    fn ancestors_get_a_key_and_its_action_after_a_listener_redraws(cx: &mut TestAppContext) {
        struct RemappedKeys {
            focus_handle: FocusHandle,
            events: Rc<RefCell<Vec<String>>>,
        }

        impl Render for RemappedKeys {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let record = |name: &'static str| {
                    let events = self.events.clone();
                    move |key: &str| events.borrow_mut().push(format!("{name} {key}"))
                };
                let (parent_key, child_key) = (record("parent key"), record("child key"));
                let (parent_modifiers, child_modifiers) = (record("parent"), record("child"));
                let (parent_action, child_action) = (record("parent"), record("child"));
                div()
                    .on_key_down(move |event, _, _| parent_key(&event.keystroke.key))
                    .on_modifiers_changed(move |_, _, _| parent_modifiers("modifiers"))
                    .on_action(move |_: &Probe, _, _| parent_action("probe"))
                    .child(
                        div()
                            .track_focus(&self.focus_handle)
                            .on_key_down(move |event, window, cx| {
                                child_key(&event.keystroke.key);
                                if event.keystroke.key == "a" {
                                    window.refresh();
                                    window.dispatch_keystroke(Keystroke::parse("b").unwrap(), cx);
                                }
                            })
                            .on_modifiers_changed(move |_, window, cx| {
                                child_modifiers("modifiers");
                                window.refresh();
                                window.dispatch_keystroke(Keystroke::parse("b").unwrap(), cx);
                            })
                            .on_action(move |_: &Probe, window, cx| {
                                child_action("probe");
                                window.refresh();
                                window.dispatch_keystroke(Keystroke::parse("b").unwrap(), cx);
                                cx.propagate();
                            }),
                    )
            }
        }

        cx.update(|cx| cx.bind_keys([crate::KeyBinding::new("c", Probe, None)]));
        let events = Rc::new(RefCell::new(Vec::new()));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);
            RemappedKeys {
                focus_handle,
                events: events.clone(),
            }
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("a");
        assert_eq!(
            events.take(),
            ["child key a", "child key b", "parent key b", "parent key a"]
        );
        cx.simulate_modifiers_change(crate::Modifiers::shift());
        assert_eq!(
            events.take(),
            [
                "child modifiers",
                "child key b",
                "parent key b",
                "parent modifiers",
            ]
        );
        cx.simulate_keystrokes("c");
        assert_eq!(
            events.take(),
            ["child probe", "child key b", "parent key b", "parent probe"]
        );
    }
}
