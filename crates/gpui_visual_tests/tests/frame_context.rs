use std::{cell::RefCell, ops::Range, rc::Rc};

use anyhow::Result;
use gpui::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, PlatformInput, Render,
    StatefulInteractiveElement as _, Styled as _, Window, div, point, px, rgb, size,
};
use gpui_visual_tests::{Backdrop, Frame, ScaleFactor, SceneRenderer, SceneSpec, Variant};
use image::RgbaImage;

const VARIANT: Variant = Variant {
    scale: ScaleFactor(1.0),
    backdrop: Backdrop::Light,
};

struct MoveRecorder {
    pressed: Rc<RefCell<Vec<Option<MouseButton>>>>,
}

impl Render for MoveRecorder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pressed = Rc::clone(&self.pressed);
        div()
            .size_full()
            .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, _| {
                pressed.borrow_mut().push(event.pressed_button);
            }))
    }
}

struct DragPreview;

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(24.)).bg(rgb(0xff0000))
    }
}

struct DraggableBox;

impl Render for DraggableBox {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(
            div()
                .id("handle")
                .size(px(32.))
                .bg(rgb(0x2563eb))
                .on_drag((), |_, _, _, cx| cx.new(|_| DragPreview)),
        )
    }
}

fn has_red_pixel(image: &RgbaImage, x_range: Range<u32>, y_range: Range<u32>) -> bool {
    for y in y_range {
        for x in x_range.clone() {
            let [r, g, b, a] = image.get_pixel(x, y).0;
            if r > 200 && g < 50 && b < 50 && a == 255 {
                return true;
            }
        }
    }
    false
}

fn dispatch_mouse_down(window: &mut Window, cx: &mut gpui::App, button: MouseButton) {
    let position = window.mouse_position();
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        }),
        cx,
    );
}

fn dispatch_mouse_up(window: &mut Window, cx: &mut gpui::App, button: MouseButton) {
    let position = window.mouse_position();
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
        }),
        cx,
    );
}

#[test]
fn move_mouse_reports_held_button_within_and_across_frames() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let observed = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&observed);

    let drag_scene = SceneSpec::new(
        "held_button",
        "Records the pressed button reported to mouse move handlers.",
        size(px(120.), px(64.)),
        move |_, _, cx| {
            let pressed = Rc::clone(&recorded);
            cx.new(|_| MoveRecorder { pressed }).into()
        },
    )
    .with_frames(vec![
        Frame::new("hover", |frame| frame.move_mouse(point(px(16.), px(16.)))),
        Frame::new("press_and_move", |frame| {
            frame.mouse_down(point(px(16.), px(16.)))?;
            frame.move_mouse(point(px(40.), px(16.)))
        }),
        Frame::new("next_frame_move", |frame| {
            frame.move_mouse(point(px(72.), px(16.)))
        }),
        Frame::new("release_and_move", |frame| {
            frame.mouse_up(point(px(72.), px(16.)))?;
            frame.move_mouse(point(px(16.), px(16.)))
        }),
    ]);

    renderer.render(&drag_scene, VARIANT)?;
    assert_eq!(
        *observed.borrow(),
        [None, Some(MouseButton::Left), Some(MouseButton::Left), None]
    );

    let unreleased_scene = SceneSpec::new(
        "unreleased_press",
        "Ends with the left button pressed.",
        size(px(64.), px(64.)),
        |_, _, cx| {
            cx.new(|_| MoveRecorder {
                pressed: Rc::new(RefCell::new(Vec::new())),
            })
            .into()
        },
    )
    .with_frames(vec![Frame::new("pressed", |frame| {
        frame.mouse_down(point(px(16.), px(16.)))
    })]);
    renderer.render(&unreleased_scene, VARIANT)?;

    let next_observed = Rc::new(RefCell::new(Vec::new()));
    let next_recorded = Rc::clone(&next_observed);
    let next_scene = SceneSpec::new(
        "fresh_window",
        "Starts with no mouse button held in a new window.",
        size(px(64.), px(64.)),
        move |_, _, cx| {
            let pressed = Rc::clone(&next_recorded);
            cx.new(|_| MoveRecorder { pressed }).into()
        },
    )
    .with_frames(vec![Frame::new("hover", |frame| {
        frame.move_mouse(point(px(16.), px(16.)))
    })]);
    renderer.render(&next_scene, VARIANT)?;
    assert_eq!(*next_observed.borrow(), [None]);

    Ok(())
}

