//! Keeps the glyphs of words, so that DirectWrite shapes a word only until it is known.
//!
//! DirectWrite says after which characters a text can be cut without a change to any glyph. Words
//! are kept if they can be cut from the text around them. Whether that holds next to a space
//! depends on the font and on the characters around the space: Arial kerns "A" with a space, but
//! not "n". So a space only separates two words once DirectWrite has said so for its neighbors.

use std::{hash::BuildHasher as _, mem, ops::Range};

use gpui_util::collections::{FxBuildHasher, FxHashMap};
use windows::Win32::Graphics::DirectWrite::DWRITE_SHAPING_TEXT_PROPERTIES;

use super::plain_text::{PlacedGlyph, Script};

const SPACE: u16 = b' ' as u16;
/// How much text is laid out before the words that it didn't have are dropped.
const TEXT_BEFORE_TRIM: usize = 32 * 1024;
const MAX_WORD_LEN: usize = 64;
const MAX_KEPT_SPACES: usize = 4096;

/// The words of one font.
#[derive(Default)]
pub(super) struct ShapedWords {
    /// By the bits of the font size, because the advances are in pixels.
    sets: FxHashMap<(u32, Script), WordSet>,
    seen: SeenWords,
    text_len: usize,
}

#[derive(Default)]
struct WordSet {
    words: FxHashMap<Box<[u16]>, Word>,
    /// Whether a text can be cut on both sides of a space, by the characters next to the space.
    spaces: FxHashMap<[u16; 2], bool>,
    space: Option<Box<[PlacedGlyph]>>,
}

struct Word {
    /// The starts are relative to the word.
    glyphs: Box<[PlacedGlyph]>,
    is_used: bool,
}

/// What DirectWrite returned for a part of a text.
pub(super) struct ShapedText<'a> {
    pub(super) clusters: &'a [u16],
    pub(super) properties: &'a [DWRITE_SHAPING_TEXT_PROPERTIES],
    /// The starts are relative to the whole text.
    pub(super) glyphs: &'a [PlacedGlyph],
}

impl ShapedText<'_> {
    /// Whether the part can be cut before the character at `index`.
    fn can_cut_before(&self, index: usize) -> bool {
        // The third bit of the C bit field is `canBreakShapingAfter`.
        index == 0
            || index == self.properties.len()
            || self.properties[index - 1]._bitfield & 0b100 != 0
    }

    fn glyphs_of(&self, range: Range<usize>) -> Option<&[PlacedGlyph]> {
        let glyph_index = |index| match self.clusters.get(index) {
            Some(&glyph) => usize::from(glyph),
            None => self.glyphs.len(),
        };
        self.glyphs
            .get(glyph_index(range.start)..glyph_index(range.end))
    }
}

/// Remembers which words came up, by a bit for the hash of each. Most words of a text come up only
/// once, and keeping them would take longer than it saves.
#[derive(Default)]
struct SeenWords(Vec<u64>);

impl SeenWords {
    fn replace(&mut self, size: u32, word: &[u16]) -> bool {
        self.0.resize(1024, 0);
        let hash = FxBuildHasher.hash_one((size, word));
        let bit = 1 << (hash % 64);
        let bits = &mut self.0[(hash >> 6) as usize % 1024];
        let is_seen = *bits & bit != 0;
        *bits |= bit;
        is_seen
    }
}

/// The word or space that starts at `start`.
fn token_from(text: &[u16], start: usize) -> Range<usize> {
    let len = text[start..].iter().position(|&unit| unit == SPACE);
    start..len.map_or(text.len(), |len| start + len.max(1))
}

/// The word or space that ends at `end`.
fn token_until(text: &[u16], end: usize) -> Range<usize> {
    let space = text[..end].iter().rposition(|&unit| unit == SPACE);
    space.map_or(0, |space| (space + 1).min(end - 1))..end
}

/// The characters next to a space, or zeros at the ends of the text.
fn neighbors(text: &[u16], space: usize) -> [u16; 2] {
    let before = space.checked_sub(1).map_or(0, |index| text[index]);
    [before, text.get(space + 1).copied().unwrap_or(0)]
}

impl WordSet {
    /// The glyphs of a word or space that can be cut from the text around it.
    fn known(&mut self, text: &[u16], token: Range<usize>) -> Option<&[PlacedGlyph]> {
        if text[token.start] == SPACE {
            let is_apart = *self.spaces.get(&neighbors(text, token.start))?;
            return self.space.as_deref().filter(|_| is_apart);
        }
        let word = self.words.get_mut(&text[token])?;
        word.is_used = true;
        Some(&word.glyphs)
    }
}

