#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunDirection {
    LeftToRight,
    RightToLeft,
    Natural,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BidiRun {
    pub(crate) start_utf16: usize,
    pub(crate) end_utf16: usize,
    pub(crate) direction: RunDirection,
}

impl BidiRun {
    pub(crate) fn contains(self, offset_utf16: usize) -> bool {
        offset_utf16 >= self.start_utf16 && offset_utf16 < self.end_utf16
    }
}

/// Returns the writing direction for a UTF-16 offset within shaped runs.
/// Falls back to `RunDirection::Natural` when no run covers the offset.
pub(crate) fn direction_at_offset(runs: &[BidiRun], offset_utf16: usize) -> RunDirection {
    if let Some(run) = runs.iter().find(|r| r.contains(offset_utf16)) {
        return run.direction;
    }
    if let Some(last) = runs.last()
        && offset_utf16 == last.end_utf16
    {
        return last.direction;
    }
    RunDirection::Natural
}

/// Moves a UTF-16 offset one visual step (`left = true` moves visually left,
/// `left = false` moves visually right) across LTR and RTL runs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn move_visually(
    runs: &[BidiRun],
    text_utf16_len: usize,
    offset_utf16: usize,
    left: bool,
) -> usize {
    let clamped = offset_utf16.min(text_utf16_len);
    let dir = direction_at_offset(runs, clamped);
    let move_backward = match dir {
        RunDirection::RightToLeft => !left,
        RunDirection::LeftToRight | RunDirection::Natural => left,
    };
    if move_backward {
        clamped.saturating_sub(1)
    } else {
        (clamped + 1).min(text_utf16_len)
    }
}

/// Validates that a position token belongs to the active responder session.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_current_session(position_session: u64, active_session: u64) -> bool {
    position_session == active_session
}

/// Lightweight classifier for a UTF-16 text slice used when shaped run metadata
/// is unavailable (covers Arabic, Hebrew, and mixed LTR digits/URLs/emoji).
pub(crate) fn infer_runs(text: &str) -> Vec<BidiRun> {
    let mut runs: Vec<BidiRun> = Vec::new();
    let mut utf16_offset = 0usize;

    for ch in text.chars() {
        let len = ch.len_utf16();
        let dir = if is_rtl_char(ch) {
            RunDirection::RightToLeft
        } else if ch.is_ascii_alphanumeric() || is_strong_ltr(ch) {
            RunDirection::LeftToRight
        } else if let Some(prev) = runs.last() {
            prev.direction
        } else {
            RunDirection::Natural
        };

        if let Some(last) = runs.last_mut()
            && last.direction == dir
            && last.end_utf16 == utf16_offset
        {
            last.end_utf16 += len;
        } else {
            runs.push(BidiRun {
                start_utf16: utf16_offset,
                end_utf16: utf16_offset + len,
                direction: dir,
            });
        }
        utf16_offset += len;
    }

    runs
}

fn is_rtl_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0590..=0x08FF // Hebrew, Arabic, Syriac, Thaana, Arabic Extended-A
            | 0xFB1D..=0xFDFF // Hebrew & Arabic Presentation Forms-A
            | 0xFE70..=0xFEFF // Arabic Presentation Forms-B
    )
}

fn is_strong_ltr(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0041..=0x005A
            | 0x0061..=0x007A
            | 0x00C0..=0x02AF
            | 0x0370..=0x052F
            | 0x3040..=0x30FF // Hiragana / Katakana
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arabic_mixed_with_digits_reports_run_directions() {
        let text = "مرحبا 123";
        let runs = infer_runs(text);
        assert_eq!(direction_at_offset(&runs, 0), RunDirection::RightToLeft);
        assert_eq!(direction_at_offset(&runs, 4), RunDirection::RightToLeft);
        // Digits "123" start at UTF-16 offset 6.
        assert_eq!(direction_at_offset(&runs, 6), RunDirection::LeftToRight);
    }

    #[test]
    fn hebrew_with_url_keeps_rtl_and_ltr_segments_distinct() {
        let text = "שלום https://example.com";
        let runs = infer_runs(text);
        assert_eq!(direction_at_offset(&runs, 0), RunDirection::RightToLeft);
        assert_eq!(direction_at_offset(&runs, 5), RunDirection::LeftToRight);
        assert_eq!(
            direction_at_offset(&runs, text.encode_utf16().count()),
            RunDirection::LeftToRight
        );
    }

    #[test]
    fn visual_movement_reverses_inside_rtl_run() {
        let text = "مرحبا world";
        let len = text.encode_utf16().count();
        let runs = infer_runs(text);
        // Inside RTL (offset 2), moving visually left advances logical offset.
        assert_eq!(move_visually(&runs, len, 2, true), 3);
        assert_eq!(move_visually(&runs, len, 2, false), 1);
        // Inside LTR (offset 7), moving visually left decreases logical offset.
        assert_eq!(move_visually(&runs, len, 7, true), 6);
        assert_eq!(move_visually(&runs, len, 7, false), 8);
    }

    #[test]
    fn joined_emoji_and_japanese_preedit_stay_ltr_and_bounded() {
        let text = "Hi \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} かな";
        let runs = infer_runs(text);
        let total = text.encode_utf16().count();
        assert_eq!(direction_at_offset(&runs, 0), RunDirection::LeftToRight);
        assert_eq!(direction_at_offset(&runs, total), RunDirection::LeftToRight);
        assert_eq!(move_visually(&runs, total, total, false), total);
        assert_eq!(move_visually(&runs, total, 0, true), 0);
    }

    #[test]
    fn rejects_stale_positions_across_100_focus_swaps() {
        let mut rejected = 0usize;
        for active in 1..=100u64 {
            assert!(is_current_session(active, active));
            if !is_current_session(active - 1, active) {
                rejected += 1;
            }
        }
        assert_eq!(rejected, 100);
    }
}
