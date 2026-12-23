use std::{cmp::Reverse, ops::Deref};

use skrifa::{
    FontRef, Tag,
    raw::{
        FontRead,
        tables::{
            cbdt::Cbdt,
            cblc::Cblc,
            colr::Colr,
            cpal::Cpal,
            head::Head,
            hhea::Hhea,
            maxp::Maxp,
            post::Post,
            sbix::{Sbix, Strike},
        },
    },
};

use crate::{FallbackFontClass, GlyphId};

/// The `COLR` glyphs a text system's rasterizer draws in color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColrSupport {
    /// Glyphs with a version 0 base glyph record, drawn as layers of solid colors.
    Layers,
    /// Glyphs with version 0 layers or a version 1 paint graph.
    LayersAndPaintGraphs,
}

/// Whether a text system's rasterizer draws the color images of `CBDT` and `sbix` glyphs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorBitmapSupport {
    /// Color images are drawn, so glyphs with one are color glyphs.
    Drawn,
    /// Color images are not drawn, so glyphs with one are drawn from their outlines, as text.
    NotDrawn,
}

/// The color glyph formats a text system's rasterizer draws in color.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorGlyphSupport {
    /// The `COLR` glyphs drawn in color.
    pub colr: ColrSupport,
    /// Whether `CBDT` and `sbix` color images are drawn.
    pub bitmaps: ColorBitmapSupport,
}

/// What a text system needs to know about a font face to shape with it, read from the face's
/// OpenType tables: which of its glyphs to draw in color, and which class of fallback font
/// stands in for it when it lacks a glyph.
///
/// A face whose tables can't be read has no color glyphs and is proportional.
#[derive(Clone, Debug, Default)]
pub struct FontFaceInfo {
    color_glyphs: Box<[u8]>,
    fallback_class: FallbackFontClass,
}

impl FontFaceInfo {
    /// Reads the face at `face_index` of a font file or collection.
    pub fn from_font_data(data: &[u8], face_index: u32, support: ColorGlyphSupport) -> Self {
        let Ok(face) = FontRef::from_index(data, face_index) else {
            return Self::default();
        };
        Self::from_tables(
            |tag| face.table_data(Tag::new(&tag)).map(|data| data.as_bytes()),
            support,
        )
    }

