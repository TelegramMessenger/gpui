//! The language that fonts shape text for.

use gpui::FontRun;
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation as _;
use windows::{
    Win32::Graphics::DirectWrite::*,
    core::{HSTRING, Result, h},
};

use super::{
    DirectWriteComponents, DirectWriteState, FontInfo,
    fallback_fonts::{is_east_asian_character, utf16_len},
};

/// The locale without a language. A font shapes text in it with its default features.
const NO_LANGUAGE: &HSTRING = h!("");

impl DirectWriteState {
    /// Leaves the language out of the text in a layout that has fewer features with it. Chinese and
    /// Japanese characters keep it, because it decides about their forms.
    pub(super) fn leave_out_languages(
        &self,
        components: &DirectWriteComponents,
        layout: &IDWriteTextLayout,
        text: &str,
        font_runs: &[FontRun],
    ) -> Result<()> {
        let drops_features = |run: &FontRun| {
            self.fonts
                .get(run.font_id.0)
                .is_some_and(|font| font.language_drops_features(components))
        };
        if !font_runs.iter().any(drops_features) {
            return Ok(());
        }
        let mut rest = text;
        let mut position = 0;
        for run in font_runs {
            let Some((run_text, after)) = rest.split_at_checked(run.len) else {
                break;
            };
            rest = after;
            if drops_features(run) {
                for range in without_east_asian_characters(run_text, position) {
                    // SAFETY: The layout and the locale are live, and the range is within the text
                    // of `layout`.
                    unsafe { layout.SetLocaleName(NO_LANGUAGE, range)? };
                }
            }
            position += utf16_len(run_text);
        }
        Ok(())
    }
}

/// Returns the parts of `text`, which starts at the UTF-16 offset `position`, between its Chinese
/// and Japanese characters. A character stays together with the variation selectors after it.
fn without_east_asian_characters(
    text: &str,
    mut position: u32,
) -> SmallVec<[DWRITE_TEXT_RANGE; 4]> {
    let mut parts = SmallVec::<[DWRITE_TEXT_RANGE; 4]>::new();
    let mut starts_part = true;
    for cluster in text.graphemes(true) {
        let length = utf16_len(cluster);
        if cluster.starts_with(is_east_asian_character) {
            starts_part = true;
        } else if let Some(part) = parts.last_mut().filter(|_| !starts_part) {
            part.length += length;
        } else {
            starts_part = false;
            parts.push(DWRITE_TEXT_RANGE {
                startPosition: position,
                length,
            });
        }
        position += length;
    }
    parts
}

