use crate::{
    Context, Div, Entity, FocusHandle, IntoElement, KeyContext, Render, SharedString,
    StyleRefinement, StyledText, TestAppContext, VisualTestContext, Window, div, prelude::*, px,
    retain_all, svg,
};
use std::{cell::RefCell, rc::Rc};

actions!(dispatch_node_test, [Probe]);

fn open_window<V: Render>(
    cx: &mut TestAppContext,
    build_view: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (Entity<V>, VisualTestContext) {
    let window = cx.add_window(build_view);
    let view = window.entity(cx).unwrap();
    (view, VisualTestContext::from_window(window.into(), cx))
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
                            .on_action(move |_: &Probe, _, _| handled_by.borrow_mut().push("list"))
                            .child(
                                div().child(row.cached(StyleRefinement::default().size(px(20.)))),
                            )
                            .child(div().id("total").child(SharedString::from("1 row"))),
                    ),
                )
                .child(StyledText::new("Footer"))
                .child(svg())
        }
    }

    let handled_by = HandledBy::default();
    let (list, mut cx) = open_window(cx, |window, cx| {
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
    let cx = &mut cx;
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
        let (view, mut cx) = open_window(cx, |window, cx| {
            let inner = cx.focus_handle();
            window.focus(&inner, cx);
            View {
                outer: cx.focus_handle(),
                inner,
                set_inner,
            }
        });
        let cx = &mut cx;
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(view.outer.contains_focused(window, cx));
            assert!(!view.inner.contains(&view.outer, window));
        });
    }
    // An image cache gets the window as well.
    assert!(div().image_cache(retain_all("cache")).needs_dispatch_node());
}
