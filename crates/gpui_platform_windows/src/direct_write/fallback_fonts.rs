//! Names the fallback fonts of a line before DirectWrite draws it.
//!
//! DirectWrite looks for a fallback font in each run of each line, also if it found one for the
//! same characters before. That is most of the time of a line in Chinese, Japanese or Korean, or
//! with a symbol. [`FallbackFonts`] asks once for each cluster and remembers the font.

use std::{cell::LazyCell, sync::OnceLock};

use anyhow::Result;
use gpui::{FontId, FontRun, GlyphId, TextCacheTrimMode};
use gpui_util::{ResultExt as _, collections::FxHashMap};
use parking_lot::Mutex;
use smallvec::SmallVec;
use unicode_segmentation::UnicodeSegmentation as _;
use windows::{
    System::UserProfile::GlobalizationPreferences,
    Win32::Graphics::DirectWrite::*,
    core::{BOOL, HSTRING, Interface as _, h},
};

use super::{
    DirectWriteComponents, DirectWriteState, FallbackAnalysisSource, FontFaceInfo, font_face_info,
    get_name, has_emoji_presentation,
    simple_text::{
        has_default_features, has_default_features_in_any_script, has_unapplied_features, is_simple,
    },
};

/// How many clusters are remembered. Chinese text uses a few thousand characters.
const MAX_CLUSTERS: usize = 16 * 1024;

/// How many characters DirectWrite is asked for at once.
const MAX_STRETCH: usize = 64;

/// The first character of Hebrew. The scripts before it are left to DirectWrite, because the
/// requested font almost always has them.
const FIRST_NAMED: char = '\u{590}';

#[derive(Default)]
pub(super) struct FallbackFonts {
    served: Mutex<ServedFonts>,
    system: OnceLock<Option<IDWriteFontFallback>>,
    /// The first Chinese, Japanese or Korean locale of the user.
    east_asian_locale: OnceLock<Option<HSTRING>>,
    /// Leaves all fonts to DirectWrite, to compare both ways.
    #[cfg(test)]
    is_off: bool,
}

impl FallbackFonts {
    pub(super) fn trim(&self, mode: TextCacheTrimMode) {
        let mut served = self.served.lock();
        match mode {
            TextCacheTrimMode::Idle => {
                served.characters = FxHashMap::default();
                served.clusters = FxHashMap::default();
                served.len = 0;
            }
            TextCacheTrimMode::Hidden => {
                *served = ServedFonts::default();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn cached_counts(&self) -> (usize, usize, usize, usize) {
        let served = self.served.lock();
        (
            served.fonts.len(),
            served.mapped.len(),
            served.characters.len(),
            served.len,
        )
    }
}

#[derive(Default)]
struct ServedFonts {
    fonts: Vec<NamedFont>,
    /// The fonts that DirectWrite has chosen. There are few, and examining one takes longer than
    /// laying out a line.
    mapped: Vec<MappedFont>,
    /// The color emoji font of Windows, for emoji that DirectWrite would draw in black.
    emoji: Option<Served>,
    characters: FxHashMap<(FontId, HanForms, char), Served>,
    /// Clusters of several characters.
    clusters: FxHashMap<(FontId, HanForms), FxHashMap<Box<str>, Served>>,
    /// The number of `clusters`.
    len: usize,
}

#[derive(Clone, Copy)]
enum Served {
    /// The requested font has the cluster.
    Requested,
    /// An index into [`ServedFonts::fonts`].
    Named(u16),
    /// Only DirectWrite can choose this font, for example because it also scales it.
    Unnamed,
}

#[derive(PartialEq)]
struct NamedFont {
    collection: IDWriteFontCollection1,
    family: HSTRING,
    typography: Typography,
}

/// A font that DirectWrite chose for text in another font.
struct MappedFont {
    requested: FontId,
    font: IDWriteFont3,
    face: IDWriteFontFace3,
    face_info: FontFaceInfo,
    served: Served,
    /// Whether the app both added the font and listed it for this text.
    chosen_by_app: bool,
}

/// When text in a fallback font needs the typography of the requested font.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Typography {
    /// The font has no feature that a typography turns on.
    Never,
    /// Not for simple text and emoji, see [`super::simple_text`].
    ComplexText,
    Always,
}

/// The language that Han characters are written in. Many of them look different in Chinese,
/// Japanese and Korean fonts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum HanForms {
    /// The text has no Han characters.
    None,
    /// The first of these languages that the user reads.
    Preferred,
    Japanese,
    Chinese,
}

/// A part of a line in a fallback font.
struct NamedRange {
    range: DWRITE_TEXT_RANGE,
    collection: IDWriteFontCollection1,
    family: HSTRING,
    /// Whether it is drawn the same without a typography, whatever is around.
    needs_no_typography: bool,
}

/// The fallback fonts of a line.
pub(super) struct NamedLine {
    ranges: SmallVec<[NamedRange; 4]>,
    /// Whether the fonts of all emoji are known and draw them the same without a typography.
    pub(super) emoji_need_no_typography: bool,
    /// Whether each emoji gets a font that has it in color, if there is one.
    pub(super) emoji_are_in_color: bool,
}

impl NamedLine {
    /// A line whose fallback fonts are left to DirectWrite.
    fn unnamed() -> Self {
        Self {
            ranges: SmallVec::new(),
            emoji_need_no_typography: false,
            emoji_are_in_color: false,
        }
    }

