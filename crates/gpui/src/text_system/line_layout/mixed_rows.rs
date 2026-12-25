use super::{
    GlyphIndexOrder, GlyphPositionOrder, LineLayout, ShapedGlyph, ShapedGlyphs, ShapedRun,
    WrapBoundary, WrapPlan, WritingDirection, direction_between,
};
use crate::{FontId, Pixels};
use smallvec::SmallVec;
use std::ops::Range;

/// Neighboring glyphs with one font and one writing direction, each a cluster of its own.
#[derive(Clone, Copy)]
struct Span<'a> {
    /// In paint order.
    glyphs: &'a [ShapedGlyph],
    font_id: FontId,
    direction: WritingDirection,
    /// Where the last glyph ends.
    right: Pixels,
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

    /// Writes how far each glyph moves the next one, in the order of the text.
    fn write_advances(&self, advances: &mut [Pixels]) {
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

/// A line with parts in both directions whose glyphs are clusters of their own, which is what
/// letters without separate marks are shaped to.
pub(super) struct MixedLine<'a> {
    layout: &'a LineLayout,
    /// In paint order.
    spans: SmallVec<[Span<'a>; 16]>,
    /// Places in `spans`, in the order of the text.
    text_order: SmallVec<[u32; 16]>,
    glyph_count: usize,
    from_the_right: bool,
}

impl<'a> MixedLine<'a> {
    /// Returns `None` if several glyphs share a cluster.
    pub(super) fn new(layout: &'a LineLayout) -> Option<Self> {
        let mut spans: SmallVec<[Span<'a>; 16]> = SmallVec::new();
        let mut runs = layout.runs.iter().filter(|run| !run.glyphs.is_empty());
        let mut next_run = runs.next();
        let mut previous = None;
        while let Some(run) = next_run {
            next_run = runs.next();
            let next_glyph = next_run.and_then(|run| run.glyphs.first());
            let mut glyphs = &run.glyphs[..];
            while let Some(first) = glyphs.first() {
                let after = |count: usize| glyphs.get(count).or(next_glyph);
                let next = after(1).map(|glyph| glyph.index);
                let (direction, count) = match run.glyphs.order {
                    GlyphIndexOrder::Ascending => (WritingDirection::LeftToRight, glyphs.len()),
                    GlyphIndexOrder::Descending => (WritingDirection::RightToLeft, glyphs.len()),
                    GlyphIndexOrder::Constant | GlyphIndexOrder::Unordered => {
                        let direction = direction_between(previous, first.index, next);
                        let reads_on = |ix: &usize| {
                            let (last, index) = (glyphs[ix - 1].index, glyphs[*ix].index);
                            let next = after(ix + 1).map(|glyph| glyph.index);
                            (last < index) == (direction == WritingDirection::LeftToRight)
                                && direction == direction_between(Some(last), index, next)
                        };
                        (
                            direction,
                            1 + (1..glyphs.len()).take_while(reads_on).count(),
                        )
                    }
                };
                let shares_cluster = |pair: &[ShapedGlyph]| pair[0].index == pair[1].index;
                if glyphs[..count].windows(2).any(shares_cluster) {
                    return None;
                }
                spans.push(Span {
                    glyphs: &glyphs[..count],
                    font_id: run.font_id,
                    direction,
                    right: after(count).map_or(layout.width, |next| next.position.x),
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
            from_the_right,
        })
    }

    pub(super) fn glyph_count(&self) -> usize {
        self.glyph_count
    }

    /// The byte index of each glyph in the order of the text.
    pub(super) fn text_indices(&self) -> impl Iterator<Item = usize> {
        self.spans_in_text()
            .flat_map(|span| (0..span.glyphs.len()).map(|ix| span.glyph_in_text(ix).index))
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
            SmallVec::from_elem(Pixels::ZERO, self.glyph_count);
        for span in &self.spans {
            span.write_advances(&mut advances[span.text_start..]);
        }
        plan.row_starts(&advances, width, max_lines)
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
            let text = start..end - spaces.len();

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
        let glyphs = spans.iter().rev().flat_map(|&ix| {
            let span = &self.spans[ix as usize];
            let part = row.start.max(span.text_start)..row.end.min(span.text_end());
            part.rev().map(move |at| span.part(&(at..at + 1)))
        });
        glyphs
            .take_while(|glyph| glyph.glyphs[0].index >= text_end)
            .map(|space| Span { direction, ..space })
            .collect()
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
        let mut place = |glyph: &ShapedGlyph, right: Pixels| {
            let left = glyph.position.x;
            let mut glyph = glyph.clone();
            glyph.position.x -= left;
            glyph.position.x += self.width;
            let x = glyph.position.x.0;
            is_ordered &= x.is_finite() && last_x <= x;
            last_x = x;
            self.width += right - left;
            glyph
        };
        let pairs = span.glyphs.windows(2);
        glyphs
            .glyphs
            .extend(pairs.map(|pair| place(&pair[0], pair[1].position.x)));
        if let Some(last) = span.glyphs.last() {
            glyphs.glyphs.push(place(last, span.right));
        }
        if !is_ordered {
            glyphs.position_order = GlyphPositionOrder::Unordered;
        }
    }
}