impl FontInfo {
    /// Returns the locale to shape text without Chinese and Japanese characters for: the regional
    /// format of the user, or none if the font has fewer features with it.
    pub(super) fn shaping_locale<'a>(&self, components: &'a DirectWriteComponents) -> &'a HSTRING {
        if self.language_drops_features(components) {
            NO_LANGUAGE
        } else {
            &components.locale
        }
    }

    /// Whether Latin text loses `calt`, which has the ligatures of fonts for code, and other
    /// features in the language of the user.
    ///
    /// A font can list features for a language, and text in that language gets no others. Lilex
    /// Regular lists only the letter forms, `locl`, for Dutch, Romanian and Catalan, and Maple Mono
    /// CN for Dutch and Traditional Chinese. The regional format isn't the language of the text
    /// anyway, so its letter forms are the smaller loss.
    ///
    /// A font can also leave out features on purpose: Segoe Script lists neither `calt` nor `locl`
    /// for Turkish, and doesn't join `fi` there. So this asks for `locl` too.
    fn language_drops_features(&self, components: &DirectWriteComponents) -> bool {
        *self.language_drops_features.get_or_init(|| {
            let analyzer = &components.plain_text;
            let default = analyzer.latin_features(&self.font_face, NO_LANGUAGE);
            let listed = analyzer.latin_features(&self.font_face, &components.locale);
            default.contains(&DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES)
                && !listed.contains(&DWRITE_FONT_FEATURE_TAG_CONTEXTUAL_ALTERNATES)
                && listed.contains(&DWRITE_FONT_FEATURE_TAG_LOCALIZED_FORMS)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anyhow::Result;
    use gpui::{Font, FontFeatures, FontId, FontRun, GlyphId, PlatformTextSystem as _, px};
    use windows::{
        Win32::{Graphics::DirectWrite::*, System::SystemServices::LOCALE_NAME_MAX_LENGTH},
        core::{HSTRING, h},
    };

    use super::super::DirectWriteTextSystem;

    const LILEX: &[u8] = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");
    const TEST_FEATURES: &[u8] = include_bytes!("../../../gpui/test_fonts/GpuiTestFeatures.ttf");
    const IBM_PLEX_SANS: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");

    fn text_system(locale: &HSTRING, lilex: Vec<u8>) -> Result<DirectWriteTextSystem> {
        let mut fonts = DirectWriteTextSystem::new()?;
        fonts.components.locale = locale.clone();
        fonts.add_fonts(vec![Cow::Owned(lilex), Cow::Borrowed(IBM_PLEX_SANS)])?;
        Ok(fonts)
    }

    /// Returns a font with another tag for a language or a feature.
    fn renamed(font: &[u8], old: &[u8; 4], new: &[u8; 4]) -> Vec<u8> {
        let mut font = font.to_vec();
        let starts = (0..font.len()).filter(|&start| font[start..].starts_with(old));
        let starts = starts.collect::<Vec<_>>();
        assert!(!starts.is_empty());
        for start in starts {
            font[start..start + 4].copy_from_slice(new);
        }
        font
    }

    fn glyphs(fonts: &DirectWriteTextSystem, runs: &[(FontId, &str)]) -> Vec<GlyphId> {
        let text = runs.iter().map(|(_, text)| *text).collect::<String>();
        let runs = runs.iter().map(|&(font_id, text)| FontRun {
            font_id,
            len: text.len(),
        });
        let line = fonts.layout_line(&text, px(16.), &runs.collect::<Vec<_>>());
        let runs = line.runs.into_iter();
        runs.flat_map(|run| run.glyphs.into_iter().map(|glyph| glyph.id))
            .collect()
    }

    /// The glyphs of lines in Lilex and IBM Plex Sans, by what they show.
    fn lines(locale: &HSTRING, lilex: Vec<u8>) -> Result<Vec<(&'static str, Vec<GlyphId>)>> {
        let fonts = text_system(locale, lilex)?;
        let lilex = fonts.font_id(&gpui::font("Lilex"))?;
        let plex = fonts.font_id(&gpui::font("IBM Plex Sans"))?;
        let slashed_zero = fonts.font_id(&Font {
            features: FontFeatures::new([("zero".parse()?, 1)]),
            ..gpui::font("Lilex")
        })?;
        let first = glyphs(&fonts, &[(lilex, "a == b")]);
        Ok(vec![
            ("the first line, which DirectWrite lays out", first),
            ("a plain line", glyphs(&fonts, &[(lilex, "a == b")])),
            ("a feature", glyphs(&fonts, &[(slashed_zero, "a 0 b")])),
            (
                "a second font in a line that DirectWrite lays out",
                glyphs(&fonts, &[(plex, "→ x "), (lilex, "== a")]),
            ),
            // The language of the user decides about the font of the first two glyphs.
            (
                "text after Chinese",
                glyphs(&fonts, &[(lilex, "今天 a == b")]).split_off(2),
            ),
        ])
    }

    #[test]
    fn ligatures_and_features_do_not_depend_on_the_regional_format() -> Result<()> {
        // Lilex with the features of Romanian for Traditional Chinese, as in Maple Mono CN.
        let chinese = renamed(LILEX, b"ROM ", b"ZHT ");
        // The same for English. Most computers that run this test have the format en-US, and no
        // language must not mean that of Windows.
        let no_english = renamed(LILEX, b"CAT ", b"ENG ");
        let lilex = LILEX.to_vec();
        let english = lines(h!("en-US"), lilex.clone())?;
        for (locale, font) in [
            (h!("nl-NL"), &lilex),
            (h!("ro-RO"), &lilex),
            (h!("ca-ES"), &lilex),
            (h!("zh-TW"), &chinese),
            (h!("en-US"), &no_english),
        ] {
            for (line, english) in lines(locale, font.clone())?.iter().zip(&english) {
                assert_eq!(line, english, "{locale}");
            }
        }
        Ok(())
    }

    #[test]
    fn fonts_without_these_ligatures_keep_the_letters_of_the_regional_format() -> Result<()> {
        let cedilla = |locale, runs: [(&'static str, &str); 2]| -> Result<_> {
            let fonts = text_system(locale, LILEX.to_vec())?;
            let runs = runs.map(|(family, text)| Ok((fonts.font_id(&gpui::font(family))?, text)));
            Ok(glyphs(
                &fonts,
                &runs.into_iter().collect::<Result<Vec<_>>>()?,
            ))
        };
        for runs in [
            [("IBM Plex Sans", "ş"), ("IBM Plex Sans", "")],
            [("Lilex", "→ "), ("IBM Plex Sans", "ş")],
        ] {
            assert_ne!(cedilla(h!("ro-RO"), runs)?, cedilla(h!("en-US"), runs)?);
        }
        Ok(())
    }

    #[test]
    fn languages_that_a_font_supports_stay() -> Result<()> {
        let dutch = h!("nl-NL");
        for (family, font, expected) in [
            ("Lilex", LILEX.to_vec(), h!("")),
            // Dutch text gets both `calt` and `locl`.
            ("GpuiTestFeatures", TEST_FEATURES.to_vec(), dutch),
            // Dutch has ligatures of its own, as Turkish has in Segoe Script.
            ("Lilex", renamed(LILEX, b"locl", b"liga"), dutch),
        ] {
            let fonts = text_system(dutch, font)?;
            let font_id = fonts.font_id(&gpui::font(family))?;
            let state = fonts.state.read();
            let locale = state.fonts[font_id.0].shaping_locale(&fonts.components);
            assert_eq!(locale, expected, "{family}");
        }
        Ok(())
    }

    #[test]
    fn chinese_and_japanese_characters_keep_the_language() -> Result<()> {
        let dutch = h!("nl-NL");
        let fonts = text_system(dutch, LILEX.to_vec())?;
        let mut text = String::new();
        let mut font_runs = Vec::new();
        // Whether each UTF-16 unit has a language.
        let mut expected = Vec::new();
        for (family, part, has_language) in [
            ("IBM Plex Sans", "é 今 x", true),
            ("Lilex", "😀 == ", false),
            ("Lilex", "葛\u{E0100}〰\u{FE0F}城", true),
            ("Lilex", " e\u{301}", false),
        ] {
            let font_id = fonts.font_id(&gpui::font(family))?;
            text += part;
            font_runs.push(FontRun {
                font_id,
                len: part.len(),
            });
            expected.extend(part.encode_utf16().map(|_| has_language));
        }
        let text_wide = text.encode_utf16().collect::<Vec<_>>();
        let mut has_language = Vec::new();
        // SAFETY: All COM objects and texts are live, and `name` outlives the call that fills it.
        unsafe {
            let factory = &fonts.components.factory;
            let format = factory.CreateTextFormat(
                h!("Lilex"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                16.,
                dutch,
            )?;
            let layout = factory.CreateTextLayout(&text_wide, &format, 1000., 1000.)?;
            let state = fonts.state.read();
            state.leave_out_languages(&fonts.components, &layout, &text, &font_runs)?;
            for position in 0..text_wide.len() {
                let mut name = [0; LOCALE_NAME_MAX_LENGTH as usize];
                layout.GetLocaleName(position as u32, &mut name, None)?;
                has_language.push(name[0] != 0);
            }
        }
        assert_eq!(has_language, expected);
        Ok(())
    }
}
