use super::{
    GlyphIndexOrder, GlyphPositionOrder, LineLayout, ShapedGlyph, ShapedGlyphs, ShapedRun,
    WrapBoundary, WrapPlan, WritingDirection, direction_between,
};
use crate::{FontId, Pixels};
use itertools::Itertools;
use smallvec::SmallVec;
use std::ops::Range;

/// Neighboring glyphs with one font and one writing direction. Glyphs that share a cluster, such
/// as a letter and its dots, are always in the same span.
#[derive(Clone, Copy)]
struct Span<'a> {
    /// In paint order.
    glyphs: &'a [ShapedGlyph],
    font_id: FontId,
    direction: WritingDirection,
    /// Where the last glyph ends.
    right: Pixels,
    /// Whether some of the glyphs belong to one cluster.
    shares_clusters: bool,
    /// How many glyphs of the line come before these in the text.
    text_start: usize,
}

impl<'a> Span<'a> {
    fn text_end(&self) -> usize {
        self.text_start + self.glyphs.len()
    }

    fn first_index(&self) -> usize {
        self.glyph_in_text(0).index
    }

    fn last_index(&self) -> usize {
        self.glyph_in_text(self.glyphs.len() - 1).index
    }

    /// The place in paint order of the glyph at `offset` in the order of the text, or the reverse.
    fn flip(&self, offset: usize) -> usize {
        match self.direction {
            WritingDirection::LeftToRight => offset,
            WritingDirection::RightToLeft => self.glyphs.len() - 1 - offset,
        }
    }

    fn glyph_in_text(&self, offset: usize) -> &'a ShapedGlyph {
        &self.glyphs[self.flip(offset)]
    }

    /// Writes how far each cluster moves the next one, in the order of the text, and returns how
    /// many clusters there are.
    fn write_advances(&self, advances: &mut [Pixels]) -> usize {
        if !self.shares_clusters {
            match self.direction {
                WritingDirection::LeftToRight => {
                    let rights = self.glyphs[1..].iter().map(|next| next.position.x);
                    let glyphs = self.glyphs.iter().zip(rights.chain([self.right]));
                    for (advance, (glyph, right)) in advances.iter_mut().zip(glyphs) {
                        *advance = right - glyph.position.x;
                    }
                }
                WritingDirection::RightToLeft => {
                    let mut right = self.right;
                    for (advance, glyph) in advances.iter_mut().zip(self.glyphs.iter().rev()) {
                        *advance = right - glyph.position.x;
                        right = glyph.position.x;
                    }
                }
            }
            return self.glyphs.len();
        }
        let mut right = self.right;
        let mut count = 0;
        for cluster in self.glyphs.chunk_by(shares_cluster).rev() {
            let left = cluster[0].position.x;
            advances[count] = right - left;
            right = left;
            count += 1;
        }
        if self.direction == WritingDirection::LeftToRight {
            advances[..count].reverse();
        }
        count
    }

    /// The last cluster of the span in the order of the text.
    fn last_cluster(&self) -> Self {
        let glyph_at = |at: usize| self.glyph_in_text(at - self.text_start);
        let end = self.text_end();
        let mut start = end - 1;
        while self.shares_clusters
            && start > self.text_start
            && shares_cluster(glyph_at(start - 1), glyph_at(start))
        {
            start -= 1;
        }
        self.part(&(start..end))
    }

    /// The part of the span within a range of the line's glyphs in the order of the text.
    fn part(&self, range: &Range<usize>) -> Self {
        if range.start <= self.text_start && self.text_end() <= range.end {
            return *self;
        }
        let start = range.start.max(self.text_start);
        let end = range.end.min(self.text_end());
        let (first, last) = (start - self.text_start, end - self.text_start);
        let glyphs = match self.direction {
            WritingDirection::LeftToRight => first..last,
            WritingDirection::RightToLeft => self.glyphs.len() - last..self.glyphs.len() - first,
        };
        let next = self.glyphs.get(glyphs.end);
        Self {
            glyphs: &self.glyphs[glyphs],
            right: next.map_or(self.right, |next| next.position.x),
            text_start: start,
            ..*self
        }
    }
}

/// Whether neighboring glyphs belong to one cluster, which is never divided.
fn shares_cluster(first: &ShapedGlyph, second: &ShapedGlyph) -> bool {
    first.index == second.index
}