    pub(super) fn set_fonts(&self, layout: &IDWriteTextLayout) -> Result<()> {
        for named in &self.ranges {
            // SAFETY: The layout, the collection and the family name are live.
            unsafe {
                layout.SetFontCollection(&named.collection, named.range)?;
                layout.SetFontFamilyName(&named.family, named.range)?;
            }
        }
        Ok(())
    }

    /// Returns the parts of the line `text` that are drawn the same without a typography.
    pub(super) fn without_typography(&self, text: &[u16]) -> SmallVec<[DWRITE_TEXT_RANGE; 4]> {
        let mut parts = SmallVec::<[DWRITE_TEXT_RANGE; 4]>::new();
        let ranges = self.ranges.iter().filter(|named| named.needs_no_typography);
        for &NamedRange { range, .. } in ranges {
            if let Some(last) = parts.last_mut() {
                let last_end = last.startPosition + last.length;
                let between = &text[last_end as usize..range.startPosition as usize];
                // A space alone looks the same with any features.
                if between.iter().all(|&unit| unit == u16::from(b' ')) {
                    last.length = range.startPosition + range.length - last.startPosition;
                    continue;
                }
            }
            parts.push(range);
        }
        parts
    }
}

impl DirectWriteState {
    /// Finds the fallback fonts of `text`, so that DirectWrite doesn't look for them.
    pub(super) fn name_fallback_fonts(
        &self,
        components: &DirectWriteComponents,
        text: &str,
        font_runs: &[FontRun],
    ) -> NamedLine {
        let mut line = NamedLine {
            ranges: SmallVec::new(),
            emoji_need_no_typography: true,
            emoji_are_in_color: true,
        };
        if text.chars().all(|character| character < FIRST_NAMED) {
            return line;
        }
        #[cfg(test)]
        if self.fallback_fonts.is_off {
            return NamedLine::unnamed();
        }
        let han_forms = self.han_forms(components, text);
        let mut served_fonts = self.fallback_fonts.served.lock();
        let mut ranges = SmallVec::<[(DWRITE_TEXT_RANGE, u16, FontId); 4]>::new();
        let Some(first_run) = font_runs.first() else {
            return NamedLine::unnamed();
        };
        let mut runs = font_runs.iter();
        let (mut run_font, mut run_end) = (first_run.font_id, 0usize);
        let (mut counted, mut position) = (0, 0);
        for (start, cluster) in clusters(text) {
            position += utf16_len(&text[counted..start]);
            counted = start;
            while run_end <= start
                && let Some(run) = runs.next()
            {
                run_font = run.font_id;
                run_end = run_end.saturating_add(run.len);
            }
            // The fonts of a keycap, of a mark without a letter and of a cluster in two requested
            // fonts depend on the text around them. Leave such a line to DirectWrite.
            if start + cluster.len() > run_end
                || cluster.starts_with(|first| first < FIRST_NAMED)
                || cluster.ends_with('\u{200D}')
            {
                return NamedLine::unnamed();
            }
            let Some(run_slice) = text.get(start..run_end) else {
                return NamedLine::unnamed();
            };
            let is_east_asian = cluster.starts_with(is_east_asian_character);
            let han_forms = if is_east_asian {
                han_forms
            } else {
                HanForms::None
            };
            // The text that DirectWrite can be asked about together with this cluster.
            let stretch = run_slice.split(|character| {
                !stands_alone(character) || is_east_asian_character(character) != is_east_asian
            });
            let served = self.serve(
                components,
                &mut served_fonts,
                run_font,
                han_forms,
                cluster,
                stretch.into_iter().next().unwrap_or_default(),
            );
            let is_simple = cluster.chars().all(is_simple);
            let Served::Named(font) = served else {
                let is_known = matches!(served, Served::Requested);
                line.emoji_need_no_typography &= is_simple || is_known;
                line.emoji_are_in_color &= is_known;
                continue;
            };
            line.emoji_need_no_typography &=
                is_simple || served_fonts.fonts[font as usize].typography != Typography::Always;
            let length = utf16_len(cluster);
            match ranges.last_mut() {
                Some((range, last_font, requested))
                    if *last_font == font
                        && *requested == run_font
                        && range.startPosition + range.length == position =>
                {
                    range.length += length;
                }
                _ => {
                    let range = DWRITE_TEXT_RANGE {
                        startPosition: position,
                        length,
                    };
                    ranges.push((range, font, run_font));
                }
            }
        }
        // The app can turn on more features for its fonts.
        let has_default_features = LazyCell::new(|| {
            font_runs.iter().all(|run| {
                self.fonts
                    .get(run.font_id.0)
                    .is_some_and(has_default_features)
            })
        });
        line.ranges
            .extend(ranges.into_iter().map(|(range, font, _)| {
                let font = &served_fonts.fonts[font as usize];
                NamedRange {
                    range,
                    collection: font.collection.clone(),
                    family: font.family.clone(),
                    needs_no_typography: font.typography == Typography::Never
                        && *has_default_features,
                }
            }));
        line
    }

