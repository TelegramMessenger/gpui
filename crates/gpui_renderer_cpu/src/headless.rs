use std::rc::Rc;

use anyhow::Result;
use gpui::{BgraImage, DevicePixels, PlatformAtlas, PlatformHeadlessRenderer, Scene, Size};

use crate::{Canvas, CpuRenderer};

/// Draws whole scenes into memory, where every frame starts from opaque black as with the
/// headless renderers for a GPU.
pub struct CpuHeadlessRenderer {
    renderer: CpuRenderer,
    pixels: Vec<u32>,
}

impl Default for CpuHeadlessRenderer {
    fn default() -> Self {
        let mut renderer = CpuRenderer::default();
        renderer.background = 0xff00_0000;
        Self {
            renderer,
            pixels: Vec::new(),
        }
    }
}

impl CpuHeadlessRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    fn render(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        let (width, height) =
            gpui::validate_render_target_size(size, self.sprite_atlas().max_texture_dimension())?;
        let (width, height) = (width as usize, height as usize);
        self.pixels.resize(width * height, 0);
        self.renderer.forget();
        self.renderer
            .draw(scene, Canvas::new(&mut self.pixels, width, height), 1);
        Ok(())
    }
}

impl PlatformHeadlessRenderer for CpuHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> Result<BgraImage> {
        self.render(scene, size)?;
        let bytes = self.pixels.iter().flat_map(|pixel| pixel.to_le_bytes());
        BgraImage::from_bgra(size.width.0 as u32, size.height.0 as u32, bytes.collect())
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        self.render(scene, size)
    }

    #[cfg(gpui_headless_effects)]
    fn supports_backdrop_effects(&self) -> bool {
        false
    }

    fn sprite_atlas(&self) -> Rc<dyn PlatformAtlas> {
        self.renderer.sprite_atlas().clone()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod shader_tests;