/// The direction of the first glyph, and how many glyphs from there on read in it. There has to be
/// a glyph. `previous` and `next` are the text indices of the glyphs painted around these.
fn leading_direction(
    previous: Option<usize>,
    glyphs: &[ShapedGlyph],
    next: Option<usize>,
) -> (WritingDirection, usize) {
    let index_at = |ix: usize| glyphs.get(ix).map(|glyph| glyph.index).or(next);
    let mut clusters = glyphs.chunk_by(shares_cluster);
    let first_len = clusters.next().map_or(0, <[_]>::len);
    let direction = direction_between(previous, glyphs[0].index, index_at(first_len));
    let is_ltr = direction == WritingDirection::LeftToRight;
    let reads_on = |pair: &&[ShapedGlyph]| {
        shares_cluster(&pair[0], &pair[1]) || (pair[0].index < pair[1].index) == is_ltr
    };
    let end = 1 + glyphs.windows(2).take_while(reads_on).count();

    // The cluster where the order turns can belong to the text after it.
    let mut clusters = glyphs[..end].chunk_by(shares_cluster);
    let last_start = end - clusters.next_back().map_or(0, <[_]>::len);
    if last_start > 0 {
        let before = Some(glyphs[last_start - 1].index);
        if direction != direction_between(before, glyphs[last_start].index, index_at(end)) {
            return (direction, last_start);
        }
    }
    (direction, end)
}

/// A line with parts in both directions, each cluster of which has the glyphs of one font next to
/// each other.
pub(super) struct MixedLine<'a> {
    layout: &'a LineLayout,
    /// In paint order.
    spans: SmallVec<[Span<'a>; 16]>,
    /// Places in `spans`, in the order of the text.
    text_order: SmallVec<[u32; 16]>,
    glyph_count: usize,
    cluster_count: usize,
    from_the_right: bool,
}

impl<'a> MixedLine<'a> {
    /// Returns `None` if a cluster has glyphs in several places or fonts.
    pub(super) fn new(layout: &'a LineLayout) -> Option<Self> {
        let mut spans: SmallVec<[Span<'a>; 16]> = SmallVec::new();
        let mut runs = layout.runs.iter().filter(|run| !run.glyphs.is_empty());
        let mut next_run = runs.next();
        let mut previous = None;
        let mut shared_glyph_count = 0;
        while let Some(run) = next_run {
            next_run = runs.next();
            let next_glyph = next_run.and_then(|run| run.glyphs.first());
            let mut glyphs = &run.glyphs[..];
            while !glyphs.is_empty() {
                let (direction, count) = match run.glyphs.order {
                    GlyphIndexOrder::Ascending => (WritingDirection::LeftToRight, glyphs.len()),
                    GlyphIndexOrder::Descending => (WritingDirection::RightToLeft, glyphs.len()),
                    GlyphIndexOrder::Constant | GlyphIndexOrder::Unordered => {
                        leading_direction(previous, glyphs, next_glyph.map(|glyph| glyph.index))
                    }
                };
                let mut pairs = glyphs[..count].windows(2);
                let is_shared = |pair: &[ShapedGlyph]| shares_cluster(&pair[0], &pair[1]);
                let shares_clusters = run.glyphs.has_shared_cluster && pairs.any(is_shared);
                if shares_clusters {
                    shared_glyph_count += 1 + pairs.filter(|pair| is_shared(pair)).count();
                }
                spans.push(Span {
                    glyphs: &glyphs[..count],
                    font_id: run.font_id,
                    direction,
                    right: glyphs
                        .get(count)
                        .or(next_glyph)
                        .map_or(layout.width, |next| next.position.x),
                    shares_clusters,
                    text_start: 0,
                });
                previous = Some(glyphs[count - 1].index);
                glyphs = &glyphs[count..];
            }
        }

        // Right-to-left text is often painted in the reverse order.
        let mut text_order: SmallVec<[u32; 16]> = (0..spans.len() as u32).collect();
        if spans.first()?.first_index() > spans.last()?.first_index() {
            text_order.reverse();
        }
        let first_index = |&ix: &u32| spans[ix as usize].first_index();
        if !text_order.is_sorted_by_key(first_index) {
            text_order.sort_unstable_by_key(first_index);
        }
        let mut glyph_count = 0;
        let mut last_index = None;
        for &ix in &text_order {
            let span = &mut spans[ix as usize];
            if last_index.is_some_and(|last| last >= span.first_index()) {
                return None;
            }
            last_index = Some(span.last_index());
            span.text_start = glyph_count;
            glyph_count += span.glyphs.len();
        }
        let first_in_text = spans[text_order[0] as usize].first_index();
        let from_the_right = spans[0].glyphs[0].index != first_in_text;
        Some(Self {
            layout,
            spans,
            text_order,
            glyph_count,
            cluster_count: glyph_count - shared_glyph_count,
            from_the_right,
        })
    }

    pub(super) fn cluster_count(&self) -> usize {
        self.cluster_count
    }

    /// The byte index of each cluster in the order of the text.
    pub(super) fn text_indices(&self) -> impl Iterator<Item = usize> {
        self.spans_in_text()
            .flat_map(|span| (0..span.glyphs.len()).map(|ix| span.glyph_in_text(ix).index))
            .dedup()
    }

    fn spans_in_text(&self) -> impl Iterator<Item = &Span<'a>> {
        self.text_order.iter().map(|&ix| &self.spans[ix as usize])
    }

