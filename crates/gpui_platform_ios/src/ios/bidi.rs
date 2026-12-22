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
    let (paragraph, _) = paragraph_slice_and_byte(text, offset_utf16);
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

/// Returns the UAX #9 resolved run direction at `offset_utf16` within its
/// `\n`/`\r`-delimited paragraph. Falls back to `BaseDirection::Natural` for
/// empty or neutral-only paragraphs.
pub(crate) fn run_direction(text: &str, offset_utf16: usize) -> BaseDirection {
    let (paragraph, local_byte) = paragraph_slice_and_byte(text, offset_utf16);
    if paragraph.is_empty()
        || unicode_bidi::get_base_direction(paragraph) == unicode_bidi::Direction::Mixed
    {
        return BaseDirection::Natural;
    }
    let bidi = BidiInfo::new(paragraph, None);
    if bidi.levels.is_empty() {
        return BaseDirection::Natural;
    }
    let idx = local_byte.min(paragraph.len().saturating_sub(1));
    if bidi.levels[idx].is_rtl() {
        BaseDirection::RightToLeft
    } else {
        BaseDirection::LeftToRight
    }
}

/// Steps visually left (`is_left = true`) or right (`is_left = false`) by
/// `count` Unicode scalar values within the `\n`/`\r`-delimited paragraph
/// containing `offset_utf16`, using UAX #9 visual run order.
/// Returns `None` when stepping past the visual edge of the paragraph.
pub(crate) fn visual_step_utf16(
    text: &str,
    offset_utf16: usize,
    is_left: bool,
    count: usize,
) -> Option<usize> {
    if count == 0 {
        return Some(offset_utf16);
    }
    let (paragraph, para_start_utf16, _local_byte) =
        paragraph_slice_and_start_utf16(text, offset_utf16);
    if paragraph.is_empty() {
        return None;
    }
    let bidi = BidiInfo::new(paragraph, None);
    let para = bidi.paragraphs.first()?;
    let para_is_rtl = para.level.is_rtl();
    let (_, runs) = bidi.visual_runs(para, 0..paragraph.len());

    let mut char_spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut cur_utf16 = para_start_utf16;
    for (byte_idx, ch) in paragraph.char_indices() {
        let len = ch.len_utf16();
        char_spans.push((byte_idx, cur_utf16, cur_utf16 + len));
        cur_utf16 += len;
    }
    let para_end_utf16 = cur_utf16;

    // Each visual entry stores `(start_utf16, end_utf16, run_is_rtl)` in left-to-right order.
    let mut visual: Vec<(usize, usize, bool)> = Vec::with_capacity(char_spans.len());
    for run in runs {
        let is_rtl = bidi.levels[run.start].is_rtl();
        let iter = char_spans
            .iter()
            .filter(|&&(b, _, _)| run.contains(&b))
            .map(|&(_, s, e)| (s, e, is_rtl));
        if is_rtl {
            let start = visual.len();
            visual.extend(iter);
            visual[start..].reverse();
        } else {
            visual.extend(iter);
        }
    }
    if visual.is_empty() {
        return None;
    }

    // Build visual left-to-right caret boundaries. For an LTR char `(s, e)`, its
    // left edge is `s` and right edge is `e`. For an RTL char `(s, e)`, its
    // left edge is `e` and right edge is `s`.
    let mut boundaries: Vec<usize> = Vec::with_capacity(visual.len() + 1);
    for (i, &(s, e, is_rtl)) in visual.iter().enumerate() {
        let left_edge = if is_rtl { e } else { s };
        let right_edge = if is_rtl { s } else { e };
        if i == 0 {
            boundaries.push(left_edge);
        }
        boundaries.push(right_edge);
    }

    // Pure paragraph endpoints map directly to the paragraph's visual edges.
    let pos = if offset_utf16 == para_start_utf16 {
        if para_is_rtl {
            boundaries.len() - 1
        } else {
            0
        }
    } else if offset_utf16 == para_end_utf16 {
        if para_is_rtl {
            0
        } else {
            boundaries.len() - 1
        }
    } else {
        boundaries
            .iter()
            .position(|&b| b == offset_utf16)
            .unwrap_or_else(|| if para_is_rtl { boundaries.len() - 1 } else { 0 })
    };

    let target = if is_left {
        pos.checked_sub(count)?
    } else {
        let next = pos.checked_add(count)?;
        if next >= boundaries.len() {
            return None;
        }
        next
    };

    Some(boundaries[target])
}

