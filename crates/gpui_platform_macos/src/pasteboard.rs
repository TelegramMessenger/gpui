use std::fmt::Write as _;
use std::path::PathBuf;

use objc2::{class, msg_send, rc::Retained};
#[expect(
    deprecated,
    reason = "Preserve the existing file-copy pasteboard format"
)]
use objc2_app_kit::NSFilenamesPboardType;
use objc2_app_kit::{NSPasteboard, NSPasteboardNameFind, NSPasteboardTypeString};
use objc2_foundation::{NSArray, NSData, NSString, NSUTF8StringEncoding};
use objc2_uniform_type_identifiers::UTType;
use smallvec::SmallVec;

use gpui::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString, ExternalContent,
    ExternalContentKinds, ExternalPaths, Image, ImageFormat,
};

const BUILTIN_IMAGE_TYPES: [(ImageFormat, &str); 9] = [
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

const PRIVATE_IMAGE_TYPE_PREFIX: &str = "dev.gpui.image.";
const TEXT_TYPE: &str = "public.utf8-plain-text";

/// The types of the images and texts that other applications can drag over a window.
pub(crate) fn dragged_content_types(accepted: ExternalContentKinds) -> Vec<Retained<NSString>> {
    let images = accepted.image.then_some(BUILTIN_IMAGE_TYPES);
    let images = images.into_iter().flatten().map(|(_, kind)| kind);
    let text = accepted.text.then_some(TEXT_TYPE);
    images.chain(text).map(NSString::from_str).collect()
}

pub(crate) struct Pasteboard {
    inner: Retained<NSPasteboard>,
    text_hash_type: Retained<NSString>,
    metadata_type: Retained<NSString>,
}

impl Pasteboard {
    pub(crate) fn general() -> Option<Self> {
        let pasteboard: Option<Retained<NSPasteboard>> =
            unsafe { msg_send![class!(NSPasteboard), generalPasteboard] };
        pasteboard.map(Self::new)
    }

    pub(crate) fn find() -> Option<Self> {
        let pasteboard: Option<Retained<NSPasteboard>> =
            unsafe { msg_send![class!(NSPasteboard), pasteboardWithName: NSPasteboardNameFind] };
        pasteboard.map(Self::new)
    }

    pub(crate) fn new(inner: Retained<NSPasteboard>) -> Self {
        // These constructors return autoreleased objects, but a Pasteboard can
        // outlive the autorelease pool in which it was created.
        Self {
            inner,
            text_hash_type: NSString::from_str("dev.gpui.text-hash"),
            metadata_type: NSString::from_str("dev.gpui.metadata"),
        }
    }

    pub(crate) fn read(
        &self,
        image_preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        // SAFETY: The property list and its elements are checked before using their typed APIs.
        unsafe {
            // Check for file paths first
            #[expect(
                deprecated,
                reason = "Preserve the existing file-copy pasteboard format"
            )]
            let filenames = self.inner.propertyListForType(NSFilenamesPboardType);
            if let Some(filenames) = filenames
                .as_ref()
                .and_then(|filenames| filenames.downcast_ref::<NSArray>())
            {
                let mut paths = SmallVec::new();
                for file in filenames {
                    if let Some(file) = file.downcast_ref::<NSString>()
                        && let Some(data) = file.dataUsingEncoding(NSUTF8StringEncoding)
                        && let Ok(path) = String::from_utf8(data.to_vec())
                        && valid_filename(&path)
                    {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(urls) = self
                    .inner
                    .readObjectsForClasses_options(&NSArray::from_slice(&[class!(NSURL)]), None)
                {
                    let files = urls
                        .iter()
                        .filter_map(|value| {
                            value
                                .downcast::<objc2_foundation::NSURL>()
                                .ok()
                                .filter(|url| url.isFileURL())
                        })
                        .collect::<Vec<_>>();
                    if files.iter().any(|url| !is_local_file(url)) {
                        paths = files
                            .iter()
                            .filter(|url| is_local_file(url))
                            .filter_map(|url| url.to_file_path())
                            .collect();
                    }
                }
                if !paths.is_empty() {
                    let mut entries = vec![ClipboardEntry::ExternalPaths(ExternalPaths(paths))];

                    // Also include the string representation so text editors can
                    // paste the path as text.
                    if let Some(string_item) = self.read_string_from_pasteboard() {
                        entries.push(string_item);
                    }

                    return Some(ClipboardItem { entries });
                }
            }
        }

        // Next, check for a plain string. An empty one gives way to an image.
        let text = self.read_string_from_pasteboard();
        if !matches!(&text, Some(ClipboardEntry::String(text)) if !text.text.is_empty())
            && let Some(image) = self.read_image(image_preferences)
        {
            return Some(image.into());
        }
        text.map(|text| ClipboardItem {
            entries: vec![text],
        })
    }

    fn read_image(&self, preferences: &ClipboardImagePreferences) -> Option<Image> {
        let types = self.inner.types()?;
        let mut candidates = types
            .iter()
            .filter_map(|kind| Some((image_format_for_type(&kind)?, kind)))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(format, _kind)| preferences.rank(format));
        candidates.into_iter().find_map(|(format, kind)| {
            let bytes = self
                .data_for_type(&kind)
                .filter(|bytes| !bytes.is_empty())?;
            Some(Image::from_bytes(format, bytes))
        })
    }

    /// The kinds of dragged content that a window accepts.
    pub(crate) fn offered_content(&self, accepted: ExternalContentKinds) -> ExternalContentKinds {
        let text_type = NSString::from_str(TEXT_TYPE);
        let has_text = || {
            let types = self.inner.types();
            types.is_some_and(|types| types.containsObject(&text_type))
        };
        ExternalContentKinds {
            image: accepted.image && self.dragged_image().is_some(),
            text: accepted.text && has_text(),
        }
    }

    fn dragged_image(&self) -> Option<(Retained<NSString>, ImageFormat)> {
        let types = self.inner.types()?;
        ExternalContent::preferred_image(types.iter().filter_map(|kind| {
            let format = image_format_for_type(&kind)?;
            Some((kind, format))
        }))
    }

    /// Reads dropped content: at most one image and then one text.
    pub(crate) fn read_content(&self, kinds: ExternalContentKinds) -> Option<ClipboardItem> {
        let read = |kind: &NSString| {
            let data = self.inner.dataForType(kind)?;
            let is_usable = (1..=ExternalContent::MAX_BYTES).contains(&data.length());
            is_usable.then(|| data.to_vec())
        };
        let image = kinds.image.then(|| self.dragged_image()).flatten();
        let image = image.and_then(|(kind, format)| {
            let image = Image::from_bytes(format, read(&kind)?);
            Some(ClipboardEntry::from(image))
        });
        let text = kinds.text.then(|| read(&NSString::from_str(TEXT_TYPE)));
        let text = text
            .flatten()
            .and_then(|text| ExternalContent::text_entry(&String::from_utf8_lossy(&text)));
        let entries: Vec<_> = image.into_iter().chain(text).collect();
        (!entries.is_empty()).then_some(ClipboardItem { entries })
    }

    fn read_links(&self, pasteboard_types: &NSArray<NSString>) -> Option<ClipboardEntry> {
        let url_type = NSString::from_str("public.url");
        if !pasteboard_types.containsObject(&url_type)
            || pasteboard_types
                .iter()
                .any(|kind| image_format_for_type(&kind).is_some())
        {
            return None;
        }

        let links = self
            .inner
            .pasteboardItems()?
            .iter()
            .filter_map(|item| {
                let value = item.stringForType(&url_type)?;
                let link = value.to_string();
                if link.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    return None;
                }
                let url = objc2_foundation::NSURL::URLWithString(&value)?;
                let scheme = url.scheme()?.to_string();
                (matches!(
                    scheme.to_ascii_lowercase().as_str(),
                    "http" | "https" | "tg"
                ) && !url.host()?.is_empty())
                .then_some(link)
            })
            .collect::<Vec<_>>();
        (!links.is_empty()).then(|| {
            ClipboardEntry::String(ClipboardString {
                text: links.join("\n"),
                metadata: None,
            })
        })
    }

    fn read_string_from_pasteboard(&self) -> Option<ClipboardEntry> {
        let pasteboard_types = self.inner.types()?;
        let string_type = NSString::from_str(TEXT_TYPE);

        if !pasteboard_types.containsObject(&string_type) {
            return self.read_links(&pasteboard_types);
        }

        let text_bytes = self.data_for_type(&string_type)?;

        let text = if text_bytes.is_ascii() {
            String::from_utf8(text_bytes).expect("ASCII is valid UTF-8")
        } else {
            String::from_utf8_lossy_owned(text_bytes)
        };
        let metadata = self
            .data_for_type(&self.text_hash_type)
            .and_then(|hash_bytes| {
                let hash_bytes = hash_bytes.as_slice().try_into().ok()?;
                let hash = u64::from_be_bytes(hash_bytes);
                let metadata = self.data_for_type(&self.metadata_type)?;

                if hash == ClipboardString::text_hash(&text) {
                    String::from_utf8(metadata).ok()
                } else {
                    None
                }
            });

        let mut text = text;
        // The metadata can describe places in the text, so the app gets its own text unchanged.
        if metadata.is_none() {
            if text.starts_with('\u{feff}') {
                text.remove(0);
            }
            if text.contains("\r\n") {
                text = text.replace("\r\n", "\n");
            }
        }
        Some(ClipboardEntry::String(ClipboardString { text, metadata }))
    }

    fn data_for_type(&self, kind: &NSString) -> Option<Vec<u8>> {
        self.inner.dataForType(kind).map(|data| data.to_vec())
    }

    pub(crate) fn write(&self, item: ClipboardItem) {
        let mut filenames = Vec::new();
        let mut text: Option<ClipboardString> = None;
        let mut image = None;
        for entry in item.entries {
            match entry {
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths() {
                        // Never replace the clipboard with a partial list or a different filename.
                        let Some(path) = path.to_str().filter(|path| valid_filename(path)) else {
                            return;
                        };
                        // Other applications have another current directory.
                        let Ok(path) = std::path::absolute(path) else {
                            return;
                        };
                        filenames.push(NSString::from_str(&path.to_string_lossy()));
                    }
                }
                ClipboardEntry::String(string) => {
                    if let Some(combined) = &mut text {
                        combined.text.push_str(&string.text);
                        combined.metadata = None;
                    } else {
                        text = Some(string);
                    }
                }
                // Images are only supported as standalone clipboard items.
                ClipboardEntry::Image(entry) => {
                    image.get_or_insert(entry);
                }
            }
        }

        if filenames.is_empty()
            && text.is_none()
            && let Some(image) = image
        {
            self.write_image(&image);
            return;
        }

        self.inner.clearContents();
        if !filenames.is_empty() {
            self.write_files(&filenames);
        }
        if let Some(text) = text {
            self.write_plaintext(&text);
        }
    }

    fn write_files(&self, filenames: &[Retained<NSString>]) {
        let paths_array = NSArray::from_retained_slice(filenames);
        #[expect(
            deprecated,
            reason = "Preserve the existing file-copy pasteboard format"
        )]
        // SAFETY: AppKit provides a process-lifetime type constant, and the
        // retained array contains only strings, which are valid property list values.
        unsafe {
            self.inner
                .setPropertyList_forType(&paths_array, NSFilenamesPboardType);
        }
    }

    fn write_plaintext(&self, string: &ClipboardString) {
        // SAFETY: NSPasteboardTypeString is an immutable AppKit constant.
        unsafe {
            let text_bytes = NSData::with_bytes(string.text.as_bytes());
            self.inner
                .setData_forType(Some(&text_bytes), NSPasteboardTypeString);

            if let Some(metadata) = string.metadata.as_ref() {
                let hash_bytes = ClipboardString::text_hash(&string.text).to_be_bytes();
                let hash_bytes = NSData::with_bytes(&hash_bytes);
                self.inner
                    .setData_forType(Some(&hash_bytes), &self.text_hash_type);

                let metadata_bytes = NSData::with_bytes(metadata.as_bytes());
                self.inner
                    .setData_forType(Some(&metadata_bytes), &self.metadata_type);
            }
        }
    }

    fn write_image(&self, image: &Image) {
        self.inner.clearContents();

        let bytes = NSData::with_bytes(&image.bytes);
        let kind = pasteboard_type_for_image(&image.format);

        self.inner.setData_forType(Some(&bytes), &kind);
    }
}