#[test]
fn move_mouse_stays_in_sync_with_direct_window_mouse_events() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let observed = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&observed);

    let scene = SceneSpec::new(
        "direct_window_events",
        "Mixes FrameContext helpers with direct Window::dispatch_event calls.",
        size(px(120.), px(64.)),
        move |_, _, cx| {
            let pressed = Rc::clone(&recorded);
            cx.new(|_| MoveRecorder { pressed }).into()
        },
    )
    .with_frames(vec![
        Frame::new("helper_down_direct_up", |frame| {
            frame.mouse_down(point(px(16.), px(16.)))?;
            frame.update_window(|window, cx| dispatch_mouse_up(window, cx, MouseButton::Left))?;
            frame.move_mouse(point(px(40.), px(16.)))
        }),
        Frame::new("direct_down_move", |frame| {
            frame.update_window(|window, cx| dispatch_mouse_down(window, cx, MouseButton::Left))?;
            frame.move_mouse(point(px(56.), px(16.)))
        }),
        Frame::new("next_frame_after_direct_down", |frame| {
            frame.move_mouse(point(px(72.), px(16.)))?;
            frame.mouse_up(point(px(72.), px(16.)))?;
            frame.move_mouse(point(px(88.), px(16.)))
        }),
        Frame::new("secondary_and_chorded_buttons", |frame| {
            frame
                .update_window(|window, cx| dispatch_mouse_down(window, cx, MouseButton::Right))?;
            frame.move_mouse(point(px(24.), px(24.)))?;
            frame.mouse_down(point(px(24.), px(24.)))?;
            frame.move_mouse(point(px(48.), px(24.)))?;
            frame.mouse_up(point(px(48.), px(24.)))?;
            frame.move_mouse(point(px(64.), px(24.)))?;
            frame.update_window(|window, cx| dispatch_mouse_up(window, cx, MouseButton::Right))?;
            frame.move_mouse(point(px(80.), px(24.)))
        }),
    ]);

    renderer.render(&scene, VARIANT)?;
    assert_eq!(
        *observed.borrow(),
        [
            None,
            Some(MouseButton::Left),
            Some(MouseButton::Left),
            None,
            Some(MouseButton::Right),
            Some(MouseButton::Left),
            Some(MouseButton::Right),
            None,
        ]
    );

    Ok(())
}

#[test]
fn drag_preview_renders_across_frames() -> Result<()> {
    let mut renderer = SceneRenderer::new()?;
    let scene = SceneSpec::new(
        "drag_preview",
        "Drags a handle across frames so its red drag preview paints at the pointer.",
        size(px(140.), px(64.)),
        |_, _, cx| cx.new(|_| DraggableBox).into(),
    )
    .with_frames(vec![
        Frame::new("pressed", |frame| frame.mouse_down(point(px(16.), px(16.)))),
        Frame::new("dragged", |frame| frame.move_mouse(point(px(96.), px(24.)))),
        Frame::new("released", |frame| {
            frame.mouse_up(point(px(96.), px(24.)))?;
            frame.move_mouse(point(px(4.), px(56.)))
        }),
    ]);

    let frames = renderer.render(&scene, VARIANT)?;
    assert_eq!(frames.len(), 3);
    assert!(
        !has_red_pixel(&frames[0].image, 64..128, 0..64),
        "drag preview should not appear before moving"
    );
    assert!(
        has_red_pixel(&frames[1].image, 64..128, 0..64),
        "drag preview should appear after dragging across frames"
    );
    assert!(
        !has_red_pixel(&frames[2].image, 64..128, 0..64),
        "drag preview should disappear after releasing the button"
    );

    Ok(())
}
