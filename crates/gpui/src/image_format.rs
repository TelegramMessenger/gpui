use crate::SharedString;
use std::{borrow::Cow, sync::Arc};

/// The MIME type of an encoded image, independent of the installed decoder.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ImageFormat(SharedString);

impl ImageFormat {
    /// Portable Network Graphics.
    pub const PNG: Self = Self(SharedString::new_static("image/png"));
    /// JPEG.
    pub const JPEG: Self = Self(SharedString::new_static("image/jpeg"));
    /// WebP.
    pub const WEBP: Self = Self(SharedString::new_static("image/webp"));
    /// Graphics Interchange Format.
    pub const GIF: Self = Self(SharedString::new_static("image/gif"));
    /// Scalable Vector Graphics.
    pub const SVG: Self = Self(SharedString::new_static("image/svg+xml"));
    /// Windows bitmap.
    pub const BMP: Self = Self(SharedString::new_static("image/bmp"));
    /// Tagged Image File Format.
    pub const TIFF: Self = Self(SharedString::new_static("image/tiff"));
    /// Windows icon.
    pub const ICO: Self = Self(SharedString::new_static("image/ico"));
    /// Netpbm portable anymap.
    pub const PNM: Self = Self(SharedString::new_static("image/x-portable-anymap"));

    /// Parses an image media type, ignoring parameters and normalizing case and aliases.
    /// The subtype must be a concrete [RFC 6838 restricted name](https://www.rfc-editor.org/rfc/rfc6838#section-4.2).
    pub fn from_mime_type(value: &str) -> Option<Self> {
        let essence = value.split_once(';').map_or(value, |(mime, _)| mime).trim();
        let (prefix, subtype) = essence.split_at_checked("image/".len())?;
        if !prefix.eq_ignore_ascii_case("image/")
            || subtype.len() > 127
            || !subtype.as_bytes().first()?.is_ascii_alphanumeric()
        {
            return None;
        }
        let mut needs_lowercase = prefix != "image/";
        for byte in subtype.bytes() {
            if !byte.is_ascii_alphanumeric() && !b"!#$&-^_.+".contains(&byte) {
                return None;
            }
            needs_lowercase |= byte.is_ascii_uppercase();
        }
        let mime = if needs_lowercase {
            Cow::Owned(essence.to_ascii_lowercase())
        } else {
            Cow::Borrowed(essence)
        };
        Some(match mime.as_ref() {
            "image/jpg" | "image/pjpeg" => Self::JPEG,
            "image/x-bmp" | "image/x-ms-bmp" => Self::BMP,
            "image/tif" => Self::TIFF,
            "image/x-icon" | "image/vnd.microsoft.icon" => Self::ICO,
            _ => Self(mime.into()),
        })
        .map(|format| match format.mime_type() {
            "image/x-png" => Self::PNG,
            "image/x-tiff" => Self::TIFF,
            "image/x-ico" | "image/icon" => Self::ICO,
            _ => format,
        })
    }

    /// The format of a file with this extension, in any case and without a dot.
    #[doc(hidden)]
    pub fn from_extension(extension: &str) -> Option<Self> {
        Some(match extension.to_ascii_lowercase().as_str() {
            "png" => Self::PNG,
            "jpg" | "jpeg" | "jfif" => Self::JPEG,
            "webp" => Self::WEBP,
            "gif" => Self::GIF,
            "svg" => Self::SVG,
            "bmp" => Self::BMP,
            "tif" | "tiff" => Self::TIFF,
            "ico" => Self::ICO,
            _ => return None,
        })
    }

    /// The canonical MIME type without parameters.
    pub fn mime_type(&self) -> &str {
        &self.0
    }

    /// The conventional file extension for a built-in format, or `bin` if unknown.
    #[deprecated(
        since = "0.4.0",
        note = "use ImageFormat::mime_type() and choose a file extension in your application instead"
    )]
    pub fn extension(&self) -> &'static str {
        match self.mime_type() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/svg+xml" => "svg",
            "image/bmp" => "bmp",
            "image/tiff" => "tiff",
            "image/ico" => "ico",
            "image/x-portable-anymap" => "pnm",
            _ => "bin",
        }
    }
}

