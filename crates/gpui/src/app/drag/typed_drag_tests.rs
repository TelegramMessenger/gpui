use super::Empty;
use crate::{
    AppContext as _, Context, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, TestAppContext, Window, div, point, px,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

#[gpui::test]
fn successive_local_drags_only_check_compatible_payloads(cx: &mut TestAppContext) {
    struct TypedDragPage {
        styled: Rc<Cell<Option<u32>>>,
        dropped: Rc<RefCell<Vec<u32>>>,
    }

    impl Render for TypedDragPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let source = |id| div().id(id).size(px(40.));
            let styled = self.styled.clone();
            let dropped = self.dropped.clone();
            div()
                .flex()
                .child(source("first").on_drag(7_u32, |_, _, _, cx| cx.new(|_| Empty)))
                .child(source("other").on_drag("text", |_, _, _, cx| cx.new(|_| Empty)))
                .child(source("last").on_drag(9_u32, |_, _, _, cx| cx.new(|_| Empty)))
                .child(
                    div()
                        .size(px(80.))
                        .drag_over::<u32>(move |style, value, _, _| {
                            styled.set(Some(*value));
                            style.bg(crate::green())
                        })
                        .can_drop(|value, _, _| {
                            assert!(
                                value.is::<u32>(),
                                "predicate received an incompatible payload"
                            );
                            true
                        })
                        .on_drop(move |value: &u32, _, _| dropped.borrow_mut().push(*value)),
                )
        }
    }

    let styled = Rc::new(Cell::new(None));
    let dropped = Rc::new(RefCell::new(Vec::new()));
    let (_, mut cx) = cx.add_window_view(|_, _| TypedDragPage {
        styled: styled.clone(),
        dropped: dropped.clone(),
    });
    let target = point(px(150.), px(20.));
    let modifiers = crate::Modifiers::none();
    let mut expected_drops = Vec::new();
    for (source_x, expected) in [(20., Some(7)), (60., None), (100., Some(9))] {
        styled.set(None);
        let source = point(px(source_x), px(20.));
        cx.simulate_mouse_move(source, None, modifiers);
        cx.simulate_mouse_down(source, crate::MouseButton::Left, modifiers);
        cx.simulate_mouse_move(
            point(px(source_x + 8.), px(20.)),
            Some(crate::MouseButton::Left),
            modifiers,
        );
        cx.simulate_mouse_move(target, Some(crate::MouseButton::Left), modifiers);
        assert!(cx.update(|_, cx| cx.has_active_drag()));
        cx.platform_window().simulate_scheduled_frame();
        assert_eq!(styled.get(), expected);
        cx.simulate_mouse_up(target, crate::MouseButton::Left, modifiers);
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        expected_drops.extend(expected);
        assert_eq!(*dropped.borrow(), expected_drops);
    }
}
