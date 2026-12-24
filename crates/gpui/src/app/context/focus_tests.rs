use crate::{
    Context, Entity, FocusHandle, Render, Subscription, TestAppContext, Window, div, prelude::*,
};
use std::{cell::Cell, rc::Rc};

struct FocusScene {
    watched_parent: FocusHandle,
    watched_child: FocusHandle,
    other_a: FocusHandle,
    other_b: FocusHandle,
}

impl Render for FocusScene {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .child(
                div()
                    .track_focus(&self.watched_parent)
                    .child(div().track_focus(&self.watched_child)),
            )
            .child(div().track_focus(&self.other_a))
            .child(div().track_focus(&self.other_b))
    }
}

#[gpui::test]
fn unmatched_focus_events_do_not_update_listening_entities(cx: &mut TestAppContext) {
    let counts = [0; 4].map(|_| Rc::new(Cell::new(0usize)));
    let (scene, window) = &mut cx.add_window_view(|_, cx| FocusScene {
        watched_parent: cx.focus_handle(),
        watched_child: cx.focus_handle(),
        other_a: cx.focus_handle(),
        other_b: cx.focus_handle(),
    });
    let window: &mut crate::VisualTestContext = window;
    window.update(|window, _| window.activate_window());
    window.run_until_parked();
    let (watched_parent, watched_child, other_a, other_b) = scene.read_with(window, |scene, _| {
        (
            scene.watched_parent.clone(),
            scene.watched_child.clone(),
            scene.other_a.clone(),
            scene.other_b.clone(),
        )
    });

    let listeners: [Entity<()>; 4] = std::array::from_fn(|_| window.new(|_| ()));
    let _subscriptions: [Subscription; 4] = window.update(|window, cx| {
        let on_focus_count = counts[0].clone();
        let on_focus_in_count = counts[1].clone();
        let on_blur_count = counts[2].clone();
        let on_focus_out_count = counts[3].clone();
        let watched_child_weak = watched_child.downgrade();
        [
            listeners[0].update(cx, |_, cx| {
                cx.on_focus(&watched_child, window, move |_, _, _| {
                    on_focus_count.set(on_focus_count.get() + 1);
                })
            }),
            listeners[1].update(cx, |_, cx| {
                cx.on_focus_in(&watched_parent, window, move |_, _, _| {
                    on_focus_in_count.set(on_focus_in_count.get() + 1);
                })
            }),
            listeners[2].update(cx, |_, cx| {
                cx.on_blur(&watched_child, window, move |_, _, _| {
                    on_blur_count.set(on_blur_count.get() + 1);
                })
            }),
            listeners[3].update(cx, |_, cx| {
                cx.on_focus_out(&watched_parent, window, move |_, event, _, _| {
                    assert_eq!(event.blurred, watched_child_weak);
                    on_focus_out_count.set(on_focus_out_count.get() + 1);
                })
            }),
        ]
    });

    // Detached listeners whose entity was dropped must still be pruned on unmatched focus events.
    let pruned = [0; 4].map(|_| Rc::new(Cell::new(false)));
    let ephemerals: [Entity<()>; 4] = std::array::from_fn(|_| window.new(|_| ()));
    window.update(|window, cx| {
        let g0 = {
            let flag = pruned[0].clone();
            gpui_util::defer(move || flag.set(true))
        };
        let g1 = {
            let flag = pruned[1].clone();
            gpui_util::defer(move || flag.set(true))
        };
        let g2 = {
            let flag = pruned[2].clone();
            gpui_util::defer(move || flag.set(true))
        };
        let g3 = {
            let flag = pruned[3].clone();
            gpui_util::defer(move || flag.set(true))
        };
        ephemerals[0].update(cx, |_, cx| {
            cx.on_focus(&watched_child, window, move |_, _, _| {
                let _keep = &g0;
            })
            .detach();
        });
        ephemerals[1].update(cx, |_, cx| {
            cx.on_focus_in(&watched_parent, window, move |_, _, _| {
                let _keep = &g1;
            })
            .detach();
        });
        ephemerals[2].update(cx, |_, cx| {
            cx.on_blur(&watched_child, window, move |_, _, _| {
                let _keep = &g2;
            })
            .detach();
        });
        ephemerals[3].update(cx, |_, cx| {
            cx.on_focus_out(&watched_parent, window, move |_, _, _, _| {
                let _keep = &g3;
            })
            .detach();
        });
    });
    drop(ephemerals);

    window.update(|window, cx| {
        window.focus(&other_a, cx);
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        pruned.each_ref().map(|flag| flag.get()),
        [true, true, true, true],
        "detached listeners for dropped entities must be pruned on unmatched focus events"
    );

    // Move focus between unrelated handles while each listening entity is leased.
    let window_handle = window.window_handle();
    for (ix, listener) in listeners.iter().enumerate() {
        let target = if ix % 2 == 0 { &other_b } else { &other_a };
        listener.update(window, |_, cx| {
            cx.update_window(window_handle, |_, window, cx| {
                window.focus(target, cx);
                window.draw(cx).clear(cx);
            })
            .unwrap();
        });
    }
    assert_eq!(counts.each_ref().map(|c| c.get()), [0, 0, 0, 0]);

    // Matching focus transitions still invoke all four callbacks.
    window.update(|window, cx| {
        window.focus(&watched_child, cx);
        window.draw(cx).clear(cx);
    });
    assert_eq!(counts.each_ref().map(|c| c.get()), [1, 1, 0, 0]);

    window.update(|window, cx| {
        window.focus(&other_a, cx);
        window.draw(cx).clear(cx);
    });
    assert_eq!(counts.each_ref().map(|c| c.get()), [1, 1, 1, 1]);
}
