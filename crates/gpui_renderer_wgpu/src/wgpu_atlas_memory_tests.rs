use crate::{WgpuAtlas, WgpuContext};
use anyhow::Result;
use gpui::{
    AtlasKey, DevicePixels, ImageId, PlatformAtlas as _, RenderImageParams, RenderSvgParams, size,
};

#[test]
fn an_image_that_gets_no_texture_is_left_out_of_the_frame() -> Result<()> {
    let (context, _) = WgpuContext::new_headless()?;
    // No device that GPUI creates allows this format, so textures for images fail in the same
    // way as without enough memory.
    let atlas = WgpuAtlas::new(
        context.device.clone(),
        context.queue.clone(),
        wgpu::TextureFormat::Bc1RgbaUnorm,
    );
    let extent = size(DevicePixels(4), DevicePixels(4));
    let image = AtlasKey::Image(RenderImageParams {
        image_id: ImageId(1),
        frame_index: 0,
    });
    let icon = AtlasKey::Svg(RenderSvgParams {
        path: "icon.svg".into(),
        size: extent,
    });

    let frame_errors = context
        .device
        .push_error_scope(wgpu::ErrorFilter::Validation);
    let image = atlas.get_or_insert_with(image, &mut || Ok(Some((extent, vec![255; 64].into()))));
    let icon = atlas.get_or_insert_with(icon, &mut || Ok(Some((extent, vec![255; 16].into()))))?;
    atlas.before_frame();

    let frame_error = gpui::block_on(frame_errors.pop());
    assert!(frame_error.is_none(), "{frame_error:?}");
    assert!(image.is_err());
    assert!(icon.is_some());
    Ok(())
}
