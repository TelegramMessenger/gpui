use std::{rc::Rc, sync::Arc, time::Instant};

use gpui::{DevicePixels, GpuSpecs, Scene, Size};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use super::{RendererState, SurfaceRenderer, WgpuDrawOutcome, WgpuRendererCore};
use crate::{
    CompositorGpuHint, DeviceErrorState, GpuContext, WgpuAtlas, WgpuContext, WgpuSurfaceConfig,
};

/// Draws a window on Linux and FreeBSD. While the GPU that all windows share is lost, it keeps what
/// the window needs until [`Self::recover`] finds a new one, and a new window can open without one.
pub struct WindowRenderer {
    state: State,
    transparent: bool,
    /// Whether [`Self::restore_surface`] failed the last time, which each frame tries again.
    restore_failed: bool,
}

enum State {
    Ready(SurfaceRenderer),
    /// The GPU is lost.
    Deferred(Deferred),
    Released(Rc<WgpuAtlas>),
}

/// What it takes to draw the window again once there is a GPU.
struct Deferred {
    errors: Arc<DeviceErrorState>,
    context: GpuContext,
    config: WgpuSurfaceConfig,
    compositor_gpu: Option<CompositorGpuHint>,
    atlas: Rc<WgpuAtlas>,
    max_texture_size: u32,
    is_bgr: bool,
}

impl Deferred {
    fn surface_config(&self) -> WgpuSurfaceConfig {
        WgpuSurfaceConfig {
            size: self.config.size,
            transparent: self.config.transparent,
            preferred_present_mode: self.config.preferred_present_mode,
        }
    }

    fn restore<W>(&self, window: &W) -> anyhow::Result<WindowRenderer>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        let shared = self.context.borrow().clone();
        let errors = match shared.as_ref() {
            Some(context) if !context.device_lost() => {
                match WindowRenderer::new(
                    self.context.clone(),
                    window,
                    self.surface_config(),
                    self.compositor_gpu,
                ) {
                    Ok(mut renderer) => {
                        renderer.install_recovered_surface(
                            self.context.clone(),
                            context,
                            &self.atlas,
                        )?;
                        renderer.set_subpixel_layout(self.is_bgr);
                        return Ok(renderer);
                    }
                    Err(error) if error.is::<crate::wgpu_context::IncompatibleSurface>() => (),
                    Err(error) => return Err(error),
                }
                &self.errors
            }
            Some(context) => context.errors(),
            None => &self.errors,
        };
        let now = Instant::now();
        if !errors.begin_recovery_attempt(now) {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }

        // A replacement remains private until its surface and renderer are ready.
        // Another window's healthy adapter may not support this display.
        let replacement = GpuContext::default();
        let create = if errors.recovery_accepts_software(now) {
            WindowRenderer::new
        } else {
            WindowRenderer::new_rejecting_software
        };
        let mut renderer = create(
            replacement.clone(),
            window,
            self.surface_config(),
            self.compositor_gpu,
        )
        .inspect_err(|_| errors.defer_recovery(Instant::now()))?;
        let standalone = shared
            .as_ref()
            .is_some_and(|context| !context.device_lost());
        let target = if standalone {
            replacement.clone()
        } else {
            self.context.clone()
        };
        let next = replacement.borrow();
        let context = next
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing replacement GPU context"))?;
        renderer.install_recovered_surface(target, context, &self.atlas)?;
        renderer.set_subpixel_layout(self.is_bgr);
        if !standalone {
            *self.context.borrow_mut() = Some(context.clone());
        }
        log::info!("GPU recovery complete");
        Ok(renderer)
    }
}

impl SurfaceRenderer {
    fn recovery_target(&self, transparent: bool) -> anyhow::Result<Deferred> {
        Ok(Deferred {
            context: self
                .context
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing window context"))?,
            config: WgpuSurfaceConfig {
                size: self.viewport_size(),
                transparent,
                preferred_present_mode: Some(self.surface_config.present_mode),
            },
            compositor_gpu: self.compositor_gpu,
            atlas: self.atlas.clone(),
            errors: self.device_errors.clone(),
            max_texture_size: self.max_texture_size,
            is_bgr: self.is_bgr,
        })
    }
}

impl WindowRenderer {
    pub(super) fn core_mut(&mut self) -> Option<&mut WgpuRendererCore> {
        self.ready_mut()?.core_mut()
    }

    fn install_recovered_surface(
        &mut self,
        target: GpuContext,
        context: &WgpuContext,
        atlas: &Rc<WgpuAtlas>,
    ) -> anyhow::Result<()> {
        let core = self
            .core_mut()
            .ok_or_else(|| anyhow::anyhow!("missing recovered surface"))?;
        core.atlas = atlas.clone();
        let renderer = self
            .ready_mut()
            .ok_or_else(|| anyhow::anyhow!("missing recovered surface"))?;
        renderer.atlas = atlas.clone();
        renderer.context = Some(target);
        atlas.handle_device_lost(context);
        Ok(())
    }