    /// Where the rows after the first start, counted in glyphs in the order of the text.
    pub(super) fn row_starts(
        &self,
        plan: &WrapPlan,
        width: Pixels,
        max_lines: Option<usize>,
    ) -> SmallVec<[usize; 8]> {
        let mut advances: SmallVec<[Pixels; 128]> =
            SmallVec::from_elem(Pixels::ZERO, self.cluster_count);
        let mut written = 0;
        for span in self.spans_in_text() {
            written += span.write_advances(&mut advances[written..]);
        }
        let mut starts = plan.row_starts(&advances, width, max_lines);
        if self.cluster_count < self.glyph_count {
            self.count_glyphs_before(&mut starts);
        }
        starts
    }

    /// Turns ascending numbers of clusters into the numbers of their glyphs.
    fn count_glyphs_before(&self, starts: &mut [usize]) {
        let mut starts = starts.iter_mut().peekable();
        let mut cluster_count = 0;
        for span in self.spans_in_text() {
            let mut glyph_count = span.text_start;
            let mut count_cluster = |len: usize| {
                if let Some(start) = starts.next_if(|start| **start == cluster_count) {
                    *start = glyph_count;
                }
                cluster_count += 1;
                glyph_count += len;
            };
            let clusters = span.glyphs.chunk_by(shares_cluster).map(<[_]>::len);
            match span.direction {
                WritingDirection::LeftToRight => clusters.for_each(&mut count_cluster),
                WritingDirection::RightToLeft => clusters.rev().for_each(&mut count_cluster),
            }
        }
    }

    /// The same line as [`LineLayout::in_rows`] makes.
    pub(super) fn in_rows(
        &self,
        text: &str,
        row_starts: &[usize],
    ) -> (LineLayout, SmallVec<[WrapBoundary; 1]>) {
        let mut line = RowPainter {
            runs: Vec::with_capacity(self.spans.len() + row_starts.len()),
            width: Pixels::ZERO,
            starts_row: true,
        };
        let mut boundaries = SmallVec::new();
        let mut row: SmallVec<[u32; 16]> = SmallVec::new();
        let mut first_span = 0;
        let ends = row_starts.iter().copied().chain([self.glyph_count]);
        let mut start = 0;
        for (row_ix, end) in ends.enumerate() {
            if row_ix > 0 {
                boundaries.push(WrapBoundary {
                    run_ix: line.runs.len(),
                    glyph_ix: 0,
                });
            }
            line.starts_row = true;

            // The spans of the row, in the order of the text.
            while self.spans[self.text_order[first_span] as usize].text_end() <= start {
                first_span += 1;
            }
            row.clear();
            row.extend(
                self.text_order[first_span..]
                    .iter()
                    .copied()
                    .take_while(|&ix| self.spans[ix as usize].text_start < end),
            );

            // Spaces at the end of a row follow the paragraph.
            let next_row = self.text_order[first_span + row.len() - 1..]
                .iter()
                .map(|&ix| &self.spans[ix as usize])
                .find(|span| end < span.text_end());
            let spaces = next_row.map_or_else(SmallVec::new, |span| {
                let next = span.glyph_in_text(end - span.text_start).index;
                let text_end = text[..next].trim_end_matches(' ').len();
                self.trailing_spaces(text_end, &row, start..end)
            });
            let text = start..spaces.last().map_or(end, |space| space.text_start);

            if self.from_the_right {
                for space in &spaces {
                    line.paint(space);
                }
                // Parts that all read from the right are painted in the reverse order.
                row.reverse();
            }
            if !row.is_sorted() {
                row.sort_unstable();
            }
            for &ix in &row {
                let span = &self.spans[ix as usize];
                if text.start.max(span.text_start) < text.end {
                    line.paint(&span.part(&text));
                }
            }
            if !self.from_the_right {
                for space in spaces.iter().rev() {
                    line.paint(space);
                }
            }
            start = end;
        }

        for run in &mut line.runs {
            run.glyphs.find_space(text);
        }
        let layout = LineLayout {
            font_size: self.layout.font_size,
            width: line.width,
            ascent: self.layout.ascent,
            descent: self.layout.descent,
            runs: line.runs,
            len: self.layout.len,
        };
        (layout, boundaries)
    }

