pub(crate) use gpui_renderer_wgpu::SystemTextRenderingMode;

use anyhow::Result;
use gpui::{
    Bounds, DevicePixels, Font, FontData, FontId, FontMetrics, FontRun, GenericFontFamily, GlyphId,
    Hsla, LineLayout, MissingGlyphSink, Pixels, PlatformTextSystem, RenderGlyphParams,
    SharedString, Size, TextCacheTrimMode, TextRenderingMode,
};
use gpui_renderer_wgpu::CosmicTextSystem;
use gpui_util::ResultExt as _;
use parking_lot::Mutex;
use std::{
    borrow::Cow,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

/// A [`CosmicTextSystem`] that lists the system fonts on its own thread.
///
/// Listing them opens every installed font file, which would delay the first window. The first use
/// of a font waits for the list, and what the app sets up before that is applied right after it.
pub(crate) struct BackgroundTextSystem {
    loading: Mutex<Option<Loading>>,
    loaded: OnceLock<CosmicTextSystem>,
}

struct Loading {
    thread: JoinHandle<CosmicTextSystem>,
    requested: Arc<AtomicBool>,
    fonts: Vec<Cow<'static, [u8]>>,
    missing_glyph_sink: Option<Arc<dyn MissingGlyphSink>>,
    rendering_mode: SystemTextRenderingMode,
}

impl BackgroundTextSystem {
    pub(crate) fn new(system_font_fallback: &'static str) -> Self {
        Self::load_with(move || CosmicTextSystem::new(system_font_fallback))
    }

    /// # Panics
    ///
    /// Panics if the thread can't be started.
    fn load_with(load: impl FnOnce() -> CosmicTextSystem + Send + 'static) -> Self {
        let requested = Arc::new(AtomicBool::new(false));
        let stop = requested.clone();
        let thread = std::thread::Builder::new()
            .name("System fonts".to_owned())
            .spawn(move || {
                let mut system = load();
                system.preload_system_font_coverage(|| stop.load(Ordering::Relaxed));
                system
            })
            .expect("failed to start the thread that lists the system fonts");
        Self {
            loading: Mutex::new(Some(Loading {
                thread,
                requested,
                fonts: Vec::new(),
                missing_glyph_sink: None,
                rendering_mode: SystemTextRenderingMode::default(),
            })),
            loaded: OnceLock::new(),
        }
    }

    fn loaded(&self) -> &CosmicTextSystem {
        self.loaded.get_or_init(|| {
            let loading = self.loading.lock().take().expect("fonts are listed once");
            loading.requested.store(true, Ordering::Relaxed);
            let text_system = loading
                .thread
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            text_system.add_fonts(loading.fonts).log_err();
            text_system.set_missing_glyph_sink(loading.missing_glyph_sink);
            text_system.set_system_rendering_mode(loading.rendering_mode);
            text_system
        })
    }

    /// Sets the desktop's preferred antialiasing, which text with
    /// [`TextRenderingMode::PlatformDefault`] uses.
    ///
    /// Returns whether the preference changed, in which case windows must repaint their text.
    #[cfg(any(test, feature = "wayland", feature = "x11"))]
    pub(crate) fn set_system_rendering_mode(&self, mode: SystemTextRenderingMode) -> bool {
        if let Some(loading) = &mut *self.loading.lock() {
            return std::mem::replace(&mut loading.rendering_mode, mode) != mode;
        }
        self.loaded().set_system_rendering_mode(mode)
    }
}

impl PlatformTextSystem for BackgroundTextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        if let Some(loading) = &mut *self.loading.lock() {
            loading.fonts.extend(fonts);
            return Ok(());
        }
        self.loaded().add_fonts(fonts)
    }

    fn set_missing_glyph_sink(&self, sink: Option<Arc<dyn MissingGlyphSink>>) {
        if let Some(loading) = &mut *self.loading.lock() {
            loading.missing_glyph_sink = sink;
            return;
        }
        self.loaded().set_missing_glyph_sink(sink);
    }

    fn all_font_names(&self) -> Vec<String> {
        self.loaded().all_font_names()
    }

    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        self.loaded().font_id(descriptor)
    }

    fn generic_font_family(&self, family: GenericFontFamily) -> Option<SharedString> {
        self.loaded().generic_font_family(family)
    }

    fn font_data(&self, font_id: FontId) -> Option<FontData> {
        self.loaded().font_data(font_id)
    }

    fn fallback_font(
        &self,
        font_id: FontId,
        character: char,
        excluded: &[FontId],
    ) -> Option<FontId> {
        self.loaded().fallback_font(font_id, character, excluded)
    }

    fn prewarm_fonts(&self, font_ids: &[FontId]) {
        self.loaded().prewarm_fonts(font_ids);
    }

    fn trim_caches(&self, mode: TextCacheTrimMode) {
        if let Some(loaded) = self.loaded.get() {
            loaded.trim_caches(mode);
        }
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.loaded().font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.loaded().typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.loaded().advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.loaded().glyph_for_char(font_id, ch)
    }

    fn glyph_raster_size(&self, params: &RenderGlyphParams) -> Pixels {
        self.loaded().glyph_raster_size(params)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.loaded().glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.loaded().rasterize_glyph(params, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        self.loaded().layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.loaded().recommended_rendering_mode(font_id, font_size)
    }

    fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.loaded().glyph_dilation_for_color(color)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;
    use std::sync::mpsc;

    const LILEX: &[u8] = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");
    const PLEX: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");

    #[test]
    fn setting_up_the_text_system_does_not_wait_for_the_system_fonts() {
        let (release, released) = mpsc::channel::<()>();
        let load = || {
            let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
            text_system.add_fonts(vec![Cow::Borrowed(PLEX)]).unwrap();
            text_system
        };
        let background = BackgroundTextSystem::load_with(move || {
            released.recv().unwrap();
            load()
        });
        let immediate = load();

        // None of these may wait, because the system fonts are not listed until `release`.
        let fonts = || vec![Cow::Borrowed(LILEX)];
        background.add_fonts(fonts()).unwrap();
        background.set_missing_glyph_sink(None);
        background.trim_caches(TextCacheTrimMode::Idle);
        background.trim_caches(TextCacheTrimMode::Hidden);
        let gray = SystemTextRenderingMode::Grayscale;
        assert!(background.set_system_rendering_mode(gray));
        assert!(!background.set_system_rendering_mode(gray));
        assert!(background.loaded.get().is_none());
        release.send(()).unwrap();

        immediate.add_fonts(fonts()).unwrap();
        immediate.set_system_rendering_mode(gray);
        assert_eq!(background.all_font_names(), immediate.all_font_names());
        let layout = |text_system: &dyn PlatformTextSystem, family: &'static str| {
            let text = "Text, текст";
            let font_id = text_system.font_id(&gpui::font(family)).unwrap();
            let run = FontRun {
                len: text.len(),
                font_id,
            };
            let mode = text_system.recommended_rendering_mode(font_id, px(16.));
            let layout = text_system.layout_line(text, px(16.), &[run]);
            format!("{font_id:?} {mode:?} {layout:?}")
        };
        for family in ["Lilex", "IBM Plex Sans"] {
            assert_eq!(layout(&background, family), layout(&immediate, family));
        }
        background.trim_caches(TextCacheTrimMode::Idle);
        background.trim_caches(TextCacheTrimMode::Hidden);
        for family in ["Lilex", "IBM Plex Sans"] {
            assert_eq!(layout(&background, family), layout(&immediate, family));
        }
        assert!(!background.set_system_rendering_mode(gray));
        background.add_fonts(fonts()).unwrap();
        assert_eq!(background.all_font_names(), immediate.all_font_names());
    }

    #[test]
    fn zoomed_text_shares_the_glyphs_of_whole_sizes() {
        let text_system = BackgroundTextSystem::load_with(|| {
            let text_system = CosmicTextSystem::new_without_system_fonts("IBM Plex Sans");
            text_system.add_fonts(vec![Cow::Borrowed(PLEX)]).unwrap();
            text_system
        });
        let font_id = text_system.font_id(&gpui::font("IBM Plex Sans")).unwrap();
        for font_size in [13.6, 14., 14.4] {
            let params = RenderGlyphParams {
                font_id,
                glyph_id: text_system.glyph_for_char(font_id, 'a').unwrap(),
                font_size: px(font_size),
                subpixel_variant: Default::default(),
                scale_factor: 1.,
                is_emoji: false,
                subpixel_rendering: false,
                dilation: 0,
            };
            assert_eq!(text_system.glyph_raster_size(&params), px(14.));
        }
    }
}