    pub fn new<W>(
        context: GpuContext,
        window: &W,
        config: WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        Self::open(context, config, compositor_gpu, |context, config| {
            SurfaceRenderer::new(context, window, config, compositor_gpu)
        })
    }

    pub fn new_rejecting_software<W>(
        context: GpuContext,
        window: &W,
        config: WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        Self::open(context, config, compositor_gpu, |context, config| {
            SurfaceRenderer::new_rejecting_software(context, window, config, compositor_gpu)
        })
    }

    fn open(
        context: GpuContext,
        config: WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
        create: impl FnOnce(GpuContext, WgpuSurfaceConfig) -> anyhow::Result<SurfaceRenderer>,
    ) -> anyhow::Result<Self> {
        let transparent = config.transparent;
        if let Some(lost) = context
            .borrow()
            .as_ref()
            .filter(|context| context.device_lost())
        {
            return Ok(Self {
                transparent,
                restore_failed: false,
                state: State::Deferred(Deferred {
                    errors: lost.errors().clone(),
                    context: context.clone(),
                    config,
                    compositor_gpu,
                    atlas: Rc::new(WgpuAtlas::from_context(lost)),
                    max_texture_size: lost.device.limits().max_texture_dimension_2d,
                    is_bgr: false,
                }),
            });
        }
        create(context, config).map(|renderer| Self {
            transparent,
            restore_failed: false,
            state: State::Ready(renderer),
        })
    }

