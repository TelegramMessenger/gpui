use crate::{
    Context, InteractiveElement as _, IntoElement, Render, StatefulInteractiveElement as _,
    Styled as _, TestAppContext, VisualTestContext, Window, div,
};
use std::{rc::Rc, sync::atomic::Ordering};

struct Slider {
    captured: Rc<()>,
}

impl Render for Slider {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let captured = self.captured.clone();
        div()
            .id("slider")
            .track_focus(&cx.focus_handle())
            .role(accesskit::Role::Slider)
            .on_a11y_action(accesskit::Action::Increment, move |_, _, _| {
                drop(captured.clone())
            })
            .size_full()
    }
}

#[gpui::test]
fn listeners_are_released_when_a_screen_reader_disconnects(cx: &mut TestAppContext) {
    let captured = Rc::new(());
    let window = cx.add_window(|_, _| Slider {
        captured: captured.clone(),
    });
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    cx.simulate_accessibility_activation();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    // The window keeps the listener for the next request.
    assert_eq!(Rc::strong_count(&captured), 3);

    cx.update(|window, cx| {
        window.a11y.active_flag.store(false, Ordering::SeqCst);
        window.refresh();
        window.draw(cx).clear(cx);
    });
    assert_eq!(Rc::strong_count(&captured), 2);
    cx.update(|window, _| {
        assert!(window.a11y.focus_ids.is_empty());
        assert!(window.a11y.node_geometry.is_empty());
    });
}
