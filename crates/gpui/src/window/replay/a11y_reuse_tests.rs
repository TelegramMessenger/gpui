use crate::{
    AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, StyleRefinement, Styled as _,
    TestAppContext, VisualTestContext, Window, deferred, div, px,
};

#[derive(Clone, Copy, PartialEq)]
enum Content {
    Plain,
    Node,
    Focusable,
    Listener,
    Deferred,
}

struct Child {
    renders: usize,
    content: Content,
    focus: FocusHandle,
}

impl Render for Child {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let base = div().size_full().bg(crate::blue());
        match self.content {
            Content::Plain => base.child(div().size(px(4.)).child("text")),
            Content::Node => base.child(
                div()
                    .id("node")
                    .size(px(4.))
                    .role(accesskit::Role::Button)
                    .aria_label("Save"),
            ),
            Content::Focusable => base.child(div().id("focusable").track_focus(&self.focus)),
            Content::Listener => base.child(
                div()
                    .id("listener")
                    .on_a11y_action(accesskit::Action::Click, |_, _, _| {}),
            ),
            Content::Deferred => base.child(deferred(
                div()
                    .id("deferred")
                    .size(px(4.))
                    .role(accesskit::Role::Button)
                    .aria_label("Menu"),
            )),
        }
    }
}

struct Root {
    children: Vec<Entity<Child>>,
}

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("root")
            .role(accesskit::Role::Group)
            .children(self.children.iter().map(|child| {
                child
                    .clone()
                    .cached(StyleRefinement::default().size(px(20.)))
            }))
    }
}

fn window_with(
    contents: &[Content],
    cx: &mut TestAppContext,
) -> (Entity<Root>, Vec<Entity<Child>>, VisualTestContext) {
    let children: Vec<_> = contents
        .iter()
        .map(|&content| {
            cx.new(|cx| Child {
                renders: 0,
                content,
                focus: cx.focus_handle(),
            })
        })
        .collect();
    let (root, cx) = cx.add_window_view(|_, _| Root {
        children: children.clone(),
    });
    (root, children, cx)
}

fn renders(children: &[Entity<Child>], cx: &VisualTestContext) -> Vec<usize> {
    children
        .iter()
        .map(|child| child.read_with(cx, |child, _| child.renders))
        .collect()
}

fn tree(cx: &mut VisualTestContext) -> accesskit::TreeUpdate {
    cx.update(|window, _| window.last_a11y_tree_update().unwrap().clone())
}

fn frame_of_parent(root: &Entity<Root>, cx: &mut VisualTestContext) {
    root.update(cx, |_, cx| cx.notify());
    cx.run_until_parked_with_frame();
}

#[gpui::test]
fn a_view_without_nodes_is_reused_while_accessibility_is_active(cx: &mut TestAppContext) {
    let (root, children, mut cx) = window_with(&[Content::Plain], cx);
    let cx = &mut cx;
    frame_of_parent(&root, cx);
    let before = renders(&children, cx);
    frame_of_parent(&root, cx);
    assert_eq!(renders(&children, cx), before);

    // What was drawn while accessibility was off says nothing about the tree.
    cx.simulate_accessibility_activation();
    frame_of_parent(&root, cx);
    assert_eq!(renders(&children, cx), [before[0] + 1]);
    let drawn = tree(cx);

    for _ in 0..3 {
        frame_of_parent(&root, cx);
        assert_eq!(renders(&children, cx), [before[0] + 1]);
        assert_eq!(tree(cx), drawn);
    }

    cx.update(|window, _| window.refresh());
    cx.run_until_parked_with_frame();
    assert_eq!(renders(&children, cx), [before[0] + 2]);
    assert_eq!(tree(cx), drawn);
}

#[gpui::test]
fn a_view_that_gives_the_tree_something_is_drawn_in_every_frame(cx: &mut TestAppContext) {
    let contents = [
        Content::Plain,
        Content::Node,
        Content::Focusable,
        Content::Listener,
        Content::Deferred,
    ];
    let (root, children, mut cx) = window_with(&contents, cx);
    let cx = &mut cx;
    cx.simulate_accessibility_activation();
    frame_of_parent(&root, cx);
    let first = renders(&children, cx);
    let drawn = tree(cx);
    let labels = |update: &accesskit::TreeUpdate| -> Vec<String> {
        let mut labels: Vec<_> = update
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        labels.sort();
        labels
    };
    assert_eq!(labels(&drawn), ["Menu", "Save"]);

    for frame in 1..=3 {
        frame_of_parent(&root, cx);
        let now = renders(&children, cx);
        assert_eq!(now[0], first[0], "the plain view is reused");
        for index in 1..contents.len() {
            assert_eq!(now[index], first[index] + frame, "view {index}");
        }
        assert_eq!(tree(cx), drawn);
    }

    cx.update(|window, _| window.refresh());
    cx.run_until_parked_with_frame();
    assert_eq!(tree(cx), drawn);
}

#[gpui::test]
fn a_reused_view_that_starts_to_give_a_node_reaches_the_tree(cx: &mut TestAppContext) {
    let (root, children, mut cx) = window_with(&[Content::Plain], cx);
    let cx = &mut cx;
    cx.simulate_accessibility_activation();
    frame_of_parent(&root, cx);
    frame_of_parent(&root, cx);
    let reused = renders(&children, cx);
    let without = tree(cx);

    children[0].update(cx, |child, cx| {
        child.content = Content::Node;
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    let with = tree(cx);
    assert_eq!(with.nodes.len(), without.nodes.len() + 1);
    assert!(
        with.nodes
            .iter()
            .any(|(_, node)| node.label() == Some("Save"))
    );

    // And it stays there in the frames in which only the parent changes.
    for frame in 1..=2 {
        frame_of_parent(&root, cx);
        assert_eq!(renders(&children, cx), [reused[0] + 1 + frame]);
        assert_eq!(tree(cx), with);
    }

    children[0].update(cx, |child, cx| {
        child.content = Content::Plain;
        cx.notify();
    });
    cx.run_until_parked_with_frame();
    assert_eq!(tree(cx), without);
    let plain = renders(&children, cx);
    frame_of_parent(&root, cx);
    assert_eq!(tree(cx), without);
    frame_of_parent(&root, cx);
    assert_eq!(renders(&children, cx)[0], plain[0]);
    assert_eq!(tree(cx), without);
}