/// Extracts the `\n`/`\r`-delimited paragraph surrounding `offset_utf16`,
/// along with its starting UTF-16 offset in `text` and the byte offset of
/// `offset_utf16` inside that slice.
fn paragraph_slice_and_start_utf16(text: &str, offset_utf16: usize) -> (&str, usize, usize) {
    let mut byte_at_offset = text.len();
    let mut utf16 = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if utf16 >= offset_utf16 {
            byte_at_offset = byte_idx;
            break;
        }
        utf16 += ch.len_utf16();
    }

    let start = text[..byte_at_offset].rfind(['\n', '\r']).map_or(0, |idx| {
        idx + text[idx..].chars().next().map_or(1, char::len_utf8)
    });
    let end = text[byte_at_offset..]
        .find(['\n', '\r'])
        .map_or(text.len(), |rel| byte_at_offset + rel);
    let para_start_utf16 = text[..start].encode_utf16().count();
    (&text[start..end], para_start_utf16, byte_at_offset - start)
}

/// Extracts the `\n`/`\r`-delimited paragraph surrounding `offset_utf16`
/// without scanning beyond the paragraph boundaries, along with the byte
/// offset of `offset_utf16` inside that slice.
fn paragraph_slice_and_byte(text: &str, offset_utf16: usize) -> (&str, usize) {
    let (para, _, local_byte) = paragraph_slice_and_start_utf16(text, offset_utf16);
    (para, local_byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_with_digits_has_rtl_paragraph_base() {
        let text = "مرحبا 123";
        assert_eq!(
            paragraph_base_direction(text, 0),
            BaseDirection::RightToLeft
        );
        assert_eq!(
            paragraph_base_direction(text, 6),
            BaseDirection::RightToLeft
        );
    }

    #[test]
    fn emoji_prefix_before_arabic_has_rtl_paragraph_base() {
        let text = "👍 مرحبا";
        assert_eq!(
            paragraph_base_direction(text, 0),
            BaseDirection::RightToLeft
        );
    }

    #[test]
    fn arabic_with_korean_has_rtl_base_and_ltr_korean_run() {
        let text = "مرحبا 안녕";
        assert_eq!(
            paragraph_base_direction(text, 6),
            BaseDirection::RightToLeft
        );
        let bidi = BidiInfo::new(text, None);
        let korean_byte = text.find("안녕").unwrap();
        assert!(bidi.levels[korean_byte].is_ltr());
    }

    #[test]
    fn multi_paragraph_uses_surrounding_paragraph_only() {
        let text = "Hello\nمرحبا 123\nWorld";
        assert_eq!(
            paragraph_base_direction(text, 2),
            BaseDirection::LeftToRight
        );
        assert_eq!(
            paragraph_base_direction(text, 12),
            BaseDirection::RightToLeft
        );
        assert_eq!(
            paragraph_base_direction(text, 18),
            BaseDirection::LeftToRight
        );
    }

    #[test]
    fn empty_or_neutral_paragraph_is_natural() {
        assert_eq!(paragraph_base_direction("", 0), BaseDirection::Natural);
        assert_eq!(paragraph_base_direction("...", 1), BaseDirection::Natural);
    }

    #[test]
    fn mixed_paragraph_run_directions() {
        let text = "Hello مرحبا world";
        let arabic_utf16 = text[..text.find("مرحبا").unwrap()].encode_utf16().count();
        let world_utf16 = text[..text.find("world").unwrap()].encode_utf16().count();
        assert_eq!(run_direction(text, 0), BaseDirection::LeftToRight);
        assert_eq!(
            run_direction(text, arabic_utf16),
            BaseDirection::RightToLeft
        );
        assert_eq!(run_direction(text, world_utf16), BaseDirection::LeftToRight);
    }

    #[test]
    fn arabic_with_digits_run_directions() {
        let text = "مرحبا 123";
        let digits_utf16 = text[..text.find("123").unwrap()].encode_utf16().count();
        assert_eq!(run_direction(text, 0), BaseDirection::RightToLeft);
        assert_eq!(
            run_direction(text, digits_utf16),
            BaseDirection::LeftToRight
        );
    }

    #[test]
    fn arabic_with_korean_run_directions() {
        let text = "مرحبا 안녕";
        let korean_utf16 = text[..text.find("안녕").unwrap()].encode_utf16().count();
        assert_eq!(run_direction(text, 0), BaseDirection::RightToLeft);
        assert_eq!(
            run_direction(text, korean_utf16),
            BaseDirection::LeftToRight
        );
    }

    #[test]
    fn empty_or_neutral_run_direction_is_natural() {
        assert_eq!(run_direction("", 0), BaseDirection::Natural);
        assert_eq!(run_direction("...", 1), BaseDirection::Natural);
    }

    #[test]
    fn visual_step_ltr_moves_normally() {
        let text = "Hello";
        assert_eq!(visual_step_utf16(text, 1, false, 1), Some(2));
        assert_eq!(visual_step_utf16(text, 3, true, 2), Some(1));
        assert_eq!(visual_step_utf16(text, 0, true, 1), None);
        assert_eq!(visual_step_utf16(text, 5, false, 1), None);
    }

    #[test]
    fn visual_step_arabic_reverses_left_and_right() {
        let text = "مرحبا";
        // Visual order left-to-right boundaries: [5, 4, 3, 2, 1, 0].
        assert_eq!(visual_step_utf16(text, 0, true, 1), Some(1));
        assert_eq!(visual_step_utf16(text, 1, true, 1), Some(2));
        assert_eq!(visual_step_utf16(text, 0, false, 1), None);
        assert_eq!(visual_step_utf16(text, 5, true, 1), None);
        assert_eq!(visual_step_utf16(text, 5, false, 1), Some(4));
        assert_eq!(visual_step_utf16(text, 1, false, 1), Some(0));
    }

    #[test]
    fn visual_step_emoji_never_splits_surrogate_pair() {
        let text = "👍 مرحبا";
        // RTL paragraph: '👍' (0..2) sits on the visual right edge.
        // Stepping left from 0 crosses the full surrogate pair to 2.
        assert_eq!(visual_step_utf16(text, 0, true, 1), Some(2));
        assert_eq!(visual_step_utf16(text, 0, false, 1), None);
    }

    #[test]
    fn visual_step_multi_paragraph_stays_in_paragraph() {
        let text = "Hi\nمرحبا\nOk";
        // Inside "Hi" (offsets 0..2), stepping right past 2 returns None.
        assert_eq!(visual_step_utf16(text, 2, false, 1), None);
        // Inside "Ok" (offsets 9..11), stepping left past 9 returns None.
        assert_eq!(visual_step_utf16(text, 9, true, 1), None);
    }

    #[test]
    fn visual_step_arabic_with_digits_crosses_runs() {
        let text = "مرحبا 123";
        // "123" is an LTR run on the visual left of RTL "مرحبا ".
        assert_eq!(visual_step_utf16(text, 0, true, 1), Some(1));
        assert_eq!(visual_step_utf16(text, 0, false, 1), None);
    }

    #[test]
    fn visual_step_hebrew_link_crosses_runs() {
        let text = "https://t.me/test שלום";
        assert_eq!(visual_step_utf16(text, 0, false, 1), Some(1));
        assert_eq!(visual_step_utf16(text, 0, true, 1), None);
    }
}