    /// Returns the font of `cluster` in text that requests the font `font_id`. `stretch` starts with
    /// the cluster and has only characters of the same kind, or is empty.
    fn serve(
        &self,
        components: &DirectWriteComponents,
        served_fonts: &mut ServedFonts,
        font_id: FontId,
        han_forms: HanForms,
        cluster: &str,
        stretch: &str,
    ) -> Served {
        let mut characters = cluster.chars();
        let character = characters.next().filter(|_| characters.next().is_none());
        let known = match character {
            Some(character) => served_fonts
                .characters
                .get(&(font_id, han_forms, character)),
            None => served_fonts
                .clusters
                .get(&(font_id, han_forms))
                .and_then(|clusters| clusters.get(cluster)),
        };
        if let Some(&served) = known {
            return served;
        }
        if served_fonts.characters.len() + served_fonts.len >= MAX_CLUSTERS {
            served_fonts.characters.clear();
            served_fonts.clusters.clear();
            served_fonts.len = 0;
        }
        let Some(character) = character else {
            let served = self
                .map_text(components, served_fonts, font_id, han_forms, cluster)
                .filter(|(_, mapped)| mapped.len() == cluster.len())
                .map_or(Served::Unnamed, |(served, _)| served);
            let clusters = served_fonts.clusters.entry((font_id, han_forms));
            clusters.or_default().insert(cluster.into(), served);
            served_fonts.len += 1;
            return served;
        };
        // Asking for one Chinese character takes as long as for the rest of the sentence.
        let end = stretch.char_indices().nth(MAX_STRETCH);
        let stretch = &stretch[..end.map_or(stretch.len(), |(end, _)| end)];
        let stretch = if stretch.is_empty() { cluster } else { stretch };
        let (served, mapped) = self
            .map_text(components, served_fonts, font_id, han_forms, stretch)
            .unwrap_or((Served::Unnamed, cluster));
        for character in mapped.chars() {
            let key = (font_id, han_forms, character);
            served_fonts.characters.entry(key).or_insert(served);
        }
        let key = (font_id, han_forms, character);
        *served_fonts.characters.entry(key).or_insert(served)
    }

