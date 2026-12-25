use super::WgpuHeadlessRenderer;
use anyhow::{Context as _, Result};

impl WgpuHeadlessRenderer {
    pub(super) fn read_image_with_limit(&mut self, limit: u64) -> Result<gpui::BgraImage> {
        let target = self
            .render_target
            .as_ref()
            .context("Headless render target was not created")?;
        let pixels = self.core.read_render_target_with_limit(target, limit);
        self.check_gpu_errors()?;
        let pixels = pixels?;
        gpui::bgra_image_from_readback(pixels.width, pixels.height, pixels.bytes, true)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use gpui::{
        Bounds, ContentMask, DevicePixels, PlatformHeadlessRenderer, Quad, Scene, point, rgb, size,
    };

    #[test]
    fn headless_readback_preserves_padded_rows_and_the_last_partial_strip() -> Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let mut scene = Scene::default();
        let colors = [0xff0000, 0x0000ff, 0x00ff00, 0x000000, 0x00ffff];
        for (row, color) in colors.into_iter().enumerate() {
            let bounds = Bounds {
                origin: point(0.0.into(), (row as f32).into()),
                size: size(3.0.into(), 1.0.into()),
            };
            scene.insert_primitive(Quad {
                bounds,
                content_mask: ContentMask { bounds },
                background: rgb(color).into(),
                ..Quad::default()
            });
        }
        scene.finish();
        let expected =
            renderer.render_scene_to_image(&scene, size(DevicePixels(3), DevicePixels(5)))?;
        let stride = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        assert!(renderer.read_image_with_limit(stride - 1).is_err());
        for rows in [1, 2, 4, 5] {
            let image = renderer.read_image_with_limit(rows * stride)?;
            assert_eq!(image, expected);
        }
        Ok(())
    }
}