    /// The spaces after `text_end` in a row that consists of parts of `spans`, last one first.
    fn trailing_spaces(
        &self,
        text_end: usize,
        spans: &[u32],
        row: Range<usize>,
    ) -> SmallVec<[Span<'a>; 4]> {
        let direction = if self.from_the_right {
            WritingDirection::RightToLeft
        } else {
            WritingDirection::LeftToRight
        };
        let mut spaces = SmallVec::new();
        let mut end = row.end;
        for &ix in spans.iter().rev() {
            let span = &self.spans[ix as usize];
            while end > row.start.max(span.text_start) {
                let last = span.part(&(row.start..end));
                if last.last_index() < text_end {
                    return spaces;
                }
                let space = last.last_cluster();
                end = space.text_start;
                spaces.push(Span { direction, ..space });
            }
        }
        spaces
    }
}

struct RowPainter {
    runs: Vec<ShapedRun>,
    width: Pixels,
    starts_row: bool,
}

impl RowPainter {
    fn paint(&mut self, span: &Span) {
        let order = match span.direction {
            WritingDirection::LeftToRight => GlyphIndexOrder::Ascending,
            WritingDirection::RightToLeft => GlyphIndexOrder::Descending,
        };
        let continues = !std::mem::take(&mut self.starts_row)
            && self.runs.last().is_some_and(|last| {
                last.font_id == span.font_id
                    && last.glyphs.order == order
                    && last.glyphs.last().is_some_and(|glyph| {
                        GlyphIndexOrder::between(glyph.index, span.glyphs[0].index) == order
                    })
            });
        if !continues {
            let mut glyphs = ShapedGlyphs::with_capacity(span.glyphs.len());
            glyphs.order = order;
            self.runs.push(ShapedRun {
                font_id: span.font_id,
                glyphs,
            });
        }
        let Some(run) = self.runs.last_mut() else {
            return;
        };
        let glyphs = &mut run.glyphs;
        let mut last_x = glyphs
            .last()
            .map_or(f32::NEG_INFINITY, |last| last.position.x.0);
        let mut is_ordered = true;
        let mut place = |glyph: &ShapedGlyph, left: Pixels, advance: Pixels| {
            let mut glyph = glyph.clone();
            glyph.position.x -= left;
            glyph.position.x += self.width;
            let x = glyph.position.x.0;
            is_ordered &= x.is_finite() && last_x <= x;
            last_x = x;
            self.width += advance;
            glyph
        };
        let mut left = span.glyphs[0].position.x;
        let pairs = span.glyphs.windows(2);
        glyphs.glyphs.extend(pairs.map(|pair| {
            let right = if span.shares_clusters && shares_cluster(&pair[0], &pair[1]) {
                glyphs.has_shared_cluster = true;
                left
            } else {
                pair[1].position.x
            };
            let glyph = place(&pair[0], left, right - left);
            left = right;
            glyph
        }));
        if let Some(last) = span.glyphs.last() {
            glyphs.glyphs.push(place(last, left, span.right - left));
        }
        if !is_ordered {
            glyphs.position_order = GlyphPositionOrder::Unordered;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GlyphId, point};

    fn glyphs(indices: &[usize]) -> Vec<ShapedGlyph> {
        let glyph = |&index: &usize| ShapedGlyph {
            id: GlyphId(1),
            position: point(Pixels::ZERO, Pixels::ZERO),
            index,
            is_emoji: false,
        };
        indices.iter().map(glyph).collect()
    }

    #[test]
    fn marks_do_not_change_the_direction() {
        for (indices, direction) in [
            ([9, 7, 7, 5], WritingDirection::RightToLeft),
            ([5, 7, 7, 9], WritingDirection::LeftToRight),
        ] {
            // Reading the marks again for each of them would take minutes.
            let mut indices = indices.to_vec();
            indices.splice(1..1, std::iter::repeat_n(7, 300_000));
            let leading = leading_direction(None, &glyphs(&indices), None);
            assert_eq!(leading, (direction, indices.len()));
        }
    }
}