    /// Asks DirectWrite for the font of the start of `text`, and returns the part that gets it.
    fn map_text<'a>(
        &self,
        components: &DirectWriteComponents,
        served_fonts: &mut ServedFonts,
        font_id: FontId,
        han_forms: HanForms,
        text: &'a str,
    ) -> Option<(Served, &'a str)> {
        let requested = self.fonts.get(font_id.0)?;
        // A layout has no fallback for fonts like Wingdings.
        // SAFETY: The face is a live COM object.
        if unsafe { requested.font_face.IsSymbolFont() }.as_bool() {
            return None;
        }
        let fallback = match &requested.fallbacks {
            Some(fallbacks) => fallbacks,
            None => self.system_fallback(components)?,
        };
        let units: SmallVec<[u16; 2]> = text.encode_utf16().collect();
        let len = units.len() as u32;
        let source: IDWriteTextAnalysisSource = FallbackAnalysisSource {
            text: units,
            locale: self.han_locale(components, han_forms).clone(),
        }
        .into();
        let (mut mapped_length, mut font, mut scale) = (0, None, 1.0);
        // SAFETY: The source owns `len` UTF-16 units and the locale. All COM inputs are live, and
        // the out pointers are valid for the call.
        unsafe {
            fallback.MapCharacters(
                &source,
                0,
                len,
                &requested.font_collection,
                &requested.font_family_h,
                requested.font_face.GetWeight(),
                requested.font_face.GetStyle(),
                requested.font_face.GetStretch(),
                &mut mapped_length,
                &mut font,
                &mut scale,
            )
        }
        .log_err()?;
        let font = font.filter(|_| scale == 1.0)?;
        let mapped_text = start_of(text, mapped_length)?;

        let known = served_fonts.mapped.iter().position(|mapped| {
            // SAFETY: Both fonts are live COM objects.
            mapped.requested == font_id && unsafe { mapped.font.Equals(&font) }.as_bool()
        });
        let mapped = match known {
            Some(known) => &served_fonts.mapped[known],
            None => {
                let mapped = self.examine(components, &mut served_fonts.fonts, font_id, font)?;
                served_fonts.mapped.push(mapped);
                served_fonts.mapped.last()?
            }
        };
        if has_emoji_presentation(text)
            && !mapped.chosen_by_app
            && let Some(first) = text.chars().next()
            && !has_color_glyph(&mapped.face, &mapped.face_info, first)
            && let Some(emoji_font) = self.emoji_font(components)
            && has_color_glyph(&emoji_font.font_face, &emoji_font.face_info, first)
        {
            let fonts = &mut served_fonts.fonts;
            let served = *served_fonts.emoji.get_or_insert_with(|| {
                let (collection, family) = (&emoji_font.font_collection, &emoji_font.font_family_h);
                name(fonts, collection, family, &emoji_font.font_face)
            });
            return Some((served, mapped_text));
        }
        Some((mapped.served, mapped_text))
    }

    /// Finds out how to name `font`, which DirectWrite chose for text that requests the font
    /// `font_id`.
    fn examine(
        &self,
        components: &DirectWriteComponents,
        fonts: &mut Vec<NamedFont>,
        font_id: FontId,
        font: IDWriteFont,
    ) -> Option<MappedFont> {
        let requested = self.fonts.get(font_id.0)?;
        // SAFETY: All fonts, faces and collections are live COM objects, and the out pointers are
        // valid for the calls.
        unsafe {
            let face: IDWriteFontFace3 = font.CreateFontFace().log_err()?.cast().log_err()?;
            let is_custom = self
                .custom_font_collection
                .GetFontFromFontFace(&face)
                .is_ok();
            let names = font.GetFontFamily().log_err()?.GetFamilyNames().log_err()?;
            let family = HSTRING::from(get_name(names, &components.locale).log_err()?);
            let is_requested = is_same_face(&face, &requested.font_face)?;
            let chosen_by_app = !is_requested
                && is_custom
                && requested
                    .fallback_families
                    .as_ref()
                    .is_some_and(|families| {
                        let family = family.to_string_lossy();
                        let mut families = families.fallback_list().iter();
                        families.any(|listed| listed.eq_ignore_ascii_case(&family))
                    });
            let served = if is_requested {
                Served::Requested
            } else {
                let collection = if is_custom {
                    &self.custom_font_collection
                } else {
                    &self.system_font_collection
                };
                // The layout looks the family up by its name and picks one of its faces.
                match matching_face(collection, &family, &requested.font_face) {
                    Some(named) if is_same_face(&face, &named)? => {
                        name(fonts, collection, &family, &face)
                    }
                    _ => Served::Unnamed,
                }
            };
            Some(MappedFont {
                requested: font_id,
                font: font.cast().log_err()?,
                face_info: font_face_info(&face),
                face,
                served,
                chosen_by_app,
            })
        }
    }