impl ShapedWords {
    /// Finds the known words at both ends of a text. Returns the part between them, which has to
    /// be shaped.
    ///
    /// `before` and `after` are empty, and get the glyphs of the text before and after that part.
    /// Those in `after` are in reverse order.
    pub(super) fn place(
        &mut self,
        size: f32,
        script: Script,
        text: &[u16],
        before: &mut Vec<PlacedGlyph>,
        after: &mut Vec<PlacedGlyph>,
    ) -> Range<usize> {
        self.trim(text.len());
        let set = self.sets.entry((size.to_bits(), script)).or_default();
        // A space that isn't known to be apart is shaped together with the words next to it, so
        // the last word has to go back if such a space follows.
        let mut unknown = 0..text.len();
        let mut last = (0, 0);
        while unknown.start < text.len() {
            let token = token_from(text, unknown.start);
            let Some(glyphs) = set.known(text, token.clone()) else {
                if text[token.start] == SPACE {
                    unknown.start = last.0;
                    before.truncate(last.1);
                }
                break;
            };
            last = (token.start, before.len());
            before.extend(
                glyphs
                    .iter()
                    .map(|glyph| glyph.at(token.start + glyph.start)),
            );
            unknown.start = token.end;
        }
        let mut last = (text.len(), 0);
        while unknown.start < unknown.end {
            let token = token_until(text, unknown.end);
            let Some(glyphs) = set.known(text, token.clone()) else {
                if text[token.start] == SPACE {
                    unknown.end = last.0;
                    after.truncate(last.1);
                }
                break;
            };
            last = (token.end, after.len());
            let glyphs = glyphs.iter().rev();
            after.extend(glyphs.map(|glyph| glyph.at(token.start + glyph.start)));
            unknown.end = token.start;
        }
        unknown
    }

    /// Learns from the part of a text that [`Self::place`] didn't know.
    pub(super) fn learn(
        &mut self,
        size: f32,
        script: Script,
        text: &[u16],
        part: Range<usize>,
        shaped: &ShapedText,
    ) {
        let size = size.to_bits();
        let set = self.sets.entry((size, script)).or_default();
        let mut end = part.start;
        while end < part.end {
            let token = token_from(&text[..part.end], end);
            end = token.end;
            let in_part = token.start - part.start..token.end - part.start;
            let is_apart =
                shaped.can_cut_before(in_part.start) && shaped.can_cut_before(in_part.end);
            let word = &text[token.clone()];
            if word[0] == SPACE {
                let neighbors = neighbors(text, token.start);
                *set.spaces.entry(neighbors).or_insert(true) &= is_apart;
                if !is_apart || set.space.is_some() {
                    continue;
                }
            } else if !is_apart || word.len() > MAX_WORD_LEN || !self.seen.replace(size, word) {
                continue;
            } else if let Some(word) = set.words.get_mut(word) {
                word.is_used = true;
                continue;
            }
            let Some(glyphs) = shaped.glyphs_of(in_part) else {
                continue;
            };
            let glyphs = glyphs
                .iter()
                .map(|glyph| glyph.at(glyph.start - token.start));
            let glyphs = glyphs.collect::<Box<[_]>>();
            if word[0] == SPACE {
                set.space = Some(glyphs);
            } else {
                let is_used = true;
                set.words.insert(word.into(), Word { glyphs, is_used });
            }
        }
    }

