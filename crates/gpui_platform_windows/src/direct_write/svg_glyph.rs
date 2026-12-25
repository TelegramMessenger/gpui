use std::sync::OnceLock;

use anyhow::Result;
use gpui::{Bounds, DevicePixels};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::D2D_RECT_F, ID2D1Brush, ID2D1CommandList, ID2D1DeviceContext4, ID2D1Factory,
        },
        DirectWrite::{DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL, IDWriteFontFace},
    },
    core::Interface as _,
};
use windows_numerics::{Matrix3x2, Vector2};

use super::d2d_color_glyph::{
    DEFAULT_FILL_COLOR, create_probe_target, create_probe_target_with, pixel_bounds_from_rect,
    render_to_tight_bgra, transform_rect,
};
use crate::wic;

/// Renders OpenType `SVG ` color glyphs through Direct2D's `ID2D1DeviceContext4` on a software
/// WIC bitmap render target.
///
/// Probed separately from `ID2D1DeviceContext7` so Windows 10 (1703+) still renders `SVG ` color
/// glyphs even when `COLR` v1 is unavailable.
pub(super) struct SvgGlyphRenderer {
    factory: ID2D1Factory,
}

/// Returns the process-wide `SVG ` glyph renderer if this Windows version supports
/// `ID2D1DeviceContext4`.
pub(super) fn renderer() -> Option<&'static SvgGlyphRenderer> {
    static RENDERER: OnceLock<Option<SvgGlyphRenderer>> = OnceLock::new();
    RENDERER.get_or_init(SvgGlyphRenderer::new).as_ref()
}

impl SvgGlyphRenderer {
    fn new() -> Option<Self> {
        // Keep `_com` first so all COM objects drop before `CoUninitialize`.
        let _com = wic::ensure_com_apartment().ok()?;
        // SAFETY: COM is initialized on this thread while the probe target lives.
        unsafe {
            let (factory, render_target) = create_probe_target()?;
            let _device_context: ID2D1DeviceContext4 = render_target.cast().ok()?;
            Some(Self { factory })
        }
    }

    /// Renders a single OpenType `SVG ` glyph run into tight straight-BGRA pixels and
    /// device-pixel bounds.
    ///
    /// Returns `Ok(None)` when Direct2D cannot extract an SVG image for the glyph (for example,
    /// corrupt XML), the glyph has no visible ink, or its bounds exceed the bitmap limits.
    pub(super) fn render_glyph(
        &self,
        glyph_run: &DWRITE_GLYPH_RUN,
        run_glyph_id: u16,
        baseline_origin: Vector2,
    ) -> Result<Option<(Bounds<DevicePixels>, Vec<u8>)>> {
        let em_size = glyph_run.fontEmSize;
        if !em_size.is_finite()
            || em_size <= 0.0
            || !baseline_origin.X.is_finite()
            || !baseline_origin.Y.is_finite()
        {
            return Ok(None);
        }
        let Some(font_face) = (*glyph_run.fontFace).clone() else {
            return Ok(None);
        };
        let Some(pixel_rect) = self.measure_svg_bounds(
            &font_face,
            run_glyph_id,
            em_size,
            glyph_run.isSideways.as_bool(),
            baseline_origin,
        )?
        else {
            return Ok(None);
        };
        let Some(target) = pixel_bounds_from_rect(pixel_rect) else {
            return Ok(None);
        };
        render_to_tight_bgra::<ID2D1DeviceContext4>(
            &self.factory,
            target,
            "Direct2D SVG EndDraw",
            |dc, default_brush| {
                // SAFETY: `dc`, `default_brush`, and `glyph_run` are valid for this draw call.
                unsafe {
                    dc.DrawSvgGlyphRun(
                        baseline_origin,
                        glyph_run,
                        default_brush,
                        None,
                        0,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
            },
        )
    }

    fn measure_svg_bounds(
        &self,
        font_face: &IDWriteFontFace,
        glyph_id: u16,
        em_size: f32,
        is_sideways: bool,
        baseline_origin: Vector2,
    ) -> Result<Option<D2D_RECT_F>> {
        // Keep `_com` first so all local COM objects drop before `CoUninitialize`.
        let _com = wic::ensure_com_apartment()?;
        // SAFETY: COM is initialized on this thread while the probe target and command list live.
        let (local_bounds, glyph_transform) = unsafe {
            let Some(render_target) = create_probe_target_with(&self.factory) else {
                return Ok(None);
            };
            let dc: ID2D1DeviceContext4 = render_target.cast()?;
            let default_brush: ID2D1Brush = render_target
                .CreateSolidColorBrush(&DEFAULT_FILL_COLOR, None)?
                .cast()?;
            let mut glyph_transform = Matrix3x2::identity();
            let mut glyph_image: Option<ID2D1CommandList> = None;
            if dc
                .GetSvgGlyphImage(
                    baseline_origin,
                    font_face,
                    em_size,
                    glyph_id,
                    is_sideways,
                    None,
                    &default_brush,
                    None,
                    0,
                    &mut glyph_transform,
                    &mut glyph_image,
                )
                .is_err()
            {
                return Ok(None);
            }
            let Some(command_list) = glyph_image else {
                return Ok(None);
            };
            let Ok(local_bounds) = dc.GetImageLocalBounds(&command_list) else {
                return Ok(None);
            };
            (local_bounds, glyph_transform)
        };
        Ok(transform_rect(local_bounds, glyph_transform))
    }
}