    fn system_fallback(&self, components: &DirectWriteComponents) -> Option<&IDWriteFontFallback> {
        let system = &self.fallback_fonts.system;
        system
            // SAFETY: The factory is a live COM object.
            .get_or_init(|| unsafe { components.factory.GetSystemFontFallback() }.log_err())
            .as_ref()
    }

    /// Finds the language of the Han characters in `text`.
    ///
    /// They look like in the first Chinese, Japanese or Korean language of the user, as on macOS.
    /// Without one, a line with kana is Japanese and any other line is Chinese. DirectWrite would
    /// draw the characters that Japanese has too in a Japanese font and the rest in a Chinese one.
    pub(super) fn han_forms(&self, components: &DirectWriteComponents, text: &str) -> HanForms {
        if !text.chars().any(is_east_asian_character) {
            HanForms::None
        } else if self.east_asian_locale(components).is_some() {
            HanForms::Preferred
        } else if text.chars().any(is_kana) {
            HanForms::Japanese
        } else {
            HanForms::Chinese
        }
    }

    pub(super) fn han_locale<'a>(
        &'a self,
        components: &'a DirectWriteComponents,
        han_forms: HanForms,
    ) -> &'a HSTRING {
        match han_forms {
            HanForms::None => &components.locale,
            HanForms::Preferred => self
                .east_asian_locale(components)
                .unwrap_or(&components.locale),
            HanForms::Japanese => h!("ja-JP"),
            HanForms::Chinese => h!("zh-CN"),
        }
    }

    fn east_asian_locale(&self, components: &DirectWriteComponents) -> Option<&HSTRING> {
        let locale = &self.fallback_fonts.east_asian_locale;
        locale
            .get_or_init(|| {
                let languages = GlobalizationPreferences::Languages().log_err();
                languages
                    .into_iter()
                    .flatten()
                    .chain([components.locale.clone()])
                    .find(is_east_asian)
            })
            .as_ref()
    }
}

fn is_east_asian(locale: &HSTRING) -> bool {
    let locale = locale.to_string_lossy();
    let language = locale.split('-').next().unwrap_or_default();
    ["zh", "ja", "ko"]
        .iter()
        .any(|east_asian| language.eq_ignore_ascii_case(east_asian))
}

fn is_same_face(face: &IDWriteFontFace3, other: &IDWriteFontFace3) -> Option<bool> {
    // SAFETY: Both faces are live COM objects.
    unsafe {
        let reference = face.GetFontFaceReference().log_err()?;
        let other = other.GetFontFaceReference().log_err()?;
        Some(reference.Equals(&other).as_bool())
    }
}

/// Returns the face that a layout picks for `family` in place of `requested`.
fn matching_face(
    collection: &IDWriteFontCollection1,
    family: &HSTRING,
    requested: &IDWriteFontFace3,
) -> Option<IDWriteFontFace3> {
    let (mut index, mut exists) = (0, BOOL::default());
    // SAFETY: The collection, the name and the face are live, and the out pointers are valid for
    // the calls.
    unsafe {
        collection
            .FindFamilyName(family, &mut index, &mut exists)
            .log_err()?;
        if !exists.as_bool() {
            return None;
        }
        let family = collection.GetFontFamily(index).log_err()?;
        let (weight, style) = (requested.GetWeight(), requested.GetStyle());
        let font = family
            .GetFirstMatchingFont(weight, requested.GetStretch(), style)
            .log_err()?;
        font.CreateFontFace().log_err()?.cast().log_err()
    }
}