    fn trim(&mut self, text_len: usize) {
        self.text_len += text_len;
        if self.text_len <= TEXT_BEFORE_TRIM {
            return;
        }
        self.text_len = text_len;
        self.seen.0.clear();
        self.sets.retain(|_, set| {
            set.words.retain(|_, word| mem::take(&mut word.is_used));
            if set.spaces.len() > MAX_KEPT_SPACES {
                set.spaces.clear();
            }
            !set.words.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATIN: Script = Script::Latin;

    /// Shapes the unknown part of a text into one glyph for each character, whose id is the
    /// character. Returns that part and the glyphs of the whole text.
    ///
    /// The text can't be cut between "A" and a space.
    fn lay_out(words: &mut ShapedWords, size: f32, script: Script, text: &str) -> (String, String) {
        let text = text.encode_utf16().collect::<Vec<_>>();
        let (mut glyphs, mut after) = (Vec::new(), Vec::new());
        let part = words.place(size, script, &text, &mut glyphs, &mut after);
        let unknown = &text[part.clone()];
        if !unknown.is_empty() {
            let clusters = (0..unknown.len() as u16).collect::<Vec<_>>();
            let joined = [[b'A', b' '], [b' ', b'A']].map(|pair| pair.map(u16::from));
            let properties = (1..=unknown.len()).map(|end| {
                let pair = unknown.get(end - 1..=end);
                let can_cut = !joined.iter().any(|joined| pair == Some(joined));
                let _bitfield = u16::from(can_cut) << 2;
                DWRITE_SHAPING_TEXT_PROPERTIES { _bitfield }
            });
            let shaped_glyphs = unknown.iter().zip(part.start..);
            let shaped_glyphs = shaped_glyphs.map(|(&id, start)| PlacedGlyph {
                id,
                start,
                advance: 1.0,
                offset: Default::default(),
            });
            let shaped_glyphs = shaped_glyphs.collect::<Vec<_>>();
            let shaped = ShapedText {
                clusters: &clusters,
                properties: &properties.collect::<Vec<_>>(),
                glyphs: &shaped_glyphs,
            };
            words.learn(size, script, &text, part.clone(), &shaped);
            glyphs.extend(shaped_glyphs);
        }
        glyphs.extend(after.into_iter().rev());
        let starts = glyphs.iter().map(|glyph| glyph.start);
        assert!(starts.eq(0..text.len()));
        let ids = glyphs.iter().map(|glyph| glyph.id).collect::<Vec<_>>();
        (
            String::from_utf16_lossy(&text[part]),
            String::from_utf16_lossy(&ids),
        )
    }

    #[track_caller]
    fn assert_shapes(words: &mut ShapedWords, text: &str, expected: &str) {
        let (shaped, glyphs) = lay_out(words, 14.0, LATIN, text);
        assert_eq!(shaped, expected);
        assert_eq!(glyphs, text);
    }

    #[test]
    fn a_word_is_known_after_it_came_up_twice() {
        let mut words = ShapedWords::default();
        assert_shapes(&mut words, "one two one", "one two one");
        assert_shapes(&mut words, "two one", "two");
        assert_shapes(&mut words, "one two one", "");
        assert_shapes(&mut words, "one new two", "one new two");
        assert_shapes(&mut words, "one new two", "new");
        assert_shapes(&mut words, "one new two", "");
        assert_shapes(&mut words, "one x two y one", "one x two y one");
        assert_shapes(&mut words, "one x two y one", "x two y");
        assert_shapes(&mut words, "", "");
    }

    #[test]
    fn a_space_is_shaped_with_its_words_unless_a_text_can_be_cut_there() {
        let mut words = ShapedWords::default();
        for _ in 0..3 {
            for text in [
                "one two one  one",
                "one xA Ax two",
                "one xA two",
                "xA ",
                " Ax one",
            ] {
                lay_out(&mut words, 14.0, LATIN, text);
            }
        }
        assert_shapes(&mut words, "one two", "");
        assert_shapes(&mut words, "one  one", "");
        for _ in 0..3 {
            assert_shapes(&mut words, "one xA Ax two", "xA Ax");
            assert_shapes(&mut words, "one xA two", "xA two");
            assert_shapes(&mut words, "xA ", "xA ");
            assert_shapes(&mut words, " Ax one", " Ax");
        }
    }

    #[test]
    fn words_are_kept_by_size_and_script() {
        let mut words = ShapedWords::default();
        for _ in 0..3 {
            lay_out(&mut words, 14.0, LATIN, "one 1");
        }
        assert_eq!(lay_out(&mut words, 14.0, LATIN, "one 1").0, "");
        assert_eq!(lay_out(&mut words, 15.0, LATIN, "one 1").0, "one 1");
        let script = Script::Cyrillic;
        assert_eq!(lay_out(&mut words, 14.0, script, "one 1").0, "one 1");
    }

    #[test]
    fn words_that_no_line_used_for_a_while_are_dropped() {
        let mut words = ShapedWords::default();
        for _ in 0..3 {
            lay_out(&mut words, 14.0, LATIN, "old");
            lay_out(&mut words, 15.0, LATIN, "old");
        }
        let long_word = "x".repeat(MAX_WORD_LEN + 1);
        for _ in 0..2 * TEXT_BEFORE_TRIM / (long_word.len() + 5) + 2 {
            lay_out(&mut words, 14.0, LATIN, &format!("used {long_word}"));
        }
        assert_eq!(words.sets.len(), 1);
        let kept = words.sets.values().flat_map(|set| set.words.keys());
        let used = "used".encode_utf16().collect::<Box<[_]>>();
        assert_eq!(kept.collect::<Vec<_>>(), [&used]);
    }
}