fn valid_filename(path: &str) -> bool {
    !path.is_empty() && !path.contains('\0')
}

fn image_format_for_type(kind: &NSString) -> Option<ImageFormat> {
    let identifier = kind.to_string();
    for (format, builtin_identifier) in BUILTIN_IMAGE_TYPES {
        if identifier == builtin_identifier {
            return Some(format);
        }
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

fn is_local_file(url: &objc2_foundation::NSURL) -> bool {
    url.host()
        .is_none_or(|host| host.is_empty() || host.to_string().eq_ignore_ascii_case("localhost"))
}

fn pasteboard_type_for_image(format: &ImageFormat) -> Retained<NSString> {
    for (builtin_format, identifier) in BUILTIN_IMAGE_TYPES {
        if format == &builtin_format {
            return NSString::from_str(identifier);
        }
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
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSPasteboardTypePNG;
    use uuid::Uuid;

    use super::*;

    /// An isolated AppKit pasteboard. Never falls back to the general pasteboard.
    struct TestPasteboard(Pasteboard);

    impl TestPasteboard {
        fn unique() -> Self {
            // `pasteboardWithUniqueName` derives the name from `mach_absolute_time` alone, so
            // tests running in parallel processes can end up sharing a pasteboard.
            let name = NSString::from_str(&format!("dev.gpui.test.{}", Uuid::new_v4()));
            // SAFETY: This class method takes a string and returns an autoreleased pasteboard.
            let board: Option<Retained<NSPasteboard>> =
                unsafe { msg_send![class!(NSPasteboard), pasteboardWithName: &*name] };
            Self(Pasteboard::new(
                board.expect("private pasteboard unavailable"),
            ))
        }

        fn read(&self) -> Option<ClipboardItem> {
            self.0.read(&ClipboardImagePreferences::default())
        }

        fn write(&self, item: ClipboardItem) {
            self.0.write(item);
        }
    }

    impl Drop for TestPasteboard {
        fn drop(&mut self) {
            // SAFETY: Only this fixture owns the unique pasteboard and won't use it again.
            let _: () = unsafe { msg_send![&*self.0.inner, releaseGlobally] };
        }
    }

    #[test]
    fn dragged_content_is_what_the_window_accepts() {
        let kinds = |image, text| ExternalContentKinds { image, text };
        let types = |accepted| {
            let types = dragged_content_types(accepted);
            types
                .iter()
                .map(|kind| kind.to_string())
                .collect::<Vec<_>>()
        };
        assert!(types(kinds(false, false)).is_empty());
        assert_eq!(types(kinds(false, true)), [TEXT_TYPE]);
        let images = types(kinds(true, false));
        for kind in ["public.png", "public.tiff", "public.jpeg"] {
            assert!(images.iter().any(|image| image == kind));
        }

        let drag = TestPasteboard::unique();
        let offer = |offered: &[(&str, &[u8])]| {
            drag.0.inner.clearContents();
            for (kind, bytes) in offered {
                let bytes = NSData::with_bytes(bytes);
                let kind = NSString::from_str(kind);
                assert!(drag.0.inner.setData_forType(Some(&bytes), &kind));
            }
        };
        let read = |accepted| {
            let offered = drag.0.offered_content(accepted);
            (offered, drag.0.read_content(offered))
        };
        let item = |entries: &[ClipboardEntry]| {
            let entries = entries.to_vec();
            Some(ClipboardItem { entries })
        };
        let image = |format, bytes: &[u8]| Image::from_bytes(format, bytes.to_vec()).into();
        let text = ClipboardEntry::from("a\ncat".to_owned());

        offer(&[
            ("public.html", b"<img>"),
            (TEXT_TYPE, b"a\r\ncat"),
            ("public.tiff", b"tiff"),
            ("public.png", b"png"),
        ]);
        let png: ClipboardEntry = image(ImageFormat::PNG, b"png");
        assert_eq!(
            read(kinds(true, true)),
            (kinds(true, true), item(&[png.clone(), text.clone()]))
        );
        assert_eq!(read(kinds(true, false)), (kinds(true, false), item(&[png])));
        assert_eq!(
            read(kinds(false, true)),
            (kinds(false, true), item(std::slice::from_ref(&text)))
        );
        assert_eq!(read(kinds(false, false)), (kinds(false, false), None));

        offer(&[("public.jpeg", b"jpeg")]);
        let jpeg = image(ImageFormat::JPEG, b"jpeg");
        assert_eq!(read(kinds(true, true)), (kinds(true, false), item(&[jpeg])));

        // An image above the limit leaves the text.
        let too_much = vec![7; ExternalContent::MAX_BYTES + 1];
        offer(&[("public.png", &too_much), (TEXT_TYPE, b"a\ncat")]);
        assert_eq!(read(kinds(true, true)), (kinds(true, true), item(&[text])));

        offer(&[("public.html", b"<img>")]);
        assert_eq!(read(kinds(true, true)), (kinds(false, false), None));
    }

    #[test]
    fn text_and_metadata_are_replaced_together() {
        let clipboard = TestPasteboard::unique();
        let text = "héllo\n世界 🦀";
        for item in [
            ClipboardItem::new_string_with_json_metadata(text.into(), vec![3, 4]),
            // Same text, so a stale metadata hash would still match.
            ClipboardItem::new_string(text.into()),
            ClipboardItem::new_string(String::new()),
            ClipboardItem::new_string("replacement".into()),
        ] {
            clipboard.write(item.clone());
            assert_eq!(clipboard.read(), Some(item));
        }
    }

    #[test]
    fn joined_text_does_not_inherit_one_fragments_metadata() {
        let clipboard = TestPasteboard::unique();
        for marked in 0..3 {
            let entries = ["☕ ", "hello", "!"]
                .into_iter()
                .enumerate()
                .map(|(index, text)| {
                    let mut part = ClipboardString::new(text.into());
                    if index == marked {
                        part = part.with_json_metadata(vec![0, text.len()]);
                    }
                    ClipboardEntry::String(part)
                })
                .collect();
            clipboard.write(ClipboardItem { entries });
            assert_eq!(
                clipboard.read(),
                Some(ClipboardItem::new_string("☕ hello!".into()))
            );
        }
    }

    #[test]
    fn image_and_text_replace_each_other() {
        let clipboard = TestPasteboard::unique();
        let image = Image::from_bytes(
            ImageFormat::PNG,
            include_bytes!("../../gpui/examples/image/app-icon.png").to_vec(),
        );
        clipboard.write(ClipboardItem::new_string("before".into()));
        clipboard.write(ClipboardItem::new_image(&image));
        let result = clipboard.read().expect("missing clipboard image");
        let [gpui::ClipboardEntry::Image(actual)] = result.entries() else {
            panic!("expected only an image");
        };
        assert_eq!(actual.format, image.format);
        assert_eq!(actual.bytes(), image.bytes());
        let after = ClipboardItem::new_string("after".into());
        clipboard.write(after.clone());
        assert_eq!(clipboard.read(), Some(after));
    }

    #[test]
    fn an_empty_text_gives_way_to_an_image() {
        let clipboard = TestPasteboard::unique();
        let image = Image::from_bytes(ImageFormat::PNG, vec![1]);
        for (text, expected) in [
            ("", ClipboardItem::from(image.clone())),
            ("text", ClipboardItem::new_string("text".into())),
        ] {
            clipboard.write(ClipboardItem::new_string(text.into()));
            clipboard.0.inner.setData_forType(
                Some(&NSData::with_bytes(image.bytes())),
                &pasteboard_type_for_image(&image.format),
            );
            assert_eq!(clipboard.read(), Some(expected), "{text:?}");
        }
    }

    #[test]
    fn several_images_write_the_first() {
        let clipboard = TestPasteboard::unique();
        let first = Image::from_bytes(ImageFormat::PNG, vec![1]);
        let second = Image::from_bytes(ImageFormat::PNG, vec![2]);
        clipboard.write(ClipboardItem {
            entries: vec![
                ClipboardEntry::Image(first.clone()),
                ClipboardEntry::Image(second),
            ],
        });
        assert_eq!(clipboard.read(), Some(first.into()));
    }

    #[test]
    fn paths_keep_order_and_text_representation() {
        let clipboard = TestPasteboard::unique();
        let paths = ["/one file.txt", "/資料/two.txt"];
        let item = ClipboardItem {
            entries: vec![
                gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                    paths.iter().map(std::path::PathBuf::from).collect(),
                )),
                paths.join("\n").into(),
            ],
        };
        clipboard.write(item.clone());
        assert_eq!(clipboard.read(), Some(item));
    }

    #[test]
    fn plain_text_matches_appkit_at_a_utf8_byte_order_mark() {
        let board = TestPasteboard::unique();
        let kind = NSString::from_str("public.utf8-plain-text");
        for text in [
            "\u{feff}https://t.me/telegram",
            "\u{feff}ёж 🦀",
            "a\u{feff}b",
            "\u{feff}\u{feff}x",
        ] {
            board.0.inner.clearContents();
            let bytes = NSData::with_bytes(text.as_bytes());
            assert!(board.0.inner.setData_forType(Some(&bytes), &kind));
            let native = board.0.inner.stringForType(&kind).unwrap().to_string();
            assert_eq!(board.read().unwrap().text(), Some(native));
        }
    }

    #[test]
    fn a_byte_order_mark_does_not_shift_gpui_metadata() {
        let board = TestPasteboard::unique();
        let item = ClipboardItem::new_string_with_json_metadata("\u{feff}two".into(), vec![3, 4]);
        board.write(item.clone());
        assert_eq!(board.read(), Some(item));
    }

    #[test]
    fn relative_paths_are_copied_as_absolute_ones() {
        let clipboard = TestPasteboard::unique();
        let paths = |path: PathBuf| {
            ClipboardItem::from(ClipboardEntry::ExternalPaths(ExternalPaths(
                [path].into_iter().collect(),
            )))
        };
        clipboard.write(paths("notes/two words.txt".into()));
        let directory = std::env::current_dir().unwrap();
        let expected = paths(directory.join("notes/two words.txt"));
        assert_eq!(clipboard.read(), Some(expected));
    }

    #[test]
    fn pasted_text_has_no_windows_line_endings() {
        let clipboard = TestPasteboard::unique();
        for (copied, pasted) in [
            ("first\r\nsecond\r\n", "first\nsecond\n"),
            ("привет\r\n\r\nмир", "привет\n\nмир"),
            ("one\ntwo\rthree", "one\ntwo\rthree"),
        ] {
            clipboard.write(ClipboardItem::new_string(copied.into()));
            let expected = ClipboardItem::new_string(pasted.into());
            assert_eq!(clipboard.read(), Some(expected), "{copied:?}");
        }

        let own = ClipboardItem::new_string_with_json_metadata("a\r\nb".into(), vec![3]);
        clipboard.write(own.clone());
        assert_eq!(clipboard.read(), Some(own));
    }

    #[test]
    fn test_string() {
        let pasteboard = TestPasteboard::unique();
        assert_eq!(pasteboard.read(), None);

        let item = ClipboardItem::new_string("1".to_string());
        pasteboard.write(item.clone());
        assert_eq!(pasteboard.read(), Some(item));

        let item = ClipboardItem {
            entries: vec![ClipboardEntry::String(
                ClipboardString::new("2".to_string()).with_json_metadata(vec![3, 4]),
            )],
        };
        pasteboard.write(item.clone());
        assert_eq!(pasteboard.read(), Some(item));

        let text_from_other_app = "text from other app";
        unsafe {
            let bytes = NSData::with_bytes(text_from_other_app.as_bytes());
            pasteboard
                .0
                .inner
                .setData_forType(Some(&bytes), NSPasteboardTypeString);
        }
        assert_eq!(
            pasteboard.read(),
            Some(ClipboardItem::new_string(text_from_other_app.to_string()))
        );

        for text in ["", "héllo\0世界🦀"] {
            let item = ClipboardItem::new_string(text.to_string());
            pasteboard.write(item.clone());
            assert_eq!(pasteboard.read(), Some(item));
        }
    }

    #[test]
    fn test_custom_types_survive_creation_autorelease_pool() {
        let pasteboard = autoreleasepool(|_| TestPasteboard::unique());

        assert_eq!(
            pasteboard.0.text_hash_type.to_string(),
            "dev.gpui.text-hash"
        );
        assert_eq!(pasteboard.0.metadata_type.to_string(), "dev.gpui.metadata");

        let item = ClipboardItem {
            entries: vec![ClipboardEntry::String(
                ClipboardString::new("retained pasteboard".to_string())
                    .with_json_metadata(vec![1, 2]),
            )],
        };
        autoreleasepool(|_| pasteboard.write(item.clone()));
        assert_eq!(autoreleasepool(|_| pasteboard.read()), Some(item));
    }

    #[test]
    fn copied_links_without_a_plain_text_representation_paste_in_order() {
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::{NSPasteboardItem, NSPasteboardWriting};

        let board = TestPasteboard::unique();
        let kind = NSString::from_str("public.url");
        let links = ["https://t.me/one?a=%20&b=2#part", "tg://resolve?domain=two"];
        let items = links.map(|link| {
            let item = NSPasteboardItem::new();
            assert!(item.setString_forType(&NSString::from_str(link), &kind));
            ProtocolObject::<dyn NSPasteboardWriting>::from_retained(item)
        });
        board.0.inner.clearContents();
        assert!(
            board
                .0
                .inner
                .writeObjects(&NSArray::from_retained_slice(&items))
        );
        assert_eq!(
            board.read().and_then(|item| item.text()),
            Some(links.join("\n"))
        );
    }

    #[test]
    fn copied_links_keep_text_and_image_precedence() {
        let board = TestPasteboard::unique();
        let kind = NSString::from_str("public.url");
        let link = NSString::from_str("https://t.me/example");
        board.0.inner.clearContents();
        assert!(board.0.inner.setString_forType(&link, &kind));
        assert!(board.0.inner.setString_forType(
            &NSString::from_str("caption"),
            &NSString::from_str("public.utf8-plain-text")
        ));
        assert_eq!(
            board.read().and_then(|item| item.text()).as_deref(),
            Some("caption")
        );

        board.0.inner.clearContents();
        assert!(board.0.inner.setString_forType(&link, &kind));
        assert!(board.0.inner.setData_forType(
            Some(&NSData::with_bytes(&[1, 2, 3])),
            &NSString::from_str("public.png")
        ));
        assert!(matches!(
            board.read().unwrap().entries.as_slice(),
            [ClipboardEntry::Image(_)]
        ));

        for invalid in [
            "not a URL",
            "https://",
            "file:///tmp/one",
            "file://server/one",
            "https://t.me/a\nanother",
        ] {
            board.0.inner.clearContents();
            assert!(
                board
                    .0
                    .inner
                    .setString_forType(&NSString::from_str(invalid), &kind)
            );
            assert!(board.read().and_then(|item| item.text()).is_none());
        }
    }

    #[test]
    fn test_read_external_path() {
        let pasteboard = TestPasteboard::unique();

        unsafe {
            simulate_external_file_copy(&pasteboard.0, &["/test.txt"]);
        }

        let item = pasteboard.read().expect("should read clipboard item");

        // Test both ExternalPaths and String entries exist
        assert_eq!(item.entries.len(), 2);

        // Test first entry is ExternalPaths
        match &item.entries[0] {
            ClipboardEntry::ExternalPaths(ep) => {
                assert_eq!(ep.paths(), &[PathBuf::from("/test.txt")]);
            }
            other => panic!("expected ExternalPaths, got {:?}", other),
        }

        // Test second entry is String
        match &item.entries[1] {
            ClipboardEntry::String(s) => {
                assert_eq!(s.text(), "/test.txt");
            }
            other => panic!("expected String, got {:?}", other),
        }
    }

    #[test]
    fn test_read_external_paths_with_spaces() {
        let pasteboard = TestPasteboard::unique();
        let paths = ["/some file with spaces.txt"];

        unsafe {
            simulate_external_file_copy(&pasteboard.0, &paths);
        }

        let item = pasteboard.read().expect("should read clipboard item");

        match &item.entries[0] {
            ClipboardEntry::ExternalPaths(ep) => {
                assert_eq!(ep.paths(), &[PathBuf::from("/some file with spaces.txt")]);
            }
            other => panic!("expected ExternalPaths, got {:?}", other),
        }
    }

    #[test]
    fn copied_files_keep_local_paths_without_reinterpreting_remote_hosts() {
        use objc2::runtime::ProtocolObject;
        use objc2_app_kit::NSPasteboardWriting;

        let board = TestPasteboard::unique();
        for (urls, expected) in [
            (vec!["file://example.org/tmp/photo.png"], vec![]),
            (
                vec![
                    "file:///tmp/one%20photo",
                    "file://example.org/tmp/photo.png",
                    "file://localhost/tmp/two",
                ],
                vec![PathBuf::from("/tmp/one photo"), PathBuf::from("/tmp/two")],
            ),
        ] {
            let items = urls
                .into_iter()
                .map(|url| {
                    let item =
                        objc2_foundation::NSURL::URLWithString(&NSString::from_str(url)).unwrap();
                    ProtocolObject::<dyn NSPasteboardWriting>::from_retained(item)
                })
                .collect::<Vec<_>>();
            board.0.inner.clearContents();
            assert!(
                board
                    .0
                    .inner
                    .writeObjects(&NSArray::from_retained_slice(&items))
            );
            let paths = board
                .read()
                .and_then(|item| {
                    item.entries.into_iter().find_map(|entry| match entry {
                        ClipboardEntry::ExternalPaths(files) => Some(files.paths().to_vec()),
                        _ => None,
                    })
                })
                .unwrap_or_default();
            assert_eq!(paths, expected);
        }
    }

    #[test]
    fn test_read_multiple_external_paths() {
        let pasteboard = TestPasteboard::unique();
        let paths = ["/file.txt", "/image.png"];

        unsafe {
            simulate_external_file_copy(&pasteboard.0, &paths);
        }

        let item = pasteboard.read().expect("should read clipboard item");
        assert_eq!(item.entries.len(), 2);

        // Test both ExternalPaths and String entries exist
        match &item.entries[0] {
            ClipboardEntry::ExternalPaths(ep) => {
                assert_eq!(
                    ep.paths(),
                    &[PathBuf::from("/file.txt"), PathBuf::from("/image.png"),]
                );
            }
            other => panic!("expected ExternalPaths, got {:?}", other),
        }

        match &item.entries[1] {
            ClipboardEntry::String(s) => {
                assert_eq!(s.text(), "/file.txt\n/image.png");
                assert_eq!(s.metadata, None);
            }
            other => panic!("expected String, got {:?}", other),
        }

        pasteboard.0.inner.clearContents();
        pasteboard.write(item.clone());
        assert_eq!(pasteboard.read(), Some(item));
    }

    #[test]
    fn test_write_external_paths() {
        let pasteboard = TestPasteboard::unique();
        let paths = [
            PathBuf::from("/file.txt"),
            PathBuf::from("/some file with spaces.txt"),
            PathBuf::from("/dir/image.png"),
        ];

        let item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                paths.iter().cloned().collect(),
            ))],
        };
        pasteboard.write(item);

        let item = pasteboard.read().expect("should read clipboard item");
        let [ClipboardEntry::ExternalPaths(files), ..] = item.entries.as_slice() else {
            panic!("expected files, got {item:?}");
        };
        assert_eq!(files.paths(), &paths);
    }

    #[test]
    fn copied_files_skip_empty_names_and_keep_valid_paths_in_order() {
        let board = TestPasteboard::unique();
        board.0.write_files(&[
            NSString::from_str("/one file.txt"),
            NSString::from_str(""),
            NSString::from_str("/資料/two.txt"),
        ]);
        let item = board.read().unwrap();
        let [ClipboardEntry::ExternalPaths(files), ..] = item.entries.as_slice() else {
            panic!("expected files, got {item:?}");
        };
        assert_eq!(
            files.paths(),
            &[
                PathBuf::from("/one file.txt"),
                PathBuf::from("/資料/two.txt")
            ]
        );
    }

    #[test]
    fn a_nul_in_a_copied_name_does_not_select_another_file() {
        let board = TestPasteboard::unique();
        board
            .0
            .write_files(&[NSString::from_str("/report.pdf\0.txt")]);
        board
            .0
            .write_plaintext(&ClipboardString::new("other representation".into()));
        assert_eq!(
            board.read(),
            Some(ClipboardItem::new_string("other representation".into()))
        );
    }

    #[test]
    fn an_empty_name_preserves_the_previous_clipboard() {
        let board = TestPasteboard::unique();
        let original = ClipboardItem::new_string("previous contents".into());
        board.write(original.clone());
        board.write(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                [PathBuf::from("/valid"), PathBuf::new()]
                    .into_iter()
                    .collect(),
            ))],
        });
        assert_eq!(board.read(), Some(original));
    }

    #[test]
    fn test_invalid_path_preserves_clipboard() {
        use std::os::unix::ffi::OsStrExt;

        let pasteboard = TestPasteboard::unique();
        let original = ClipboardItem::new_string("previous contents".into());
        pasteboard.write(original.clone());
        let invalid = PathBuf::from(std::ffi::OsStr::from_bytes(b"/file-\xff"));
        pasteboard.write(ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                [PathBuf::from("/valid"), invalid].into_iter().collect(),
            ))],
        });
        assert_eq!(pasteboard.read(), Some(original));
    }

    #[test]
    fn test_read_image() {
        let pasteboard = TestPasteboard::unique();

        // Smallest valid PNG: 1x1 transparent pixel
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x62, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE5, 0x27, 0xDE, 0xFC, 0x00, 0x00,
            0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        // SAFETY: NSPasteboardTypePNG is AppKit's initialized, immutable type constant.
        unsafe {
            let ns_png_type = NSPasteboardTypePNG;
            let types_array = NSArray::from_slice(&[ns_png_type]);
            pasteboard.0.inner.declareTypes_owner(&types_array, None);

            let data = NSData::with_bytes(png_bytes);
            pasteboard.0.inner.setData_forType(Some(&data), ns_png_type);
        }

        let item = pasteboard.read().expect("should read PNG image");

        // Test Image entry exists
        assert_eq!(item.entries.len(), 1);
        match &item.entries[0] {
            ClipboardEntry::Image(img) => {
                assert_eq!(img.format, ImageFormat::PNG);
                assert_eq!(img.bytes, png_bytes);
            }
            other => panic!("expected Image, got {:?}", other),
        }
    }

    #[test]
    fn test_ranked_image_read_preserves_text_precedence() {
        let pasteboard = TestPasteboard::unique();
        let preferences = ClipboardImagePreferences::new(&[ImageFormat::TIFF]);
        let fallback = Image::from_bytes(ImageFormat::PNG, vec![1]);
        let preferred = Image::from_bytes(ImageFormat::TIFF, vec![2]);
        let fallback_type = pasteboard_type_for_image(&fallback.format);
        let preferred_type = pasteboard_type_for_image(&preferred.format);
        let types = NSArray::from_slice(&[&*fallback_type, &*preferred_type]);
        // SAFETY: A nil owner requires no Objective-C callbacks.
        unsafe { pasteboard.0.inner.declareTypes_owner(&types, None) };
        assert!(
            pasteboard
                .0
                .inner
                .setData_forType(Some(&NSData::with_bytes(&fallback.bytes)), &fallback_type)
        );
        assert_eq!(
            pasteboard.0.read(&preferences),
            Some(fallback.clone().into())
        );
        assert!(
            pasteboard
                .0
                .inner
                .setData_forType(Some(&NSData::with_bytes(&[])), &preferred_type)
        );
        assert_eq!(pasteboard.0.read(&preferences), Some(fallback.into()));
        assert!(
            pasteboard
                .0
                .inner
                .setData_forType(Some(&NSData::with_bytes(&preferred.bytes)), &preferred_type)
        );
        assert_eq!(pasteboard.0.read(&preferences), Some(preferred.into()));

        // SAFETY: NSPasteboardTypeString is AppKit's initialized, immutable type constant.
        let text_type = unsafe { NSPasteboardTypeString };
        let types = NSArray::from_slice(&[text_type]);
        // SAFETY: A nil owner requires no Objective-C callbacks.
        unsafe { pasteboard.0.inner.addTypes_owner(&types, None) };
        assert!(
            pasteboard
                .0
                .inner
                .setData_forType(Some(&NSData::with_bytes(b"keep the text")), text_type)
        );
        assert_eq!(
            pasteboard.read(),
            Some(ClipboardItem::new_string("keep the text".to_string()))
        );
    }

    #[test]
    fn test_registered_custom_image_type() {
        let pasteboard = TestPasteboard::unique();
        let image = Image::from_bytes(
            ImageFormat::from_mime_type("image/heic").unwrap(),
            vec![1, 2, 3],
        );
        pasteboard.write(image.clone().into());

        assert_eq!(
            pasteboard
                .0
                .data_for_type(&NSString::from_str("public.heic")),
            Some(image.bytes.clone())
        );
        assert_eq!(pasteboard.read(), Some(image.into()));
    }

    #[test]
    fn test_unregistered_image_type_round_trip() {
        let pasteboard = TestPasteboard::unique();
        let image = Image::from_bytes(
            ImageFormat::from_mime_type("image/x-gpui-test-raster+binary").unwrap(),
            vec![1, 2, 3],
        );
        pasteboard.write(image.clone().into());

        let types = pasteboard.0.inner.types().unwrap();
        assert!(
            types
                .iter()
                .any(|kind| kind.to_string().starts_with(PRIVATE_IMAGE_TYPE_PREFIX))
        );
        assert_eq!(pasteboard.read(), Some(image.into()));
    }

    unsafe fn simulate_external_file_copy(pasteboard: &Pasteboard, paths: &[&str]) {
        unsafe {
            let ns_paths = paths
                .iter()
                .map(|path| NSString::from_str(path))
                .collect::<Vec<_>>();
            let ns_array = NSArray::from_retained_slice(&ns_paths);

            #[expect(
                deprecated,
                reason = "Preserve the existing file-copy pasteboard format"
            )]
            let types_array = NSArray::from_slice(&[NSFilenamesPboardType, NSPasteboardTypeString]);
            pasteboard.inner.declareTypes_owner(&types_array, None);

            #[expect(
                deprecated,
                reason = "Preserve the existing file-copy pasteboard format"
            )]
            pasteboard
                .inner
                .setPropertyList_forType(&ns_array, NSFilenamesPboardType);

            let joined = paths.join("\n");
            let bytes = NSData::with_bytes(joined.as_bytes());
            pasteboard
                .inner
                .setData_forType(Some(&bytes), NSPasteboardTypeString);
        }
    }
}