    /// Reads a face from its individual tables, for text systems that expose tables rather
    /// than font files. `table` returns the table with the given tag, if the face has it.
    pub fn from_tables<T: Deref<Target = [u8]>>(
        mut table: impl FnMut([u8; 4]) -> Option<T>,
        support: ColorGlyphSupport,
    ) -> Self {
        let ColorGlyphSupport { colr, bitmaps } = support;
        let (Some(head), Some(hhea), Some(maxp)) =
            (table(*b"head"), table(*b"hhea"), table(*b"maxp"))
        else {
            return Self::default();
        };
        let (Ok(head), Ok(_), Ok(maxp)) = (
            Head::read((&*head).into()),
            Hhea::read((&*hhea).into()),
            Maxp::read((&*maxp).into()),
        ) else {
            return Self::default();
        };
        let count = maxp.num_glyphs();
        if count == 0 || !(16..=16384).contains(&head.units_per_em()) {
            return Self::default();
        }
        let fallback_class = if read::<Post>(table(*b"post").as_deref())
            .is_some_and(|post| post.is_fixed_pitch() != 0)
        {
            FallbackFontClass::Monospace
        } else {
            FallbackFontClass::Proportional
        };
        let layers = table(*b"COLR");
        let layers = read::<Colr>(layers.as_deref())
            .filter(|_| read::<Cpal>(table(*b"CPAL").as_deref()).is_some_and(has_palettes));
        // Read bitmap tables directly: Core Text gives us individual tables, not the
        // complete font Skrifa's `BitmapStrikes` requires. `BitmapStrikes` also skips
        // `sbix` glyphs that reference another glyph's image through a `dupe` record.
        let (cbdt, cblc, sbix) = match bitmaps {
            ColorBitmapSupport::Drawn => {
                let cbdt = table(*b"CBDT");
                let cblc = cbdt.as_ref().and_then(|_| table(*b"CBLC"));
                (cbdt, cblc, table(*b"sbix"))
            }
            ColorBitmapSupport::NotDrawn => (None, None, None),
        };
        let cbdt = read::<Cbdt>(cbdt.as_deref()).zip(read::<Cblc>(cblc.as_deref()));
        let mut strikes = Vec::new();
        if let Some(sbix) = sbix
            .as_deref()
            .and_then(|data| Sbix::read(data.into(), count.into()).ok())
        {
            strikes.extend(sbix.strikes().iter().flatten());
            strikes.sort_by_key(|strike| Reverse(strike.ppem()));
        }
        if layers.is_none() && strikes.is_empty() && cbdt.is_none() {
            return Self {
                fallback_class,
                color_glyphs: Box::default(),
            };
        }

        let color_ids = (0..count).filter(|&id| {
            let glyph = skrifa::GlyphId::from(id);
            let in_colr = layers.as_ref().is_some_and(|layers| {
                layers.v0_base_glyph(glyph).is_some()
                    || (colr == ColrSupport::LayersAndPaintGraphs
                        && layers.v1_base_glyph(glyph).is_some())
            });
            in_colr
                || if !strikes.is_empty() {
                    strikes.iter().any(|strike| has_sbix_image(strike, glyph))
                } else {
                    cbdt.as_ref()
                        .is_some_and(|(data, locations)| has_cbdt_image(data, locations, glyph))
                }
        });
        let mut color_glyphs = vec![0; usize::from(count.div_ceil(8))];
        let mut len = 0;
        for id in color_ids {
            let byte = usize::from(id / 8);
            color_glyphs[byte] |= 1 << (id % 8);
            len = byte + 1;
        }
        color_glyphs.truncate(len);
        Self {
            color_glyphs: color_glyphs.into_boxed_slice(),
            fallback_class,
        }
    }

    /// Returns whether the rasterizer draws `glyph_id` in color.
    #[inline]
    pub fn is_color_glyph(&self, glyph_id: GlyphId) -> bool {
        self.color_glyphs
            .get((glyph_id.0 / 8) as usize)
            .is_some_and(|byte| byte & (1 << (glyph_id.0 % 8)) != 0)
    }

    /// Returns the class of fallback font that stands in for this face, from the `isFixedPitch`
    /// field of its `post` table.
    pub fn fallback_class(&self) -> FallbackFontClass {
        self.fallback_class
    }
}

fn read<'a, T: FontRead<'a, Args = ()>>(bytes: Option<&'a [u8]>) -> Option<T> {
    T::read(bytes?.into()).ok()
}

fn has_palettes(cpal: Cpal<'_>) -> bool {
    // Cpal::read checks only the header. The indices and color records are read lazily.
    let Some(Ok(records)) = cpal.color_records_array() else {
        return false;
    };
    let indices = cpal.color_record_indices();
    let entries = usize::from(cpal.num_palette_entries());
    cpal.version() <= 1
        && entries > 0
        && !indices.is_empty()
        && indices.len() == usize::from(cpal.num_palettes())
        && indices
            .iter()
            .all(|index| usize::from(index.get()) + entries <= records.len())
}

fn has_sbix_image(strike: &Strike, mut glyph: skrifa::GlyphId) -> bool {
    // A duplicate bitmap can itself point to another duplicate. Bound cycles in bad fonts.
    for _ in 0..10 {
        let Ok(Some(image)) = strike.glyph_data(glyph) else {
            return false;
        };
        if image.graphic_type() == Tag::new(b"png ") {
            // An sbix PNG must at least contain the IHDR dimensions.
            return image.data().len() >= 24 && image.data().starts_with(b"\x89PNG\r\n\x1a\n");
        }
        let [hi, lo] = image.data() else { return false };
        if image.graphic_type() != Tag::new(b"dupe") {
            return false;
        }
        glyph = u16::from_be_bytes([*hi, *lo]).into();
    }
    false
}

