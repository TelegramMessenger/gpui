use crate::{
    self as gpui, Context, ExternalPaths, FileDropEvent, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext, Window, div, point,
    px,
};

#[gpui::test]
fn group_drag_over_styles_the_element_that_declares_the_group(cx: &mut TestAppContext) {
    struct DropZone;

    impl Render for DropZone {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().child(
                div()
                    .group("dropzone")
                    .size(px(100.))
                    .group_drag_over::<ExternalPaths>("dropzone", |style| style.bg(crate::red())),
            )
        }
    }

    let (_, cx) = &mut cx.add_window_view(|_, _| DropZone);
    let is_highlighted = |cx: &mut VisualTestContext| {
        cx.update(|window, _| {
            window
                .painted_quads()
                .iter()
                .any(|quad| quad.background.as_solid() == Some(crate::red()))
        })
    };
    cx.simulate_event(FileDropEvent::Entered {
        position: point(px(150.), px(50.)),
        paths: ExternalPaths(smallvec::smallvec!["file.txt".into()]),
    });
    let drag_to = |x: f32, cx: &mut VisualTestContext| {
        // The second event runs the frame that the first one requested.
        for _ in 0..2 {
            cx.simulate_event(FileDropEvent::Pending {
                position: point(px(x), px(50.)),
            });
        }
    };
    drag_to(150., cx);
    assert!(!is_highlighted(cx));
    drag_to(50., cx);
    assert!(is_highlighted(cx));
    drag_to(150., cx);
    assert!(!is_highlighted(cx));
}
