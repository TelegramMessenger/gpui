use crate::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString, Image, ImageFormat,
};

/// Replaces CRLF (`\r\n`) line endings with LF (`\n`), preserving lone `\r`.
pub fn normalize_clipboard_line_endings(text: String) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

/// Strips at most one leading UTF-8 BOM (`\u{feff}`) and turns CRLF into LF.
pub fn normalize_clipboard_text(mut text: String) -> String {
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    normalize_clipboard_line_endings(text)
}

/// Builds a [`ClipboardString`] from native text, matching metadata before normalizing external plain text.
pub fn clipboard_string_from_native(
    text: String,
    read_metadata: impl FnOnce(&str) -> Option<String>,
) -> ClipboardString {
    let metadata = read_metadata(&text);
    let text = if metadata.is_none() {
        normalize_clipboard_text(text)
    } else {
        text
    };
    ClipboardString { text, metadata }
}

/// Joins all string entries of `item` into one [`ClipboardString`], dropping fragment metadata if multiple.
pub fn joined_clipboard_string(item: &ClipboardItem) -> Option<ClipboardString> {
    let mut combined: Option<ClipboardString> = None;
    for entry in item.entries() {
        if let ClipboardEntry::String(string) = entry {
            if let Some(combined) = &mut combined {
                combined.text.push_str(&string.text);
                combined.metadata = None;
            } else {
                combined = Some(string.clone());
            }
        }
    }
    combined
}

/// Returns the first image entry of `item`, if any.
pub fn first_clipboard_image(item: &ClipboardItem) -> Option<&Image> {
    item.entries().iter().find_map(|entry| match entry {
        ClipboardEntry::Image(image) => Some(image),
        ClipboardEntry::String(_) | ClipboardEntry::ExternalPaths(_) => None,
    })
}

/// Returns non-empty text, otherwise falls back to an image and then any remaining text.
pub fn clipboard_text_or_image(
    text: Option<ClipboardEntry>,
    read_image: impl FnOnce() -> Option<Image>,
) -> Option<ClipboardItem> {
    if matches!(&text, Some(ClipboardEntry::String(string)) if !string.text.is_empty()) {
        return text.map(ClipboardItem::from);
    }
    read_image()
        .map(ClipboardItem::from)
        .or_else(|| text.map(ClipboardItem::from))
}