#[allow(non_upper_case_globals)]
impl ImageFormat {
    /// Alias for [`Self::PNG`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::PNG instead")]
    pub const Png: Self = Self::PNG;
    /// Alias for [`Self::JPEG`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::JPEG instead")]
    pub const Jpeg: Self = Self::JPEG;
    /// Alias for [`Self::WEBP`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::WEBP instead")]
    pub const Webp: Self = Self::WEBP;
    /// Alias for [`Self::GIF`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::GIF instead")]
    pub const Gif: Self = Self::GIF;
    /// Alias for [`Self::SVG`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::SVG instead")]
    pub const Svg: Self = Self::SVG;
    /// Alias for [`Self::BMP`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::BMP instead")]
    pub const Bmp: Self = Self::BMP;
    /// Alias for [`Self::TIFF`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::TIFF instead")]
    pub const Tiff: Self = Self::TIFF;
    /// Alias for [`Self::ICO`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::ICO instead")]
    pub const Ico: Self = Self::ICO;
    /// Alias for [`Self::PNM`].
    #[deprecated(since = "0.4.0", note = "use ImageFormat::PNM instead")]
    pub const Pnm: Self = Self::PNM;
}

static BUILT_INS: [ImageFormat; 9] = [
    ImageFormat::PNG,
    ImageFormat::JPEG,
    ImageFormat::WEBP,
    ImageFormat::GIF,
    ImageFormat::SVG,
    ImageFormat::BMP,
    ImageFormat::TIFF,
    ImageFormat::ICO,
    ImageFormat::PNM,
];

/// Iterator over the built-in formats.
pub type ImageFormatIter = std::array::IntoIter<ImageFormat, { BUILT_INS.len() }>;

/// Iterates GPUI's built-in formats, not the capabilities of a particular decoder.
impl strum::IntoEnumIterator for ImageFormat {
    type Iterator = ImageFormatIter;

    fn iter() -> Self::Iterator {
        BUILT_INS.clone().into_iter()
    }
}

/// Preference order when the clipboard offers multiple representations of an image.
/// Formats outside this list are still eligible, in the order offered by the source.
#[derive(Clone, Debug)]
pub struct ClipboardImagePreferences(Arc<[ImageFormat]>);

impl ClipboardImagePreferences {
    /// Prioritizes `formats`, retaining the built-in formats as fallbacks.
    pub fn new(formats: &[ImageFormat]) -> Self {
        let mut ordered = Vec::new();
        for format in formats.iter().chain(&BUILT_INS) {
            if !ordered.contains(format) {
                ordered.push(format.clone());
            }
        }
        Self(ordered.into())
    }

    /// Preferred formats followed by the built-in fallbacks.
    pub fn formats(&self) -> &[ImageFormat] {
        &self.0
    }

    /// Lower ranks are preferred. Unlisted formats share the last rank.
    pub fn rank(&self, format: &ImageFormat) -> usize {
        self.0
            .iter()
            .position(|candidate| candidate == format)
            .unwrap_or(self.0.len())
    }
}