/// Returns the place of a font in `fonts`, and adds it if it is new.
fn name(
    fonts: &mut Vec<NamedFont>,
    collection: &IDWriteFontCollection1,
    family: &HSTRING,
    face: &IDWriteFontFace3,
) -> Served {
    let font = NamedFont {
        collection: collection.clone(),
        family: family.clone(),
        typography: typography_of(face),
    };
    let index = fonts.iter().position(|known| *known == font);
    let index = index.unwrap_or_else(|| {
        fonts.push(font);
        fonts.len() - 1
    });
    index.try_into().map_or(Served::Unnamed, Served::Named)
}

fn has_color_glyph(face: &IDWriteFontFace3, info: &FontFaceInfo, character: char) -> bool {
    let mut glyph = 0;
    // SAFETY: Both pointers are to a single live value, as the count says.
    let result = unsafe { face.GetGlyphIndices(&u32::from(character), 1, &mut glyph) };
    result.is_ok() && glyph != 0 && info.is_color_glyph(GlyphId(glyph.into()))
}

fn typography_of(face: &IDWriteFontFace3) -> Typography {
    if !has_default_features_in_any_script(face) {
        Typography::Never
    } else if !has_unapplied_features(face) {
        Typography::ComplexText
    } else {
        Typography::Always
    }
}

/// Returns the clusters of `text` that can need a fallback font, with the offsets of their starts.
fn clusters(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut start = 0;
    std::iter::from_fn(move || {
        loop {
            let rest = &text[start..];
            let mut characters = rest.chars();
            let first = characters.next()?;
            let is_alone = characters
                .next()
                .is_none_or(|next| next < FIRST_NAMED || stands_alone(next));
            let cluster = if is_alone && (first < FIRST_NAMED || stands_alone(first)) {
                &rest[..first.len_utf8()]
            } else {
                rest.graphemes(true).next()?
            };
            let cluster_start = start;
            start += cluster.len();
            if cluster.chars().any(|character| character >= FIRST_NAMED) {
                return Some((cluster_start, cluster));
            }
        }
    })
}

/// Whether a character is never in a cluster with the character before it.
fn stands_alone(character: char) -> bool {
    match character {
        '\u{302A}'..='\u{302F}' | '\u{3099}' | '\u{309A}' | '\u{FF9E}' | '\u{FF9F}' => false,
        '\u{AC00}'..='\u{D7A3}' => true,
        _ => is_han(character) || is_kana(character),
    }
}

/// Whether a character is Chinese or Japanese, so that its form depends on the language.
pub(super) fn is_east_asian_character(character: char) -> bool {
    is_han(character) || is_kana(character)
}

/// Whether a character is written in Chinese, or is punctuation of Chinese and Japanese.
fn is_han(character: char) -> bool {
    matches!(
        character,
        '\u{2E80}'..='\u{303F}' // Radicals and punctuation
            | '\u{3100}'..='\u{312F}' // Bopomofo
            | '\u{31A0}'..='\u{31EF}' // Bopomofo and strokes
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF01}'..='\u{FF60}' // Fullwidth forms
            | '\u{20000}'..='\u{3FFFF}'
    )
}

fn is_kana(character: char) -> bool {
    matches!(
        character,
        '\u{3040}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF61}'..='\u{FF9F}'
    )
}

/// Returns the first `utf16_len` UTF-16 units of `text`, or `None` if they are no characters.
fn start_of(text: &str, utf16_len: u32) -> Option<&str> {
    let mut left = utf16_len as usize;
    let end = text.char_indices().find_map(|(end, character)| {
        let Some(after) = left.checked_sub(character.len_utf16()) else {
            return Some(end);
        };
        left = after;
        None
    });
    let start = &text[..end.unwrap_or(text.len())];
    (left == 0 && !start.is_empty()).then_some(start)
}