/// Selects the highest-preference image candidate with non-empty bytes, preserving tie order.
pub fn read_preferred_clipboard_image<T>(
    candidates: impl IntoIterator<Item = (ImageFormat, T)>,
    preferences: &ClipboardImagePreferences,
    mut read_bytes: impl FnMut(T) -> Option<Vec<u8>>,
) -> Option<Image> {
    let mut candidates: Vec<_> = candidates.into_iter().collect();
    candidates.sort_by_key(|(format, _)| preferences.rank(format));
    candidates.into_iter().find_map(|(format, candidate)| {
        let bytes = read_bytes(candidate).filter(|bytes| !bytes.is_empty())?;
        Some(Image::from_bytes(format, bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_clipboard_line_endings_converts_crlf_and_keeps_lone_cr() {
        for (input, expected) in [
            ("", ""),
            ("plain\nline", "plain\nline"),
            (
                "first\r\nsecond\nthird\rfourth\r\n",
                "first\nsecond\nthird\rfourth\n",
            ),
            ("привет\r\n\r\nмир", "привет\n\nмир"),
            ("\r\r\n\r", "\r\n\r"),
        ] {
            assert_eq!(
                normalize_clipboard_line_endings(input.to_owned()),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn normalize_clipboard_text_strips_single_leading_bom_and_normalizes_crlf() {
        for (input, expected) in [
            ("", ""),
            ("\u{feff}", ""),
            ("\u{feff}https://t.me/telegram", "https://t.me/telegram"),
            ("\u{feff}\u{feff}ёж", "\u{feff}ёж"),
            ("a\u{feff}b", "a\u{feff}b"),
            ("\u{feff}first\r\nsecond\r\n", "first\nsecond\n"),
            ("\u{feff}\r\n\u{feff}line", "\n\u{feff}line"),
        ] {
            assert_eq!(
                normalize_clipboard_text(input.to_owned()),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn clipboard_string_from_native_preserves_raw_text_when_metadata_matches() {
        let raw = "\u{feff}a\r\nb";
        let with_metadata = clipboard_string_from_native(raw.to_owned(), |seen| {
            assert_eq!(seen, raw);
            Some("{\"offset\":1}".to_owned())
        });
        assert_eq!(
            with_metadata,
            ClipboardString {
                text: raw.to_owned(),
                metadata: Some("{\"offset\":1}".to_owned()),
            }
        );

        let without_metadata = clipboard_string_from_native(raw.to_owned(), |seen| {
            assert_eq!(seen, raw);
            None
        });
        assert_eq!(without_metadata, ClipboardString::new("a\nb".to_owned()));
    }

    #[test]
    fn joined_clipboard_string_keeps_single_metadata_and_drops_fragment_metadata() {
        assert_eq!(
            joined_clipboard_string(&ClipboardItem { entries: vec![] }),
            None
        );

        let image = Image::from_bytes(ImageFormat::PNG, vec![1]);
        assert_eq!(
            joined_clipboard_string(&ClipboardItem::new_image(&image)),
            None
        );

        let empty = ClipboardItem::new_string(String::new());
        assert_eq!(
            joined_clipboard_string(&empty),
            Some(ClipboardString::new(String::new()))
        );

        let single = ClipboardItem {
            entries: vec![
                ClipboardEntry::Image(image),
                ClipboardEntry::String(ClipboardString {
                    text: "solo".to_owned(),
                    metadata: Some("meta".to_owned()),
                }),
            ],
        };
        assert_eq!(
            joined_clipboard_string(&single),
            Some(ClipboardString {
                text: "solo".to_owned(),
                metadata: Some("meta".to_owned()),
            })
        );

        for marked in 0..3 {
            let entries = ["☕ ", "hello", "!"]
                .into_iter()
                .enumerate()
                .map(|(index, part)| {
                    let mut string = ClipboardString::new(part.to_owned());
                    if index == marked {
                        string = string.with_json_metadata(vec![0, part.len()]);
                    }
                    ClipboardEntry::String(string)
                })
                .collect();
            assert_eq!(
                joined_clipboard_string(&ClipboardItem { entries }),
                Some(ClipboardString::new("☕ hello!".to_owned())),
                "marked fragment {marked}"
            );
        }
    }

    #[test]
    fn first_clipboard_image_returns_first_image_entry() {
        let first = Image::from_bytes(ImageFormat::PNG, vec![1]);
        let second = Image::from_bytes(ImageFormat::JPEG, vec![2]);
        assert_eq!(
            first_clipboard_image(&ClipboardItem::new_string("hi".to_owned())),
            None
        );

        let mixed = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new("caption".to_owned())),
                ClipboardEntry::Image(first.clone()),
                ClipboardEntry::Image(second),
            ],
        };
        assert_eq!(first_clipboard_image(&mixed), Some(&first));
    }

    #[test]
    fn clipboard_text_or_image_prefers_non_empty_text_and_yields_empty_text_to_image() {
        let image = Image::from_bytes(ImageFormat::PNG, vec![9]);

        let text = ClipboardEntry::from("hello".to_owned());
        let resolved = clipboard_text_or_image(Some(text.clone()), || {
            panic!("non-empty text must not read an image");
        });
        assert_eq!(resolved, Some(ClipboardItem::from(text)));

        let empty = ClipboardEntry::from(String::new());
        assert_eq!(
            clipboard_text_or_image(Some(empty.clone()), || Some(image.clone())),
            Some(image.clone().into())
        );
        assert_eq!(
            clipboard_text_or_image(Some(empty.clone()), || None),
            Some(ClipboardItem::from(empty))
        );
        assert_eq!(
            clipboard_text_or_image(None, || Some(image.clone())),
            Some(image.into())
        );
        assert_eq!(clipboard_text_or_image(None, || None), None);
    }

    #[test]
    fn read_preferred_clipboard_image_ranks_skips_empty_and_keeps_tie_order() {
        let custom_a = ImageFormat::from_mime_type("image/x-alpha").unwrap();
        let custom_b = ImageFormat::from_mime_type("image/x-beta").unwrap();
        let preferences = ClipboardImagePreferences::new(&[ImageFormat::TIFF]);

        let mut probed = Vec::new();
        let image = read_preferred_clipboard_image(
            [
                (custom_a.clone(), "alpha"),
                (ImageFormat::JPEG, "jpeg"),
                (ImageFormat::TIFF, "tiff-empty"),
                (ImageFormat::PNG, "png-none"),
                (custom_b.clone(), "beta"),
            ],
            &preferences,
            |key| {
                probed.push(key);
                match key {
                    "tiff-empty" => Some(Vec::new()),
                    "png-none" => None,
                    "jpeg" => Some(vec![7, 8]),
                    _ => Some(vec![1]),
                }
            },
        )
        .expect("should fall back to first non-empty candidate");
        assert_eq!(probed, ["tiff-empty", "png-none", "jpeg"]);
        assert_eq!(image.format, ImageFormat::JPEG);
        assert_eq!(image.bytes, [7, 8]);

        let mut tie_probed = Vec::new();
        let tie = read_preferred_clipboard_image(
            [(custom_b.clone(), "beta"), (custom_a, "alpha")],
            &preferences,
            |key| {
                tie_probed.push(key);
                Some(vec![42])
            },
        )
        .unwrap();
        assert_eq!(tie_probed, ["beta"]);
        assert_eq!(tie.format, custom_b);
        assert_eq!(tie.bytes, [42]);

        assert_eq!(
            read_preferred_clipboard_image([(ImageFormat::PNG, "empty")], &preferences, |_| Some(
                Vec::new()
            )),
            None
        );
    }
}