fn has_cbdt_image(data: &Cbdt, locations: &Cblc, glyph: skrifa::GlyphId) -> bool {
    let glyph_id = glyph.to_u32();
    locations.bitmap_sizes().iter().rev().any(|size| {
        if !(size.start_glyph_index().to_u32()..=size.end_glyph_index().to_u32())
            .contains(&glyph_id)
        {
            return false;
        }
        let Ok(location) = size.location(locations.offset_data(), glyph) else {
            return false;
        };
        // The images are most of an emoji font. Looking into each of them would load the whole
        // font into memory, so this reads only where they are.
        let has_metrics = location.metrics.is_some();
        let is_32_bit = location.bit_depth == 32;
        let header_len = match location.format {
            // The length of the PNG follows small, big or no metrics.
            17 => 5 + 4,
            18 => 8 + 4,
            19 if has_metrics => 4,
            // The pixels follow small, big or no metrics.
            1 | 2 if is_32_bit => 5,
            6 | 7 if is_32_bit => 8,
            5 if is_32_bit && has_metrics => 0,
            _ => return false,
        };
        let end = location.data_offset.checked_add(location.data_size);
        location.data_size > header_len && end.is_some_and(|end| end <= data.offset_data().len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::MetadataProvider;

    const COLOR_FONT: &[u8] = include_bytes!("../../test_fonts/GpuiTestColor.ttf");
    const COLOR_V1_FONT: &[u8] = include_bytes!("../../test_fonts/GpuiTestColorV1.ttf");
    const LILEX: &[u8] = include_bytes!("../../../../assets/fonts/lilex/Lilex-Regular.ttf");

    const LAYERS: ColorGlyphSupport = ColorGlyphSupport {
        colr: ColrSupport::Layers,
        bitmaps: ColorBitmapSupport::Drawn,
    };
    const PAINT_GRAPHS: ColorGlyphSupport = ColorGlyphSupport {
        colr: ColrSupport::LayersAndPaintGraphs,
        bitmaps: ColorBitmapSupport::Drawn,
    };

    fn glyph(data: &[u8], character: char) -> GlyphId {
        let face = FontRef::new(data).unwrap();
        GlyphId(face.charmap().map(character).unwrap().to_u32())
    }

    fn from_tables(data: &[u8], support: ColorGlyphSupport) -> FontFaceInfo {
        let face = FontRef::new(data).unwrap();
        FontFaceInfo::from_tables(
            |tag| {
                face.table_data(Tag::new(&tag))
                    .map(|data| data.as_bytes().to_vec())
            },
            support,
        )
    }

    #[test]
    fn colr_layer_glyphs_are_color_glyphs() {
        for info in [
            FontFaceInfo::from_font_data(COLOR_FONT, 0, LAYERS),
            from_tables(COLOR_FONT, LAYERS),
        ] {
            assert!(info.is_color_glyph(glyph(COLOR_FONT, 'A')));
            assert!(!info.is_color_glyph(glyph(COLOR_FONT, 'm')));
        }
    }

    #[test]
    fn colr_paint_graphs_are_color_glyphs_only_where_drawn() {
        let paint_graph = glyph(COLOR_V1_FONT, 'A');
        for (support, is_color_glyph) in [(LAYERS, false), (PAINT_GRAPHS, true)] {
            for info in [
                FontFaceInfo::from_font_data(COLOR_V1_FONT, 0, support),
                from_tables(COLOR_V1_FONT, support),
            ] {
                assert_eq!(
                    info.is_color_glyph(paint_graph),
                    is_color_glyph,
                    "{support:?}"
                );
            }
        }
    }

    const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01";

    /// A `CBLC` table with one size for glyphs 1 and 2, whose images start at byte 4 of `CBDT`.
    /// With index format 1 only glyph 2 has an image, with index format 2 both have one.
    fn bitmap_locations(
        index_format: u16,
        image_format: u16,
        bit_depth: u8,
        image_len: u32,
    ) -> Vec<u8> {
        let mut table = Vec::new();
        for value in [0x00030000u32, 1, 56, 28, 1] {
            table.extend(value.to_be_bytes());
        }
        table.resize(48, 0);
        table.extend([0, 1, 0, 2, 16, 16, bit_depth, 1]);
        table.extend([0, 1, 0, 2, 0, 0, 0, 8]);
        table.extend(index_format.to_be_bytes());
        table.extend(image_format.to_be_bytes());
        table.extend(4u32.to_be_bytes());
        if index_format == 1 {
            table.extend([0; 8]);
            table.extend(image_len.to_be_bytes());
        } else {
            table.extend(image_len.to_be_bytes());
            table.extend([1; 8]);
        }
        table
    }

    #[test]
    fn empty_bitmap_does_not_borrow_the_next_glyphs_image() {
        // Glyphs 1 and 2 start at the same offset, so only glyph 2 owns the format 17 PNG.
        let locations = bitmap_locations(1, 17, 32, 33);
        let mut data = vec![0, 3, 0, 0, 1, 1, 0, 0, 1, 0, 0, 0, 24];
        data.extend(PNG_HEADER);
        let data = Cbdt::read(data.as_slice().into()).unwrap();
        let locations = Cblc::read(locations.as_slice().into()).unwrap();
        assert!(!has_cbdt_image(&data, &locations, skrifa::GlyphId::new(1)));
        assert!(has_cbdt_image(&data, &locations, skrifa::GlyphId::new(2)));
    }

    #[test]
    fn bitmaps_are_found_without_reading_them() {
        for (index_format, image_format, bit_depth, header_len) in [
            (1, 17, 32, Some(9)),
            (1, 18, 32, Some(12)),
            (2, 19, 32, Some(4)),
            // The metrics are missing in the index.
            (1, 19, 32, None),
            (1, 1, 32, Some(5)),
            (1, 2, 32, Some(5)),
            (2, 5, 32, Some(0)),
            (1, 6, 32, Some(8)),
            (1, 7, 32, Some(8)),
            // Without color.
            (1, 1, 8, None),
            (2, 5, 1, None),
            // Composites of other glyphs.
            (1, 8, 32, None),
            (1, 9, 32, None),
        ] {
            let has_image = |image_len, missing| {
                let locations = bitmap_locations(index_format, image_format, bit_depth, image_len);
                let locations = Cblc::read(locations.as_slice().into()).unwrap();
                let images = if index_format == 1 { 1 } else { 2 };
                // The images are all zeros, so their own headers say that they are empty.
                let mut data = vec![0; 4 + images * image_len as usize - missing];
                data[1] = 3;
                let data = Cbdt::read(data.as_slice().into()).unwrap();
                has_cbdt_image(&data, &locations, skrifa::GlyphId::new(2))
            };
            let case = format!("format {image_format}, {bit_depth} bits");
            let Some(header_len) = header_len else {
                assert!(!has_image(40, 0), "{case}");
                continue;
            };
            assert!(has_image(header_len + 1, 0), "{case}");
            assert!(!has_image(header_len, 0), "{case} without an image");
            assert!(!has_image(header_len + 1, 1), "{case}, cut off");
        }
    }

    #[test]
    fn sbix_follows_duplicate_images_but_stops_on_cycles() {
        // Three glyphs: a PNG header, a duplicate of it and a self-reference.
        let mut bytes = vec![0, 16, 0, 72];
        for offset in [20u32, 52, 62, 72] {
            bytes.extend(offset.to_be_bytes());
        }
        bytes.extend(b"\0\0\0\0png ");
        bytes.extend(PNG_HEADER);
        bytes.extend(b"\0\0\0\0dupe\0\0");
        bytes.extend(b"\0\0\0\0dupe\0\x02");
        let strike = Strike::read(bytes.as_slice().into(), 3).unwrap();
        assert!(has_sbix_image(&strike, skrifa::GlyphId::new(0)));
        assert!(has_sbix_image(&strike, skrifa::GlyphId::new(1)));
        assert!(!has_sbix_image(&strike, skrifa::GlyphId::new(2)));
    }

    #[test]
    fn sbix_checks_smaller_and_same_ppem_strikes() {
        let face = FontRef::new(COLOR_FONT).unwrap();
        let num_glyphs = usize::from(
            Maxp::read(face.table_data(Tag::new(b"maxp")).unwrap())
                .unwrap()
                .num_glyphs(),
        );
        let glyph_a = glyph(COLOR_FONT, 'A');
        let glyph_m = glyph(COLOR_FONT, 'm');

        let build_strike = |ppem: u16, entries: &[(u32, &[u8; 4], &[u8])]| {
            let mut strike = Vec::new();
            strike.extend(ppem.to_be_bytes());
            strike.extend(72u16.to_be_bytes());
            let header_len = 4 + (num_glyphs + 1) * 4;
            let mut data = Vec::new();
            for id in 0..num_glyphs {
                strike.extend(((header_len + data.len()) as u32).to_be_bytes());
                if let Some((_, tag, payload)) = entries
                    .iter()
                    .find(|(entry_id, _, _)| *entry_id == id as u32)
                {
                    data.extend([0, 0, 0, 0]);
                    data.extend(*tag);
                    data.extend(*payload);
                }
            }
            strike.extend(((header_len + data.len()) as u32).to_be_bytes());
            strike.extend(data);
            strike
        };

        let build_sbix = |strikes: &[Vec<u8>]| {
            let mut sbix = Vec::new();
            sbix.extend(1u16.to_be_bytes());
            sbix.extend(1u16.to_be_bytes());
            sbix.extend((strikes.len() as u32).to_be_bytes());
            let mut offset = 8 + strikes.len() * 4;
            for strike in strikes {
                sbix.extend((offset as u32).to_be_bytes());
                offset += strike.len();
            }
            for strike in strikes {
                sbix.extend(strike);
            }
            sbix
        };

        let smaller = build_strike(
            16,
            &[
                (glyph_a.0, b"png ", PNG_HEADER),
                (glyph_m.0, b"png ", PNG_HEADER),
            ],
        );
        let larger = build_strike(32, &[(glyph_a.0, b"png ", PNG_HEADER)]);
        let trailing_mask = build_strike(32, &[(glyph_a.0, b"mask", &[0; 24])]);

        for (case, sbix) in [
            (
                "glyph only in smaller strike",
                build_sbix(&[smaller.clone(), larger.clone()]),
            ),
            (
                "trailing non-PNG strike at same ppem",
                build_sbix(&[smaller, larger, trailing_mask]),
            ),
        ] {
            let info = FontFaceInfo::from_tables(
                |tag| match &tag {
                    b"COLR" | b"CPAL" | b"CBDT" | b"CBLC" => None,
                    b"sbix" => Some(sbix.as_slice()),
                    _ => face.table_data(Tag::new(&tag)).map(|data| data.as_bytes()),
                },
                LAYERS,
            );
            assert!(info.is_color_glyph(glyph_a), "{case}");
            assert!(info.is_color_glyph(glyph_m), "{case}");
            assert!(!info.is_color_glyph(GlyphId(0)), "{case}");
        }
    }

    #[test]
    fn cbdt_checks_all_matching_strikes() {
        let image_len = 33u32;
        let build_cblc = |strikes: &[(u8, u8, u16, [u32; 3])]| {
            let mut table = Vec::new();
            table.extend(0x00030000u32.to_be_bytes());
            table.extend((strikes.len() as u32).to_be_bytes());
            let subtable_base = 8 + strikes.len() * 48;
            for (index, &(ppem, bit_depth, _, _)) in strikes.iter().enumerate() {
                let array_offset = (subtable_base + index * 28) as u32;
                table.extend(array_offset.to_be_bytes());
                table.extend(28u32.to_be_bytes());
                table.extend(1u32.to_be_bytes());
                table.extend([0; 28]);
                table.extend([0, 1, 0, 2, ppem, ppem, bit_depth, 1]);
            }
            for &(_, _, image_format, offsets) in strikes {
                table.extend([0, 1, 0, 2, 0, 0, 0, 8]);
                table.extend(1u16.to_be_bytes());
                table.extend(image_format.to_be_bytes());
                table.extend(4u32.to_be_bytes());
                for offset in offsets {
                    table.extend(offset.to_be_bytes());
                }
            }
            table
        };

        let mut data = vec![0; 4 + 2 * image_len as usize];
        data[1] = 3;
        let data = Cbdt::read(data.as_slice().into()).unwrap();

        // The 32 ppem strike leaves glyph 1 empty, while the 16 ppem strike has images for both.
        let empty_in_larger = build_cblc(&[
            (16, 32, 17, [0, image_len, 2 * image_len]),
            (32, 32, 17, [0, 0, image_len]),
        ]);
        let locations = Cblc::read(empty_in_larger.as_slice().into()).unwrap();
        assert!(has_cbdt_image(&data, &locations, skrifa::GlyphId::new(1)));
        assert!(has_cbdt_image(&data, &locations, skrifa::GlyphId::new(2)));
        assert!(!has_cbdt_image(&data, &locations, skrifa::GlyphId::new(0)));

        // The 32 ppem strike is 8-bit grayscale, while the 16 ppem strike is 32-bit color.
        let grayscale_larger = build_cblc(&[
            (16, 32, 1, [0, image_len, 2 * image_len]),
            (32, 8, 1, [0, image_len, 2 * image_len]),
        ]);
        let locations = Cblc::read(grayscale_larger.as_slice().into()).unwrap();
        assert!(has_cbdt_image(&data, &locations, skrifa::GlyphId::new(1)));
        assert!(has_cbdt_image(&data, &locations, skrifa::GlyphId::new(2)));
    }

    #[test]
    fn missing_palette_and_disabled_bitmaps_do_not_mark_color_glyphs() {
        let face = FontRef::new(COLOR_FONT).unwrap();
        let info = FontFaceInfo::from_tables(
            |tag| match &tag {
                b"CPAL" => None,
                b"CBDT" | b"CBLC" | b"sbix" => panic!("bitmap lookup is disabled"),
                _ => face.table_data(Tag::new(&tag)).map(|data| data.as_bytes()),
            },
            ColorGlyphSupport {
                bitmaps: ColorBitmapSupport::NotDrawn,
                ..LAYERS
            },
        );
        assert!(!info.is_color_glyph(glyph(COLOR_FONT, 'A')));
    }

    #[test]
    fn unusable_palettes_do_not_mark_color_glyphs() {
        let face = FontRef::new(COLOR_FONT).unwrap();
        let palette = face.table_data(Tag::new(b"CPAL")).unwrap().as_bytes();
        let cpal = Cpal::read(palette.into()).unwrap();
        let mut empty = palette.to_vec();
        empty[cpal.num_palette_entries_byte_range()].fill(0);
        let mut invalid_index = palette.to_vec();
        invalid_index[cpal.color_record_indices_byte_range()].fill(0xff);
        for (case, data) in [
            ("no palettes", &[0; 12][..]),
            ("empty palette", empty.as_slice()),
            ("out-of-range index", invalid_index.as_slice()),
            ("missing indices", &palette[..12]),
            ("truncated records", &palette[..palette.len() - 1]),
        ] {
            let info = FontFaceInfo::from_tables(
                |tag| match &tag {
                    b"CPAL" => Some(data),
                    _ => face.table_data(Tag::new(&tag)).map(|data| data.as_bytes()),
                },
                LAYERS,
            );
            assert!(!info.is_color_glyph(glyph(COLOR_FONT, 'A')), "{case}");
        }
    }

    #[test]
    fn fallback_class_follows_fixed_pitch() {
        for (data, fallback_class) in [
            (LILEX, FallbackFontClass::Monospace),
            (COLOR_FONT, FallbackFontClass::Proportional),
        ] {
            assert_eq!(
                FontFaceInfo::from_font_data(data, 0, LAYERS).fallback_class(),
                fallback_class
            );
            assert_eq!(from_tables(data, LAYERS).fallback_class(), fallback_class);
        }
    }
}
