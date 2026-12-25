//! Ends the hover of elements that aren't painted because something around them is hidden.

use super::{InteractiveElementState, Interactivity};
use crate::{App, GlobalElementId, Window};
use std::rc::Rc;

impl Interactivity {
    /// Calls the `on_hover` listener of a hovered element with `false` if this frame prepaints the
    /// element without painting it. Then it has no mouse listeners that could notice the pointer
    /// leaving it.
    pub(super) fn end_hover_unless_painted(
        &mut self,
        global_id: Option<&GlobalElementId>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !self.has_hover_listener() {
            return;
        }
        let hovered = window.with_optional_state_mut(
            global_id,
            |state: Option<&mut InteractiveElementState>, _| {
                let hovered = state?.hover_listener_state.as_ref()?;
                let is_hovered = hovered.as_ref().clone().into_inner();
                is_hovered.then(|| Rc::downgrade(hovered))
            },
        );
        let Some(hovered) = hovered else {
            return;
        };

        // Paint takes the listener, so share it.
        let listener = self.take_hover_listener().map(Rc::new);
        if let Some(listener) = listener.clone() {
            self.set_hover_listener(Box::new(
                move |hovered: &bool, window: &mut Window, cx: &mut App| {
                    listener(hovered, window, cx)
                },
            ));
        }
        window.defer(cx, move |window, cx| {
            // The mouse listeners of a painted element share this with the element's state.
            if hovered.strong_count() == 1
                && let Some(hovered) = hovered.upgrade()
                && let Some(listener) = listener
                && hovered.take()
            {
                listener(&false, window, cx);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Context, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window, div,
        point, prelude::*, px,
    };
    use std::{cell::RefCell, rc::Rc};

    const NOTHING: [bool; 0] = [];

    struct Toolbar {
        hidden: bool,
        transitions: Rc<RefCell<Vec<bool>>>,
    }

    impl Render for Toolbar {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let transitions = self.transitions.clone();
            div()
                .pl(px(10.))
                .when(self.hidden, |toolbar| toolbar.invisible())
                .child(
                    div()
                        .id("button")
                        .size(px(20.))
                        .on_hover(move |hovered, _, _| transitions.borrow_mut().push(*hovered)),
                )
        }
    }

    #[gpui::test]
    fn on_hover_ends_when_an_element_around_it_turns_invisible(cx: &mut TestAppContext) {
        let transitions = Rc::new(RefCell::new(Vec::new()));
        let window = cx.add_window({
            let transitions = transitions.clone();
            |_, _| Toolbar {
                hidden: false,
                transitions,
            }
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let draw = |hidden: bool, cx: &mut VisualTestContext| {
            window
                .update(cx, |toolbar, window, _| {
                    toolbar.hidden = hidden;
                    window.refresh();
                })
                .unwrap();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            transitions.take()
        };

        assert_eq!(draw(false, &mut cx), NOTHING);
        cx.simulate_mouse_move(point(px(20.), px(10.)), None, Modifiers::none());
        assert_eq!(transitions.take(), [true]);
        assert_eq!(draw(false, &mut cx), NOTHING);
        assert_eq!(draw(true, &mut cx), [false]);
        assert_eq!(draw(true, &mut cx), NOTHING);
        assert_eq!(draw(false, &mut cx), [true]);

        // The pointer leaves the button while it's hidden.
        assert_eq!(draw(true, &mut cx), [false]);
        cx.simulate_mouse_move(point(px(50.), px(50.)), None, Modifiers::none());
        assert_eq!(draw(false, &mut cx), NOTHING);
    }
}
