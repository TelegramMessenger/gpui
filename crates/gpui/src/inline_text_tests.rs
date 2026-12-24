use crate::{
    Context, IntoElement, ParentElement as _, Render, SharedString, Styled as _, StyledText, Text,
    TextAlign, Window, div, px, size,
};

struct InlineTextView {
    label: SharedString,
    use_styled: bool,
    align: TextAlign,
    use_static: bool,
    use_text_element: bool,
}

impl Render for InlineTextView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let child = if self.use_styled {
            StyledText::new(self.label.clone()).into_any_element()
        } else if self.use_static {
            "static label".into_any_element()
        } else if self.use_text_element {
            Text::new("text-id".into(), self.label.clone()).into_any_element()
        } else {
            self.label.clone().into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .w(px(300.))
            .underline()
            .text_align(self.align)
            .child(child)
    }
}

#[crate::test]
fn inline_text_reuses_updates_and_switches_with_styled_text(cx: &mut crate::TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| InlineTextView {
        label: "hello".into(),
        use_styled: false,
        align: TextAlign::Left,
        use_static: false,
        use_text_element: false,
    });

    let underline_bounds = |cx: &mut crate::VisualTestContext| {
        cx.update(|window, _| {
            assert_eq!(window.rendered_frame.scene.underlines.len(), 1);
            window.rendered_frame.scene.underlines[0].bounds
        })
    };

    // Cold frame + steady-state reuse frame for SharedString.
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    let first_bounds = underline_bounds(cx);
    assert!(first_bounds.size.width.0 > 0.);

    // Unchanged second frame exercises inline reuse_measurement + take/restore across paint.
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    assert_eq!(underline_bounds(cx), first_bounds);

    // Changing text and alignment invalidates inline measurement and shifts painted origin.
    view.update(cx, |this, cx| {
        this.label = "hello world longer".into();
        this.align = TextAlign::Center;
        cx.notify();
    });
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    let centered_bounds = underline_bounds(cx);
    assert!(centered_bounds.size.width > first_bounds.size.width);
    assert!(centered_bounds.origin.x > first_bounds.origin.x);

    // Switching the same layout node from Inline to Shared (StyledText) matches painted bounds.
    view.update(cx, |this, cx| {
        this.use_styled = true;
        cx.notify();
    });
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    assert_eq!(underline_bounds(cx), centered_bounds);

    // Back to &'static str with right alignment.
    view.update(cx, |this, cx| {
        this.use_styled = false;
        this.use_static = true;
        this.align = TextAlign::Right;
        cx.notify();
    });
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    let right_bounds = underline_bounds(cx);
    assert!(right_bounds.origin.x > centered_bounds.origin.x);

    // Text element with the centered longer label matches StyledText exactly.
    view.update(cx, |this, cx| {
        this.use_static = false;
        this.use_text_element = true;
        this.align = TextAlign::Center;
        cx.notify();
    });
    cx.draw(Default::default(), size(px(300.), px(100.)), |_, _| {
        div().child(view.clone())
    });
    assert_eq!(underline_bounds(cx), centered_bounds);
}
