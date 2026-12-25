use std::fmt::Write as _;

use gpui::{ClipboardString, ImageFormat};
use objc2::rc::Retained;
use objc2_foundation::NSString;
use objc2_uniform_type_identifiers::UTType;

/// Uniform Type Identifier for UTF-8 plain text on Apple pasteboards.
pub const TEXT_TYPE: &str = "public.utf8-plain-text";
/// Private pasteboard type storing the big-endian 64-bit hash of GPUI text.
pub const TEXT_HASH_TYPE: &str = "dev.gpui.text-hash";
/// Private pasteboard type storing UTF-8 GPUI clipboard string metadata.
pub const METADATA_TYPE: &str = "dev.gpui.metadata";
/// Prefix used to encode unregistered image MIME types as pasteboard UTIs.
pub const PRIVATE_IMAGE_TYPE_PREFIX: &str = "dev.gpui.image.";

/// Built-in image format to Apple Uniform Type Identifier mappings.
pub const BUILTIN_IMAGE_TYPES: [(ImageFormat, &str); 9] = [
    (ImageFormat::PNG, "public.png"),
    (ImageFormat::JPEG, "public.jpeg"),
    (ImageFormat::WEBP, "org.webmproject.webp"),
    (ImageFormat::GIF, "com.compuserve.gif"),
    (ImageFormat::SVG, "public.svg-image"),
    (ImageFormat::BMP, "com.microsoft.bmp"),
    (ImageFormat::TIFF, "public.tiff"),
    (ImageFormat::ICO, "com.microsoft.ico"),
    (ImageFormat::PNM, "public.pbm"),
];

/// Verifies the big-endian GPUI text hash before reading UTF-8 metadata.
pub fn verify_metadata(
    text: &str,
    read_hash: impl FnOnce() -> Option<Vec<u8>>,
    read_metadata: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<String> {
    let hash_bytes: [u8; 8] = read_hash()?.as_slice().try_into().ok()?;
    if u64::from_be_bytes(hash_bytes) != ClipboardString::text_hash(text) {
        return None;
    }
    String::from_utf8(read_metadata()?).ok()
}

/// Maps an Apple pasteboard Uniform Type Identifier to a GPUI [`ImageFormat`].
pub fn image_format_for_type(kind: &NSString) -> Option<ImageFormat> {
    let identifier = kind.to_string();
    if let Some((format, _)) = BUILTIN_IMAGE_TYPES
        .into_iter()
        .find(|(_, builtin)| identifier == *builtin)
    {
        return Some(format);
    }
    if let Some(encoded) = identifier.strip_prefix(PRIVATE_IMAGE_TYPE_PREFIX) {
        if !encoded.len().is_multiple_of(2) {
            return None;
        }
        let mime = (0..encoded.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(encoded.get(index..index + 2)?, 16).ok())
            .collect::<Option<Vec<_>>>()?;
        return ImageFormat::from_mime_type(std::str::from_utf8(&mime).ok()?);
    }
    let kind = UTType::typeWithIdentifier(kind)?;
    let mime = kind.preferredMIMEType()?.to_string();
    ImageFormat::from_mime_type(&mime)
}

/// Maps a GPUI [`ImageFormat`] to an Apple pasteboard Uniform Type Identifier.
pub fn pasteboard_type_for_image(format: &ImageFormat) -> Retained<NSString> {
    if let Some((_, identifier)) = BUILTIN_IMAGE_TYPES
        .into_iter()
        .find(|(builtin, _)| format == builtin)
    {
        return NSString::from_str(identifier);
    }
    let mime = format.mime_type();
    if let Some(kind) = UTType::typeWithMIMEType(&NSString::from_str(mime))
        && !kind.isDynamic()
    {
        let identifier = kind.identifier();
        if image_format_for_type(&identifier).as_ref() == Some(format) {
            return identifier;
        }
    }
    let mut identifier = String::from(PRIVATE_IMAGE_TYPE_PREFIX);
    for byte in mime.bytes() {
        write!(&mut identifier, "{byte:02x}").expect("writing to a String cannot fail");
    }
    NSString::from_str(&identifier)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_metadata_checks_hash_before_reading_payload() {
        let text = "hello\nмир 🦀";
        let valid_hash = ClipboardString::text_hash(text).to_be_bytes().to_vec();

        assert_eq!(
            verify_metadata(
                text,
                || Some(valid_hash.clone()),
                || Some(b"{\"bold\":true}".to_vec()),
            ),
            Some("{\"bold\":true}".to_owned())
        );

        assert_eq!(
            verify_metadata(
                text,
                || Some(
                    ClipboardString::text_hash("different")
                        .to_be_bytes()
                        .to_vec()
                ),
                || panic!("mismatched hash must not read metadata"),
            ),
            None
        );

        for bad_hash in [
            None,
            Some(Vec::new()),
            Some(valid_hash[..7].to_vec()),
            Some([valid_hash.as_slice(), &[0]].concat()),
        ] {
            assert_eq!(
                verify_metadata(
                    text,
                    || bad_hash,
                    || panic!("invalid hash length must not read metadata"),
                ),
                None
            );
        }

        assert_eq!(
            verify_metadata(text, || Some(valid_hash.clone()), || Some(vec![0xff])),
            None
        );
        assert_eq!(verify_metadata(text, || Some(valid_hash), || None), None);
    }

    #[test]
    fn builtin_registered_and_private_image_types_round_trip() {
        for (format, expected_uti) in BUILTIN_IMAGE_TYPES {
            let uti = pasteboard_type_for_image(&format);
            assert_eq!(uti.to_string(), expected_uti);
            assert_eq!(image_format_for_type(&uti), Some(format));
        }

        let heic = ImageFormat::from_mime_type("image/heic").unwrap();
        let heic_uti = pasteboard_type_for_image(&heic);
        assert_eq!(heic_uti.to_string(), "public.heic");
        assert_eq!(image_format_for_type(&heic_uti), Some(heic));

        let custom = ImageFormat::from_mime_type("image/x-gpui-test-raster+binary").unwrap();
        let custom_uti = pasteboard_type_for_image(&custom);
        assert!(
            custom_uti
                .to_string()
                .starts_with(PRIVATE_IMAGE_TYPE_PREFIX)
        );
        assert_eq!(image_format_for_type(&custom_uti), Some(custom));
    }

    #[test]
    fn malformed_private_and_non_image_types_return_none() {
        for invalid in [
            "public.utf8-plain-text",
            "dev.gpui.image.123",
            "dev.gpui.image.zzzz",
            "dev.gpui.image.ff",
            "dev.gpui.image.746578742f706c61696e",
        ] {
            assert_eq!(
                image_format_for_type(&NSString::from_str(invalid)),
                None,
                "{invalid}"
            );
        }
    }
}
