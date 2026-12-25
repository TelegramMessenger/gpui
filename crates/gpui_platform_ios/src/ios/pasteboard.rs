use gpui::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString,
    clipboard_string_from_native, clipboard_text_or_image, first_clipboard_image,
    joined_clipboard_string, read_preferred_clipboard_image,
};
use gpui_platform_apple::pasteboard::{
    METADATA_TYPE, TEXT_HASH_TYPE, TEXT_TYPE, pasteboard_type_for_image, verify_metadata,
};
use objc2::{rc::Retained, runtime::AnyObject};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use objc2_ui_kit::UIPasteboard;

pub(super) fn write(pasteboard: &UIPasteboard, item: &ClipboardItem) {
    if let Some(string) =
        joined_clipboard_string(item).or_else(|| item.text().map(ClipboardString::new))
    {
        let mut items = vec![(
            NSString::from_str(TEXT_TYPE),
            NSData::with_bytes(string.text.as_bytes()),
        )];
        if let Some(metadata) = string.metadata.as_ref() {
            let hash = ClipboardString::text_hash(&string.text).to_be_bytes();
            items.push((
                NSString::from_str(TEXT_HASH_TYPE),
                NSData::with_bytes(&hash),
            ));
            items.push((
                NSString::from_str(METADATA_TYPE),
                NSData::with_bytes(metadata.as_bytes()),
            ));
        }
        set_item(pasteboard, &items);
        return;
    }

    // Images are only supported as standalone clipboard items.
    let Some(image) = first_clipboard_image(item) else {
        return;
    };
    set_item(
        pasteboard,
        &[(
            pasteboard_type_for_image(&image.format),
            NSData::with_bytes(&image.bytes),
        )],
    );
}

/// Replaces the pasteboard's contents with one item in several representations.
fn set_item(pasteboard: &UIPasteboard, representations: &[(Retained<NSString>, Retained<NSData>)]) {
    let kinds: Vec<&NSString> = representations.iter().map(|(kind, _)| &**kind).collect();
    let values: Vec<&AnyObject> = representations
        .iter()
        .map(|(_, data)| data.as_ref())
        .collect();
    let item = NSDictionary::from_slices(&kinds, &values);
    // SAFETY: The item maps type identifiers to `NSData`, which UIKit accepts
    // for any type.
    unsafe { pasteboard.setItems(&NSArray::from_retained_slice(&[item])) };
}

pub(super) fn read(
    pasteboard: &UIPasteboard,
    preferences: &ClipboardImagePreferences,
) -> Option<ClipboardItem> {
    let mut text_entry = None;
    // SAFETY: Reading the general pasteboard's text has no preconditions.
    if let Some(text) = unsafe { pasteboard.string() } {
        let read_type = |kind| data(pasteboard, &NSString::from_str(kind));
        let string = clipboard_string_from_native(text.to_string(), |text| {
            verify_metadata(
                text,
                || read_type(TEXT_HASH_TYPE),
                || read_type(METADATA_TYPE),
            )
        });
        text_entry = Some(ClipboardEntry::String(string));
    }
    clipboard_text_or_image(text_entry, || {
        read_preferred_clipboard_image(
            preferences
                .formats()
                .iter()
                .cloned()
                .map(|f| (f.clone(), f)),
            preferences,
            |format| data(pasteboard, &pasteboard_type_for_image(&format)),
        )
    })
}

fn data(pasteboard: &UIPasteboard, kind: &NSString) -> Option<Vec<u8>> {
    pasteboard
        .dataForPasteboardType(kind)
        .map(|data| data.to_vec())
}
