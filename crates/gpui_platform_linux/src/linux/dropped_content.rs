//! Images and text that another application drags over a window.
use gpui::{ClipboardEntry, ExternalContent, ExternalContentKinds, Image, ImageFormat};

use super::platform::is_utf8_plain_text;

const OCTET_STREAM: &str = "application/octet-stream";
/// The X11 name of a file that a source offers without having it on disk. The name of the file is
/// in a property of the source window.
#[cfg(feature = "x11")]
pub(super) const DIRECT_SAVE: &str = "XdndDirectSave0";

/// How to understand the bytes of an offered type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ContentFormat {
    Image(ImageFormat),
    Text,
    Latin1Text,
}

impl ContentFormat {
    /// What a source sent, unless it is empty.
    pub(super) fn entry(self, bytes: Vec<u8>) -> Option<ClipboardEntry> {
        if bytes.is_empty() {
            return None;
        }
        let text = match self {
            Self::Image(format) => return Some(Image::from_bytes(format, bytes).into()),
            Self::Text => match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
            },
            Self::Latin1Text => bytes.into_iter().map(char::from).collect(),
        };
        ExternalContent::text_entry(&text)
    }
}

/// The kinds of the chosen types.
pub(super) fn content_kinds<T>(content: &[(T, ContentFormat)]) -> ExternalContentKinds {
    let is_image = |(_, format): &(T, ContentFormat)| matches!(format, ContentFormat::Image(_));
    ExternalContentKinds {
        image: content.iter().any(is_image),
        text: !content.iter().all(is_image),
    }
}

/// Chooses what to read after a drop, at most one image and then one text, with the same preferences
/// as for a paste. Returns the indices of the types. `file_name` belongs to a file that is offered as
/// `application/octet-stream`, if the type has no name of its own.
pub(super) fn choose_content(
    types: &[impl AsRef<str>],
    file_name: Option<&str>,
    accepted: ExternalContentKinds,
) -> Vec<(usize, ContentFormat)> {
    let image = || {
        let of_mime_type = types
            .iter()
            .enumerate()
            .filter_map(|(index, name)| Some((index, ImageFormat::from_mime_type(name.as_ref())?)));
        let of_mime_type = ExternalContent::preferred_image(of_mime_type);
        // Chromium offers the image of a web page as a file.
        of_mime_type.or_else(|| {
            types.iter().enumerate().find_map(|(index, name)| {
                let name = name.as_ref().strip_prefix(OCTET_STREAM)?;
                let file_name = match name.strip_prefix(";name=") {
                    Some(name) => Some(name.trim_matches('"')),
                    None if name.is_empty() => file_name,
                    None => None,
                };
                let (_, extension) = file_name?.rsplit_once('.')?;
                Some((index, ImageFormat::from_extension(extension)?))
            })
        })
    };
    let text = || {
        let find = |is_wanted: &dyn Fn(&str) -> bool| {
            types
                .iter()
                .position(|name| is_wanted(name.as_ref().trim()))
        };
        let utf8 = find(&|name| name == "text/plain;charset=utf-8" || name == "UTF8_STRING")
            .or_else(|| find(&is_utf8_plain_text))
            .or_else(|| find(&|name| name.eq_ignore_ascii_case("text/plain")));
        let latin1 = || find(&|name| name == "STRING").map(|at| (at, ContentFormat::Latin1Text));
        utf8.map(|at| (at, ContentFormat::Text)).or_else(latin1)
    };
    let image = accepted.image.then(image).flatten();
    let image = image.map(|(index, format)| (index, ContentFormat::Image(format)));
    let text = accepted.text.then(text).flatten();
    image.into_iter().chain(text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: ExternalContentKinds = ExternalContentKinds {
        image: true,
        text: true,
    };

    fn image(format: ImageFormat) -> ContentFormat {
        ContentFormat::Image(format)
    }

    #[test]
    fn an_image_comes_before_its_text_and_other_types_are_left_alone() {
        let firefox = [
            "text/x-moz-url",
            "text/html",
            "text/plain",
            "image/jpeg",
            "image/png",
            "text/plain;charset=utf-8",
        ];
        let expected = [(4, image(ImageFormat::PNG)), (5, ContentFormat::Text)];
        assert_eq!(choose_content(&firefox, None, ALL), expected);
        for (kinds, expected) in [
            ((true, false), &expected[..1]),
            ((false, true), &expected[1..]),
            ((false, false), &[]),
        ] {
            let (image, text) = kinds;
            let accepted = ExternalContentKinds { image, text };
            let chosen = choose_content(&firefox, None, accepted);
            assert_eq!(chosen, expected);
            assert_eq!(content_kinds(&chosen), accepted);
        }
        let other = ["text/uri-list", "text/html", "application/octet-stream"];
        assert_eq!(choose_content(&other, None, ALL), []);
    }

    #[test]
    fn an_offered_file_is_an_image_if_its_name_says_so() {
        let wayland = [r#"application/octet-stream;name="a cat.JPG""#, "text/html"];
        let expected = [(0, image(ImageFormat::JPEG))];
        assert_eq!(choose_content(&wayland, None, ALL), expected);
        let x11 = ["XdndDirectSave0", OCTET_STREAM];
        let expected = [(1, image(ImageFormat::WEBP))];
        assert_eq!(choose_content(&x11, Some("cat.webp"), ALL), expected);
        for name in ["setup.exe", "png", ""] {
            assert_eq!(choose_content(&x11, Some(name), ALL), [], "{name}");
        }
    }

    #[test]
    fn text_is_decoded_as_its_type_says() {
        let text = |types: &[&str], bytes: &[u8]| {
            let [(_, format)] = choose_content(types, None, ALL).try_into().unwrap();
            format.entry(bytes.to_vec())
        };
        let entry = |text: &str| Some(ClipboardEntry::from(text.to_owned()));
        assert_eq!(text(&["STRING"], b"\xe9"), entry("é"));
        assert_eq!(text(&["STRING", "UTF8_STRING"], "é".as_bytes()), entry("é"));
        assert_eq!(text(&["text/plain"], b"a\r\nb\0"), entry("a\nb"));
        assert_eq!(text(&["text/plain"], b"a\xff"), entry("a\u{fffd}"));
        assert_eq!(text(&["text/plain"], b""), None);
        assert_eq!(text(&["text/plain"], b"\0"), None);
    }
}