pub(super) fn utf16_len(text: &str) -> u32 {
    text.chars()
        .map(|character| character.len_utf16() as u32)
        .sum()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use anyhow::Result;
    use gpui::{Font, FontFeatures, FontRun, FontStyle, FontWeight, PlatformTextSystem as _, px};
    use windows::core::{HSTRING, h};

    use super::{
        super::DirectWriteTextSystem, MAX_CLUSTERS, MAX_STRETCH, Typography, clusters,
        typography_of,
    };

    /// A text system whose user has `preferred` as the first Chinese, Japanese or Korean locale.
    fn text_system(
        regional: &HSTRING,
        preferred: Option<&HSTRING>,
    ) -> Result<DirectWriteTextSystem> {
        let mut fonts = DirectWriteTextSystem::new()?;
        fonts.components.locale = regional.clone();
        let locale = &fonts.state.get_mut().fallback_fonts.east_asian_locale;
        assert!(locale.set(preferred.cloned()).is_ok());
        Ok(fonts)
    }

    #[test]
    fn named_fonts_draw_the_same_as_the_fonts_of_directwrite() -> Result<()> {
        // Malgun Gothic draws the brackets of a Korean user, so it has text that needs `vert`.
        for locale in [h!("zh-CN"), h!("ko-KR")] {
            compare_with_directwrite(locale)?;
        }
        Ok(())
    }

    fn compare_with_directwrite(locale: &HSTRING) -> Result<()> {
        // Both ways ask for the fonts of the same language.
        let fonts = text_system(locale, Some(locale))?;
        fonts.add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../../assets/fonts/lilex/Lilex-Regular.ttf"
        ))])?;

        let font_id = |family: &'static str, weight, style| {
            fonts.font_id(&Font {
                weight,
                style,
                ..gpui::font(family)
            })
        };
        // Malgun Gothic has this feature, but none that is on by default.
        let vertical = fonts.font_id(&Font {
            features: FontFeatures::new([("vert".parse()?, 1)]),
            ..gpui::font("Segoe UI")
        })?;
        let requested = [
            vertical,
            font_id("Segoe UI", FontWeight::NORMAL, FontStyle::Normal)?,
            font_id("Segoe UI", FontWeight::BOLD, FontStyle::Italic)?,
            font_id("Consolas", FontWeight::NORMAL, FontStyle::Normal)?,
            font_id("Lilex", FontWeight::NORMAL, FontStyle::Normal)?,
            font_id("Wingdings", FontWeight::NORMAL, FontStyle::Normal)?,
        ];
        for text in [
            "今天天气很好，我们一起去吃饭。「好」",
            "今日は天気がいい。カタカナ か\u{3099} ｶﾞ",
            "오늘은, 날씨가 좋다. 「가」 漢字 AV 1월",
            "가「나」다",
            "आज मौसम अच्छा है, क्षत्रिय",
            "วันนี้อากาศดี ไปเดินเล่น",
            "الطقس جميل 今天 اليوم",
            "שָׁלוֹם 한국어 עולם",
            "✓ готово ✔ да ✕ нет → ☎ ★ ① 𝒜 \u{e0b0}",
            "▶\u{fe0f} ♥\u{fe0f} ⬛ ⭐",
            "To 😀, ⭐ ❤\u{fe0f} 👍🏽 👨\u{200d}👩\u{200d}👧 🇺🇸. AV",
            "1\u{fe0f}\u{20e3} ©\u{fe0f} ♥ ⭐\u{fe0e} 今",
            " \u{5b9} 今\u{200d} 天",
        ] {
            let middle = text.floor_char_boundary(text.len() / 2);
            let mut lines = requested.map(|font_id| {
                let len = text.len();
                vec![FontRun { font_id, len }]
            });
            let halves = [(requested[1], middle), (requested[3], text.len() - middle)];
            lines[4].splice(.., halves.map(|(font_id, len)| FontRun { font_id, len }));
            for runs in lines {
                let layout = |is_off| {
                    fonts.state.write().fallback_fonts.is_off = is_off;
                    let line = fonts.layout_line(text, px(16.), &runs);
                    let mut glyphs = Vec::new();
                    let mut positions = vec![line.width];
                    for run in &line.runs {
                        for glyph in &run.glyphs {
                            glyphs.push((run.font_id, glyph.id, glyph.index, glyph.is_emoji));
                            positions.extend([glyph.position.x, glyph.position.y]);
                        }
                    }
                    (glyphs, positions)
                };
                let (expected, expected_positions) = layout(true);
                for _ in 0..2 {
                    let (glyphs, positions) = layout(false);
                    assert_eq!(glyphs, expected, "{text:?} {runs:?}");
                    // Fewer runs add up in another order, which can change the last bit.
                    let off = positions.iter().zip(&expected_positions);
                    let off = off.map(|(position, expected)| (*position - *expected).abs());
                    assert!(
                        off.into_iter().all(|off| off < px(0.001)),
                        "{text:?} {runs:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn han_characters_of_a_line_have_one_font() -> Result<()> {
        // Japanese fonts lack 们, 饭 and 觉.
        let chinese = "今天我们吃饭，你觉得";
        let japanese = "今日は天気";
        let han_font = |preferred, text: &str| -> Result<_> {
            let fonts = text_system(h!("en-US"), preferred)?;
            let font_id = fonts.font_id(&gpui::font("Segoe UI"))?;
            let len = text.len();
            let line = fonts.layout_line(text, px(16.), &[FontRun { font_id, len }]);
            let state = fonts.state.read();
            let families = line.runs.iter();
            let families = families.map(|run| state.fonts[run.font_id.0].font_family_h.to_string());
            let mut families = families.collect::<Vec<_>>();
            families.dedup();
            Ok(families)
        };
        let fonts = text_system(h!("en-US"), None)?;
        for family in ["Microsoft YaHei UI", "Yu Gothic UI"] {
            // Editions of Windows for servers can lack them.
            if fonts.font_id(&gpui::font(family)).is_err() {
                return Ok(());
            }
        }
        assert_eq!(han_font(None, chinese)?, ["Microsoft YaHei UI"]);
        assert_eq!(han_font(None, japanese)?, ["Yu Gothic UI"]);
        assert_eq!(han_font(Some(h!("ja")), "今日")?, ["Yu Gothic UI"]);
        assert_eq!(
            han_font(Some(h!("zh-Hans-CN")), "今日")?,
            ["Microsoft YaHei UI"]
        );
        assert_eq!(
            han_font(Some(h!("zh-Hant-TW")), "今日")?,
            ["Microsoft JhengHei UI"]
        );
        Ok(())
    }

    #[test]
    fn clusters_are_found_in_any_text() {
        let found = |text| clusters(text).collect::<Vec<_>>();
        assert_eq!(found("Привет, AV"), []);
        assert_eq!(found("a今b天"), [(1, "今"), (5, "天")]);
        assert_eq!(found("か\u{3099}か"), [(0, "か\u{3099}"), (6, "か")]);
        assert_eq!(found("1\u{fe0f}\u{20e3}2"), [(0, "1\u{fe0f}\u{20e3}")]);
        assert_eq!(found("e\u{301}👍🏽"), [(3, "👍🏽")]);
        assert_eq!(found("가 각"), [(0, "가"), (4, "각")]);
    }

    #[test]
    fn typography_is_left_out_for_fonts_without_features() -> Result<()> {
        let fonts = DirectWriteTextSystem::new()?;
        fonts.add_fonts(vec![Cow::Borrowed(include_bytes!(
            "../../../gpui/test_fonts/GpuiTestFeatures.ttf"
        ))])?;
        for (family, expected) in [
            ("Malgun Gothic", Typography::Never),
            ("Segoe UI Emoji", Typography::ComplexText),
            ("GpuiTestFeatures", Typography::Always),
        ] {
            let Ok(font_id) = fonts.font_id(&gpui::font(family)) else {
                continue;
            };
            let state = fonts.state.read();
            let typography = typography_of(&state.fonts[font_id.0].font_face);
            assert!(typography == expected, "{family}");
        }
        Ok(())
    }

    #[test]
    fn remembered_clusters_are_bounded() -> Result<()> {
        let fonts = text_system(h!("en-US"), None)?;
        let font_id = fonts.font_id(&gpui::font("Segoe UI"))?;
        let characters = ('\u{4E00}'..='\u{9FFF}').collect::<Vec<_>>();
        assert!(characters.len() > MAX_CLUSTERS);
        for line in characters.chunks(512) {
            let text = line.iter().collect::<String>();
            let len = text.len();
            fonts.layout_line(&text, px(16.), &[FontRun { font_id, len }]);
        }
        let state = fonts.state.read();
        let served = state.fallback_fonts.served.lock();
        assert!((1..MAX_CLUSTERS + MAX_STRETCH).contains(&served.characters.len()));
        Ok(())
    }
}
