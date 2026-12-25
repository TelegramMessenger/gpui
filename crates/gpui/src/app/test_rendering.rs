use crate::{
    AnyWindowHandle, App, AppContext as _, BgraImage, Bounds, Entity, Pixels, Point, Render, Size,
    TestAppContext, Window, WindowHandle, WindowOptions, app::test_context::test_window_options,
};
use anyhow::Result;

impl TestAppContext {
    /// Opens a hidden, unfocused window for headless rendering.
    pub fn open_headless_window<V: Render + 'static>(
        &self,
        size: Size<Pixels>,
        build_root: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
    ) -> Result<WindowHandle<V>> {
        self.application_handle().open_window(
            WindowOptions {
                focus: false,
                show: false,
                ..test_window_options(Bounds::new(Point::default(), size))
            },
            build_root,
        )
    }

    /// Delivers one pending frame for this window and captures the rendered scene.
    ///
    /// This does not drain tasks or advance the clock. Call [`Self::run_until_parked`]
    /// separately to settle any work started by the view. Capture requires a
    /// renderer from the factory configured with [`crate::TestAppBuilder::with_renderer_factory`].
    pub fn capture_screenshot(&mut self, window: AnyWindowHandle) -> Result<BgraImage> {
        if let Some(window) = self.platform().window(window) {
            window.simulate_scheduled_frame();
        }
        self.update_window(window, |_, window, _| window.render_to_image())?
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AppContext as _, AssetSource, BackdropEffect, BgraImage, Context, DevicePixels,
        EffectBuild, EffectState, Empty, HeadlessAtlas, IntoElement, NoopTextSystem, Platform as _,
        PlatformAtlas, PlatformHeadlessRenderer, PlatformTextSystem, Render, Result, Scene, Size,
        Styled as _, TestAppContext, Window, canvas, px, size, test_effects,
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    struct TestRenderer {
        frame_delivered: Rc<Cell<bool>>,
    }

    impl PlatformHeadlessRenderer for TestRenderer {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<BgraImage> {
            assert!(self.frame_delivered.get());
            let width = u32::from(size.width);
            let height = u32::from(size.height);
            BgraImage::from_bgra(width, height, vec![0; width as usize * height as usize * 4])
        }

        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }

        fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
            Rc::new(HeadlessAtlas::default())
        }

        fn supports_backdrop_effects(&self) -> bool {
            false
        }
    }

    #[test]
    fn configured_app_uses_supplied_resources_and_pumps_explicitly() {
        let assets: Arc<dyn AssetSource> = Arc::new(());
        let text: Arc<dyn PlatformTextSystem> = Arc::new(NoopTextSystem);
        let renderer_requests = Rc::new(Cell::new(0));
        let frame_delivered = Rc::new(Cell::new(false));
        let mut cx = TestAppContext::builder()
            .with_assets(assets.clone())
            .with_text_system(text.clone())
            .with_renderer_factory({
                let renderer_requests = renderer_requests.clone();
                let frame_delivered = frame_delivered.clone();
                move || {
                    renderer_requests.set(renderer_requests.get() + 1);
                    Ok(Some(Box::new(TestRenderer {
                        frame_delivered: frame_delivered.clone(),
                    })))
                }
            })
            .build();

        assert!(Arc::ptr_eq(&text, &cx.platform().text_system()));
        cx.read(|app| {
            assert!(Arc::ptr_eq(&assets, app.asset_source()));
            assert!(Arc::ptr_eq(cx.text_system(), app.text_system()));
        });
        assert_eq!(renderer_requests.get(), 0);
        let window = cx
            .open_headless_window(size(px(10.), px(20.)), |_, app| app.new(|_| Empty))
            .unwrap();
        assert_eq!(renderer_requests.get(), 1);
        assert!(cx.read(|app| app.active_window().is_none()));
        cx.platform()
            .window(window.into())
            .unwrap()
            .simulate_scale_factor_change(1.);

        let polled = Rc::new(Cell::new(false));
        let quit = Rc::new(Cell::new(false));
        cx.update_window(window.into(), |_, window, app| {
            let frame_delivered = frame_delivered.clone();
            window.on_next_frame(move |_, _| frame_delivered.set(true));
            let polled = polled.clone();
            app.foreground_executor()
                .spawn(async move { polled.set(true) })
                .detach();
            let quit = quit.clone();
            app.on_app_quit(move |_| {
                let quit = quit.clone();
                async move { quit.set(true) }
            })
            .detach();
        })
        .unwrap();

        assert!(!frame_delivered.get());
        assert!(!polled.get());
        let image = cx.capture_screenshot(window.into()).unwrap();
        assert_eq!(image.size(), size(DevicePixels(10), DevicePixels(20)));
        assert!(frame_delivered.get());
        assert!(!polled.get());

        cx.run_until_parked();
        assert!(polled.get());
        assert!(!quit.get());
        cx.quit();
        cx.run_until_parked();
        assert!(quit.get());
    }

    struct BuildingRenderer {
        asked: Rc<Cell<usize>>,
        built: Arc<AtomicBool>,
    }

    impl PlatformHeadlessRenderer for BuildingRenderer {
        fn render_scene_to_image(
            &mut self,
            _: &Scene,
            size: Size<DevicePixels>,
        ) -> Result<BgraImage> {
            let bytes = size.width.0 as usize * size.height.0 as usize * 4;
            BgraImage::from_bgra(size.width.into(), size.height.into(), vec![0; bytes])
        }

        fn render_scene(&mut self, _: &Scene, _: Size<DevicePixels>) -> Result<()> {
            Ok(())
        }

        fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
            Rc::new(HeadlessAtlas::default())
        }

        fn supports_backdrop_effects(&self) -> bool {
            true
        }

        fn prepare_backdrop_effect(
            &self,
            _: &BackdropEffect,
        ) -> (EffectState, Option<EffectBuild>) {
            if self.built.load(Ordering::SeqCst) {
                return (EffectState::Ready, None);
            }
            // Only the first one who asks gets the build.
            let asked = self.asked.replace(self.asked.get() + 1);
            let built = self.built.clone();
            let build = move || built.store(true, Ordering::SeqCst);
            (
                EffectState::Building,
                (asked == 0).then(|| Box::new(build) as EffectBuild),
            )
        }
    }

    struct Effect {
        states: Rc<RefCell<Vec<EffectState>>>,
    }

    impl Render for Effect {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let states = self.states.clone();
            canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    let effect = test_effects::inversion([0., 0., 10., 10.], [10, 20]);
                    let state = window.prepare_backdrop_effect(&effect, cx);
                    states.borrow_mut().push(state);
                },
            )
            .size_full()
        }
    }

    #[test]
    fn windows_are_drawn_again_when_an_effect_was_built_in_the_background() {
        let asked = Rc::new(Cell::new(0));
        let built = Arc::new(AtomicBool::new(false));
        let cx = TestAppContext::builder()
            .with_renderer_factory({
                let built = built.clone();
                move || {
                    Ok(Some(Box::new(BuildingRenderer {
                        asked: asked.clone(),
                        built: built.clone(),
                    })))
                }
            })
            .build();
        let states: [Rc<RefCell<Vec<EffectState>>>; 2] = Default::default();
        let windows = states.each_ref().map(|states| {
            let states = states.clone();
            cx.open_headless_window(size(px(10.), px(20.)), |_, app| {
                app.new(|_| Effect { states })
            })
            .unwrap()
        });
        for states in &states {
            assert_eq!(states.borrow().last(), Some(&EffectState::Building));
        }
        assert!(!built.load(Ordering::SeqCst), "built while a window waited");
        cx.run_until_parked();
        assert!(built.load(Ordering::SeqCst));
        for (window, states) in windows.into_iter().zip(&states) {
            let window = cx.platform().window(window.into()).unwrap();
            window.simulate_scheduled_frame();
            assert_eq!(states.borrow().last(), Some(&EffectState::Ready));
        }
        cx.quit();
    }
}
