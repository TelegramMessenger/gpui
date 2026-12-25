use crate::linux::platform::{LinuxPlatform, SystemPowerEvent};
use gpui::{
    AtlasKey, Bounds, DevicePixels, Empty, ImageId, Platform as _, Point, RenderImageParams, Scene,
    WindowBounds, WindowHandle, WindowKind, WindowParams, WindowingModes, px, size,
};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

/// NVIDIA's driver can lose the images that a window uploaded while the computer sleeps. Run this
/// with `GPUI_RENDERER=wgpu` to check that without a GPU.
#[test]
#[ignore = "requires a private display"]
fn isolated_display_uploads_images_again_after_sleep() {
    let platform = LinuxPlatform::new(WindowingModes::all());
    platform.connect_initially();
    let handle = WindowHandle::<Empty>::new(1.into());
    let params = WindowParams {
        window_bounds: WindowBounds::Windowed(Bounds::new(
            Point::default(),
            size(px(100.), px(100.)),
        )),
        titlebar: None,
        kind: WindowKind::Normal,
        is_movable: true,
        app_owns_titlebar_drag: false,
        is_resizable: true,
        is_minimizable: true,
        focus: false,
        show: true,
        icon: None,
        display_id: None,
        app_id: None,
        window_min_size: None,
    };
    let mut window = platform.open_window(handle.into(), params).unwrap();
    window.map_window().unwrap();
    let draws_on_gpu = window.gpu_specs().unwrap().driver_name != "gpui_renderer_cpu";

    let atlas = window.sprite_atlas();
    let uploads = Cell::new(0);
    let paint_image = || {
        let key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let size = size(DevicePixels(1), DevicePixels(1));
        let tile = atlas.get_or_insert_with(key, &mut || {
            uploads.set(uploads.get() + 1);
            Ok(Some((size, vec![255; 4].into())))
        });
        assert!(tile.unwrap().is_some());
        uploads.get()
    };

    let window = Rc::new(window);
    let forced_frames = Rc::new(Cell::new(0));
    window.on_request_frame(Box::new({
        let window = Rc::downgrade(&window);
        let forced_frames = forced_frames.clone();
        move |options| {
            forced_frames.set(forced_frames.get() + usize::from(options.force_render));
            if let Some(window) = window.upgrade() {
                window.draw(&Scene::default());
            }
        }
    }));
    let mut event_loop = platform.event_loop.borrow_mut().take().unwrap();
    let mut dispatch_for = |time, is_done: &dyn Fn() -> bool| {
        let started = Instant::now();
        while !is_done() && started.elapsed() < time {
            let timeout = Some(Duration::from_millis(10));
            event_loop.dispatch(timeout, &mut ()).unwrap();
        }
    };
    dispatch_for(Duration::from_secs(1), &|| false);
    assert_eq!((paint_image(), paint_image()), (1, 1));

    let frames = forced_frames.get();
    let power_sender = platform.with_common(|common| common.power_sender.clone());
    power_sender.send(SystemPowerEvent::Wake).unwrap();
    let is_redrawn = || forced_frames.get() > frames;
    dispatch_for(Duration::from_secs(30), &is_redrawn);
    assert!(is_redrawn(), "the window isn't drawn again");
    assert_eq!(paint_image(), if draws_on_gpu { 2 } else { 1 });
}