    /// A lost device shares one retry deadline between all the windows using it.
    /// WouldBlock leaves the window registered for the display's next wakeup.
    pub fn recover<W>(&mut self, window: &W) -> anyhow::Result<()>
    where
        W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        if let State::Ready(renderer) = &self.state {
            self.state = State::Deferred(renderer.recovery_target(self.transparent)?);
        }
        let State::Deferred(pending) = &self.state else {
            anyhow::bail!("the window renderer was destroyed");
        };
        *self = pending.restore(window)?;
        Ok(())
    }

    fn ready(&self) -> Option<&SurfaceRenderer> {
        match &self.state {
            State::Ready(renderer) => Some(renderer),
            State::Deferred(_) | State::Released(_) => None,
        }
    }

    fn ready_mut(&mut self) -> Option<&mut SurfaceRenderer> {
        match &mut self.state {
            State::Ready(renderer) => Some(renderer),
            State::Deferred(_) | State::Released(_) => None,
        }
    }

    pub fn device_lost(&self) -> bool {
        match &self.state {
            State::Ready(renderer) => renderer.device_lost(),
            State::Deferred(_) => true,
            State::Released(_) => false,
        }
    }

    pub fn needs_redraw(&mut self) -> bool {
        self.ready_mut().is_some_and(SurfaceRenderer::needs_redraw)
    }

    /// Makes the next frame upload everything that it draws with.
    #[doc(hidden)]
    pub fn forget_uploads(&mut self) {
        if let Some(renderer) = self.ready_mut() {
            renderer.forget_uploads();
        }
    }

    pub fn sprite_atlas(&self) -> &Rc<WgpuAtlas> {
        match &self.state {
            State::Ready(renderer) => renderer.sprite_atlas(),
            State::Deferred(deferred) => &deferred.atlas,
            State::Released(atlas) => atlas,
        }
    }

    pub fn max_texture_size(&self) -> u32 {
        match &self.state {
            State::Ready(renderer) => renderer.max_texture_size(),
            State::Deferred(deferred) => deferred.max_texture_size,
            State::Released(_) => 0,
        }
    }

    pub fn viewport_size(&self) -> Size<DevicePixels> {
        match &self.state {
            State::Ready(renderer) => renderer.viewport_size(),
            State::Deferred(deferred) => deferred.config.size,
            State::Released(_) => Size::default(),
        }
    }

    /// Says whether the user is dragging an edge of the window.
    ///
    /// Until that ends, the window keeps its textures while it fits into them. Only call this for a
    /// window that can show the part that [`frame_crop`](Self::frame_crop) returns.
    pub fn set_resizing(&mut self, is_resizing: bool) {
        if let Some(renderer) = self.ready_mut() {
            renderer.set_resizing(is_resizing);
        }
    }

    /// The size of the textures that a window of `size` is drawn into. It is larger than `size`
    /// only while the window is being resized.
    pub fn texture_size_for(&self, size: Size<DevicePixels>) -> Size<DevicePixels> {
        self.ready()
            .map_or(size, |renderer| renderer.texture_size_for(size))
    }

    /// The part of the textures that the next frame covers, from their top left corner, unless it
    /// covers all of them.
    pub fn frame_crop(&self) -> Option<Size<DevicePixels>> {
        self.ready().and_then(SurfaceRenderer::frame_crop)
    }

    pub fn draw(&mut self, scene: &Scene) -> bool {
        self.draw_with_outcome(scene).is_presented()
    }

    pub fn draw_with_outcome(&mut self, scene: &Scene) -> WgpuDrawOutcome {
        match &mut self.state {
            State::Ready(renderer) => renderer.draw_with_outcome(scene),
            State::Deferred(_) | State::Released(_) => WgpuDrawOutcome::Lost,
        }
    }

    pub fn shows(&self, scene: &Scene) -> bool {
        match &self.state {
            State::Ready(renderer) => renderer.shows(scene),
            State::Deferred(_) | State::Released(_) => false,
        }
    }

    pub fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.ready().and_then(SurfaceRenderer::gpu_specs)
    }

    pub fn supports_dual_source_blending(&self) -> bool {
        self.ready()
            .is_some_and(SurfaceRenderer::supports_dual_source_blending)
    }

    pub fn supports_backdrop_effects(&self) -> bool {
        match &self.state {
            State::Ready(renderer) => renderer.supports_backdrop_effects(),
            State::Deferred(_) | State::Released(_) => false,
        }
    }

    /// Whether `effect` can be drawn without building anything, and what has to run on another thread for that.
    #[cfg(not(target_family = "wasm"))]
    pub fn prepare_backdrop_effect(
        &self,
        effect: &gpui::BackdropEffect,
    ) -> (gpui::EffectState, Option<gpui::EffectBuild>) {
        match &self.state {
            State::Ready(renderer) => renderer.prepare_backdrop_effect(effect),
            State::Deferred(_) | State::Released(_) => (gpui::EffectState::Building, None),
        }
    }

    pub fn set_subpixel_layout(&mut self, is_bgr: bool) {
        match &mut self.state {
            State::Ready(renderer) => renderer.set_subpixel_layout(is_bgr),
            State::Deferred(deferred) => deferred.is_bgr = is_bgr,
            State::Released(_) => {}
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        match &mut self.state {
            State::Ready(renderer) => {
                if renderer.device_lost() {
                    renderer.destroy();
                }
                renderer.update_drawable_size(size);
            }
            State::Deferred(deferred) => deferred.config.size = size,
            State::Released(_) => {}
        }
    }

    pub fn update_transparency(&mut self, transparent: bool) {
        self.transparent = transparent;
        match &mut self.state {
            State::Ready(renderer) => {
                if renderer.device_lost() {
                    renderer.destroy();
                }
                renderer.update_transparency(transparent);
            }
            State::Deferred(deferred) => deferred.config.transparent = transparent,
            State::Released(_) => {}
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn render_to_image(
        &mut self,
        scene: &Scene,
        background: gpui::WindowBackgroundAppearance,
    ) -> anyhow::Result<gpui::BgraImage> {
        let renderer = self
            .ready_mut()
            .ok_or_else(|| anyhow::anyhow!("render_to_image unavailable without a GPU surface"))?;
        renderer.render_to_image(scene, background)
    }

    pub fn release_idle_buffers(&mut self) {
        if let Some(renderer) = self.ready_mut() {
            renderer.release_idle_buffers();
        }
    }

    pub fn unconfigure_surface(&mut self) {
        if let Some(renderer) = self.ready_mut() {
            renderer.unconfigure_surface();
        }
    }

    /// Lets the window draw again after [`Self::unconfigure_surface`]. Returns whether it can.
    pub fn restore_surface<W: HasWindowHandle>(&mut self, window: &W) -> bool {
        let restored = self.try_restore_surface(window);
        if let Err(error) = &restored
            && !self.restore_failed
        {
            log::error!("Failed to show a window again: {error:#}");
        }
        self.restore_failed = restored.is_err();
        !self.restore_failed
    }

    fn try_restore_surface<W: HasWindowHandle>(&mut self, window: &W) -> anyhow::Result<()> {
        let Some(renderer) = self.ready_mut() else {
            return Ok(());
        };
        if !matches!(renderer.state, RendererState::Unconfigured { .. }) {
            return Ok(());
        }
        let instance = renderer
            .context
            .as_ref()
            .and_then(|context| Some(context.borrow().as_ref()?.instance.clone()))
            .ok_or_else(|| anyhow::anyhow!("missing window context"))?;
        let config = WgpuSurfaceConfig {
            size: renderer.drawn_size,
            transparent: renderer.transparent,
            // Keeps the one that the window has.
            preferred_present_mode: None,
        };
        renderer.replace_surface(window, config, &instance)
    }

    pub fn replace_surface<W: HasWindowHandle>(
        &mut self,
        window: &W,
        config: WgpuSurfaceConfig,
        instance: &wgpu::Instance,
    ) -> anyhow::Result<()> {
        let renderer = self
            .ready_mut()
            .ok_or_else(|| anyhow::anyhow!("replace_surface unavailable without a GPU renderer"))?;
        let transparent = config.transparent;
        renderer.replace_surface(window, config, instance)?;
        self.transparent = transparent;
        Ok(())
    }

    pub fn destroy(&mut self) {
        match &mut self.state {
            State::Ready(renderer) => renderer.destroy(),
            State::Deferred(deferred) => self.state = State::Released(deferred.atlas.clone()),
            State::Released(_) => {}
        }
    }
}
