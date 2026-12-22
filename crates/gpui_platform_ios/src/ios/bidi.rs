use unicode_bidi::BidiInfo;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BaseDirection {
    LeftToRight,
    RightToLeft,
    Natural,
}

/// Returns the UAX #9 base writing direction of the paragraph containing
/// `offset_utf16` inside `text` (bounded by `\n` or `\r`).
pub(crate) fn paragraph_base_direction(text: &str, offset_utf16: usize) -> BaseDirection {
    let paragraph = paragraph_slice_at_utf16(text, offset_utf16);
    if paragraph.is_empty() {
        return BaseDirection::Natural;
    }
    let bidi = BidiInfo::new(paragraph, None);
    let Some(para) = bidi.paragraphs.first() else {
        return BaseDirection::Natural;
    };
    if para.level.is_rtl() {
        BaseDirection::RightToLeft
    } else if unicode_bidi::get_base_direction(paragraph) == unicode_bidi::Direction::Ltr {
        BaseDirection::LeftToRight
    } else {
        BaseDirection::Natural
    }
}

/// Extracts the `\n`/`\r`-delimited paragraph surrounding `offset_utf16`
/// without scanning beyond the paragraph boundaries.
fn paragraph_slice_at_utf16(text: &str, offset_utf16: usize) -> &str {
    let mut byte_at_offset = text.len();
    let mut utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if utf16 >= offset_utf16 {
            byte_at_offset = byte_idx;
            break;
        }
        utf16 += ch.len_utf16();
    }

    let start = text[..byte_at_offset]
        .rfind(['\n', '\r'])
        .map_or(0, |idx| idx + text[idx..].chars().next().map_or(1, char::len_utf8));
    let end = text[byte_at_offset..]
        .find(['\n', '\r'])
        .map_or(text.len(), |rel| byte_at_offset + rel);
    &text[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_with_digits_has_rtl_paragraph_base() {
        let text = "مرحبا 123";
        assert_eq!(paragraph_base_direction(text, 0), BaseDirection::RightToLeft);
        assert_eq!(paragraph_base_direction(text, 6), BaseDirection::RightToLeft);
    }

    #[test]
    fn emoji_prefix_before_arabic_has_rtl_paragraph_base() {
        let text = "👍 مرحبا";
        assert_eq!(paragraph_base_direction(text, 0), BaseDirection::RightToLeft);
    }

    #[test]
    fn arabic_with_korean_has_rtl_base_and_ltr_korean_run() {
        let text = "مرحبا 안녕";
        assert_eq!(paragraph_base_direction(text, 6), BaseDirection::RightToLeft);
        let bidi = BidiInfo::new(text, None);
        let korean_byte = text.find("안녕").unwrap();
        assert!(bidi.levels[korean_byte].is_ltr());
    }

    #[test]
    fn multi_paragraph_uses_surrounding_paragraph_only() {
        let text = "Hello\nمرحبا 123\nWorld";
        assert_eq!(paragraph_base_direction(text, 2), BaseDirection::LeftToRight);
        assert_eq!(paragraph_base_direction(text, 12), BaseDirection::RightToLeft);
        assert_eq!(paragraph_base_direction(text, 18), BaseDirection::LeftToRight);
    }

    #[test]
    fn empty_or_neutral_paragraph_is_natural() {
        assert_eq!(paragraph_base_direction("", 0), BaseDirection::Natural);
        assert_eq!(paragraph_base_direction("...", 1), BaseDirection::Natural);
    }
}
