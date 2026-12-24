//! Divides the width of a ligature between its letters when they don't all look the same.

use super::{GlyphIndexOrder, LineLayout, PlacedRow, ShapedRun};
use crate::Pixels;
use itertools::Itertools;
use smallvec::{SmallVec, smallvec};
use std::{cell::LazyCell, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

impl LineLayout {
    /// The clusters that the ascending `indices` divide.
    pub(in crate::text_system) fn clusters_divided_at(
        &self,
        indices: impl Iterator<Item = usize>,
    ) -> SmallVec<[Range<usize>; 1]> {
        // Finding an index in a run with both directions visits all of its glyphs, so do that
        // once for all indices.
        let starts = LazyCell::new(|| {
            let is_unordered = |run: &ShapedRun| run.glyphs.order == GlyphIndexOrder::Unordered;
            self.runs.iter().any(is_unordered).then(|| {
                let glyphs = self.runs.iter().flat_map(|run| &run.glyphs);
                glyphs.map(|glyph| glyph.index).sorted().collect_vec()
            })
        });
        let start_from = |index: usize| {
            let start = match &*starts {
                Some(starts) => starts
                    .get(starts.partition_point(|&start| start < index))
                    .copied(),
                None => self
                    .glyph_for_index(index)
                    .map(|glyph| self.glyph(glyph).index),
            };
            start.unwrap_or(self.len)
        };

        let mut searched = 0;
        indices
            .filter_map(|index| {
                if index < searched {
                    return None;
                }
                let end = start_from(index);
                if end <= index {
                    return None;
                }
                searched = end;
                let start = (0..index).rev().find(|&start| start_from(start) == start);
                Some(start?..end)
            })
            .collect()
    }
}

impl<'a> PlacedRow<'a> {
    /// The index and the left edge of each cluster, from left to right. The letters of the
    /// clusters in `divided`, which are in source order, follow one by one, each with the same part
    /// of the width of its cluster.
    pub(in crate::text_system) fn letters(
        self,
        text: &'a str,
        divided: &'a [Range<usize>],
    ) -> impl Iterator<Item = (usize, Pixels)> + 'a {
        let glyphs = self.row.runs().flat_map(|(_, glyphs)| glyphs);
        let clusters = glyphs
            .map(move |glyph| (glyph.index, self.glyph_x(glyph)))
            .dedup_by(|first, second| first.0 == second.0)
            .chain([(self.row.layout.len, self.end_x())]);
        clusters
            .tuple_windows()
            .flat_map(move |((index, left), (_, right))| {
                let mut letters: SmallVec<[usize; 4]> = smallvec![index];
                if let Ok(ix) = divided.binary_search_by_key(&index, |cluster| cluster.start)
                    && let Some(ligature) = text.get(divided[ix].clone())
                {
                    // An invisible character belongs to the letter before it.
                    let is_letter = |c: char| c.is_alphanumeric() || c.is_ascii_punctuation();
                    letters.extend(
                        ligature
                            .grapheme_indices(true)
                            .skip(1)
                            .filter(|(_, grapheme)| grapheme.starts_with(is_letter))
                            .map(|(offset, _)| index + offset),
                    );
                    // The letters of Hebrew, Arabic and the scripts between and after them.
                    if ligature.starts_with(|c| {
                        matches!(
                            c,
                            '\u{590}'..='\u{8ff}'
                                | '\u{fb1d}'..='\u{fdff}'
                                | '\u{fe70}'..='\u{fefe}'
                                | '\u{10800}'..='\u{10fff}'
                                | '\u{1e800}'..='\u{1efff}'
                        )
                    }) {
                        letters.reverse();
                    }
                }
                let width = (right - left) / letters.len() as f32;
                letters
                    .into_iter()
                    .enumerate()
                    .map(move |(ix, letter)| (letter, left + width * ix as f32))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontId, GlyphId, ShapedGlyph, point, px};

    #[test]
    fn indices_divide_the_clusters_they_are_inside_of() {
        for indices in [[0, 3, 5], [5, 3, 0], [3, 0, 5]] {
            let glyphs = indices.map(|index| ShapedGlyph {
                id: GlyphId(0),
                position: point(px(0.), px(0.)),
                index,
                is_emoji: false,
            });
            let layout = LineLayout {
                runs: vec![ShapedRun {
                    font_id: FontId(0),
                    glyphs: glyphs.into_iter().collect(),
                }],
                len: 7,
                ..Default::default()
            };
            for (divided_at, clusters) in [
                (vec![], vec![]),
                (vec![0, 3, 5, 7, 9], vec![]),
                (vec![4], vec![3..5]),
                (vec![1, 2, 6], vec![0..3, 5..7]),
                ((0..9).collect(), vec![0..3, 3..5, 5..7]),
            ] {
                assert_eq!(
                    layout
                        .clusters_divided_at(divided_at.iter().copied())
                        .to_vec(),
                    clusters,
                    "{divided_at:?} of {indices:?}"
                );
            }
        }
    }
}