impl Default for ClipboardImagePreferences {
    fn default() -> Self {
        Self(Arc::from(BUILT_INS.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Image;

    #[test]
    fn image_mime_types_normalize_prefix_and_subtype_independently() {
        for mime in [
            "image/x-demo",
            "IMAGE/x-demo",
            "image/x-Demo",
            "Image/X-DEMO",
        ] {
            assert_eq!(
                ImageFormat::from_mime_type(mime).unwrap().mime_type(),
                "image/x-demo"
            );
        }
        assert_eq!(ImageFormat::from_mime_type("imageé/png"), None);
    }

    #[test]
    fn image_mime_types_are_canonical_and_open_ended() {
        let format = ImageFormat::from_mime_type("IMAGE/vnd.Example+Raster; version=1").unwrap();
        assert_eq!(format.mime_type(), "image/vnd.example+raster");
        assert_eq!(
            ImageFormat::from_mime_type("image/JPG"),
            Some(ImageFormat::JPEG)
        );
        assert_eq!(
            ImageFormat::from_mime_type("image/tif"),
            Some(ImageFormat::TIFF)
        );
        assert_eq!(
            ImageFormat::from_mime_type("image/x-icon"),
            Some(ImageFormat::ICO)
        );
        assert_eq!(
            ImageFormat::from_mime_type("image/svg+xml;charset=utf-8"),
            Some(ImageFormat::SVG)
        );
        for invalid in [
            "text/plain",
            "image/*",
            "image/",
            "image/.bad",
            "image/a/b",
            "image/a b",
            "image/a\0b",
        ] {
            assert!(
                ImageFormat::from_mime_type(invalid).is_none(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn legacy_png_tiff_and_ico_aliases_use_the_canonical_format_preference() {
        for (offered, expected) in [
            ("image/x-png", ImageFormat::PNG),
            ("IMAGE/X-PNG; charset=binary", ImageFormat::PNG),
            ("image/x-tiff", ImageFormat::TIFF),
            ("image/x-ico", ImageFormat::ICO),
            ("IMAGE/X-ICO", ImageFormat::ICO),
            ("image/icon", ImageFormat::ICO),
        ] {
            let preferences = ClipboardImagePreferences::new(std::slice::from_ref(&expected));
            let format = ImageFormat::from_mime_type(offered).unwrap();
            assert_eq!(format, expected, "{offered:?}");
            assert_eq!(preferences.rank(&format), 0, "{offered:?}");
        }
    }

    #[cfg(feature = "image")]
    #[test]
    fn legacy_png_tiff_and_ico_aliases_decode_with_default_decoder() {
        use crate::{DefaultImageDecoder, ImageDecodeLimits, ImageDecoder as _};
        use image::{Rgba, RgbaImage};
        use std::io::Cursor;

        let pixel = RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 255]));
        for (offered, encoded_format) in [
            ("image/x-png", image::ImageFormat::Png),
            ("image/x-tiff", image::ImageFormat::Tiff),
            ("image/x-ico", image::ImageFormat::Ico),
            ("image/icon", image::ImageFormat::Ico),
        ] {
            let mut bytes = Cursor::new(Vec::new());
            pixel.write_to(&mut bytes, encoded_format).unwrap();
            let format = ImageFormat::from_mime_type(offered).unwrap();
            let decoded = DefaultImageDecoder
                .decode(bytes.get_ref(), Some(&format), ImageDecodeLimits::default())
                .unwrap()
                .expect("alias should decode with DefaultImageDecoder");
            assert_eq!(decoded.as_bytes(0).unwrap(), [3, 2, 1, 255], "{offered:?}");
        }
    }

    #[test]
    fn image_cache_identity_includes_declared_format() {
        let bytes = vec![1, 2, 3];
        let image = Image::from_bytes(ImageFormat::PNG, bytes.clone());
        let other = Image::from_bytes(ImageFormat::from_mime_type("image/jxl").unwrap(), bytes);
        assert_ne!(image.id(), other.id());
    }

    #[test]
    fn clipboard_aliases_use_the_canonical_format_preference() {
        for (offered, expected) in [
            ("image/x-bmp", ImageFormat::BMP),
            ("image/x-MS-bmp", ImageFormat::BMP),
            ("image/pjpeg", ImageFormat::JPEG),
        ] {
            let preferences = ClipboardImagePreferences::new(std::slice::from_ref(&expected));
            let format = ImageFormat::from_mime_type(offered).unwrap();
            assert_eq!(format, expected);
            assert!(preferences.rank(&format) < preferences.rank(&ImageFormat::PNG));
        }
    }

    #[test]
    fn clipboard_preferences_rank_but_do_not_filter_formats() {
        let jxl = ImageFormat::from_mime_type("image/jxl").unwrap();
        let prefs = ClipboardImagePreferences::new(&[jxl.clone(), ImageFormat::TIFF, jxl.clone()]);
        assert_eq!(
            &prefs.formats()[..3],
            &[jxl, ImageFormat::TIFF, ImageFormat::PNG]
        );
        assert_eq!(prefs.formats().len(), BUILT_INS.len() + 1);
        let unlisted = ImageFormat::from_mime_type("image/custom").unwrap();
        assert!(prefs.rank(&ImageFormat::PNG) < prefs.rank(&unlisted));
        assert_eq!(prefs.rank(&ImageFormat::TIFF), 1);
    }
}
