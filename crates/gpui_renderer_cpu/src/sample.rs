//! Parts of textures, and bilinear filtering with weights of 8 bits as in graphics hardware.

use std::ops::Range;

use smallvec::SmallVec;

use crate::blend::Channels;

/// What a texture is made of.
pub(crate) trait Texel: Default + bytemuck::Pod {
    /// Mixes two texels. `weight` is that of `other`, out of 256.
    fn mix(self, other: Self, weight: u16) -> Self;

    /// Mixes the texels of a row at each of `columns`.
    fn mix_columns(row: &mut [Self], texels: &[Self], columns: &Columns) {
        let columns = columns.first.iter().zip(&columns.weights);
        for (texel, (first, weights)) in row.iter_mut().zip(columns) {
            let [first, second] = pair(texels, *first);
            *texel = first.mix(second, weights[0]);
        }
    }

    /// Mixes the texels of two rows.
    fn mix_rows(row: &mut [Self], above: &[Self], below: &[Self], weight: u16) {
        for ((texel, above), below) in row.iter_mut().zip(above).zip(below) {
            *texel = above.mix(*below, weight);
        }
    }

    /// Mixes two neighbors above two others, with the same weight for all of them.
    fn mean(upper: [Self; 2], lower: [Self; 2]) -> Self {
        let across = |[one, other]: [Self; 2]| one.mix(other, 128);
        across(upper).mix(across(lower), 128)
    }
}

impl Texel for u8 {
    #[inline(always)]
    fn mix(self, other: Self, weight: u16) -> Self {
        ((u16::from(self) * (256 - weight) + u16::from(other) * weight + 128) >> 8) as u8
    }

    /// The same with 16 bits per texel, which makes a loop of these several times faster.
    #[inline(always)]
    fn mean(upper: [Self; 2], lower: [Self; 2]) -> Self {
        let across = |pair: [u8; 2]| {
            let pair = u16::from_le_bytes(pair);
            ((pair & 0xff) + (pair >> 8) + 1) >> 1
        };
        ((across(upper) + across(lower) + 1) >> 1) as u8
    }
}

#[inline(always)]
fn mix_u8_le127(base: u8, other: u8, weight: i16) -> u8 {
    (i16::from(base) + (((i16::from(other) - i16::from(base)) * weight + 128) >> 8)) as u8
}

#[inline(never)]
fn mix_rows_le127(row: &mut [u32], base: &[u32], other: &[u32], weight: i16) {
    let (blocks, rest) = row.as_chunks_mut::<16>();
    let (base_blocks, rest_base) = base.as_chunks::<16>();
    let (other_blocks, rest_other) = other.as_chunks::<16>();
    for ((texels, base), other) in blocks.iter_mut().zip(base_blocks).zip(other_blocks) {
        let mut bytes = base.map(u32::to_le_bytes);
        let other = other.map(u32::to_le_bytes);
        for (byte, other) in bytes
            .as_flattened_mut()
            .iter_mut()
            .zip(other.as_flattened())
        {
            *byte = mix_u8_le127(*byte, *other, weight);
        }
        *texels = bytes.map(u32::from_le_bytes);
    }
    for ((texel, base), other) in rest.iter_mut().zip(rest_base).zip(rest_other) {
        let mut bytes = base.to_le_bytes();
        let other = other.to_le_bytes();
        for (byte, other) in bytes.iter_mut().zip(other) {
            *byte = mix_u8_le127(*byte, other, weight);
        }
        *texel = u32::from_le_bytes(bytes);
    }
}

#[inline(never)]
fn mix_rows_half(row: &mut [u32], above: &[u32], below: &[u32]) {
    let (blocks, rest) = row.as_chunks_mut::<16>();
    let (above_blocks, rest_above) = above.as_chunks::<16>();
    let (below_blocks, rest_below) = below.as_chunks::<16>();
    for ((texels, above), below) in blocks.iter_mut().zip(above_blocks).zip(below_blocks) {
        let mut bytes = above.map(u32::to_le_bytes);
        let below = below.map(u32::to_le_bytes);
        for (byte, below) in bytes
            .as_flattened_mut()
            .iter_mut()
            .zip(below.as_flattened())
        {
            *byte = ((u16::from(*byte) + u16::from(*below) + 1) >> 1) as u8;
        }
        *texels = bytes.map(u32::from_le_bytes);
    }
    for ((texel, above), below) in rest.iter_mut().zip(rest_above).zip(rest_below) {
        let mut bytes = above.to_le_bytes();
        let below = below.to_le_bytes();
        for (byte, below) in bytes.iter_mut().zip(below) {
            *byte = ((u16::from(*byte) + u16::from(below) + 1) >> 1) as u8;
        }
        *texel = u32::from_le_bytes(bytes);
    }
}

impl Texel for u32 {
    /// Handles two channels at a time.
    #[inline(always)]
    fn mix(self, other: Self, weight: u16) -> Self {
        const MASK: u32 = 0x00ff_00ff;
        const ROUND: u32 = 0x0080_0080;
        let weight = u32::from(weight);
        let mix = |one: u32, other: u32| {
            ((one & MASK) * (256 - weight) + (other & MASK) * weight + ROUND) >> 8 & MASK
        };
        mix(self, other) | mix(self >> 8, other >> 8) << 8
    }

    fn mix_columns(row: &mut [Self], texels: &[Self], columns: &Columns) {
        match &columns.layout {
            PairLayout::Overlapping if row.len() == columns.first.len() => {
                let last = row.len() - 1;
                for index in [0, last] {
                    let [a, b] = pair(texels, columns.first[index]);
                    row[index] = a.mix(b, columns.weights[index][0]);
                }
                let start = columns.first[1] as usize;
                mix_pairs(
                    &mut row[1..last],
                    &texels[start..],
                    &texels[start + 1..],
                    &columns.weights[1..last],
                );
                return;
            }
            PairLayout::Disjoint { exceptions } => {
                let start = columns.first[0] as usize;
                let pairs = texels[start..].as_chunks::<2>().0;
                if let Some(exceptions) = exceptions {
                    for (pixel, [a, b]) in row.iter_mut().zip(pairs) {
                        *pixel = (a | b) - (((a ^ b) >> 1) & 0x7f7f_7f7f);
                    }
                    for (index, weight) in exceptions.iter().copied() {
                        let index = index as usize;
                        if let (Some(pixel), Some(&[a, b])) = (row.get_mut(index), pairs.get(index))
                        {
                            *pixel = a.mix(b, weight);
                        }
                    }
                    return;
                }
                for ((pixel, [a, b]), weight) in row.iter_mut().zip(pairs).zip(&columns.weights) {
                    *pixel = a.mix(*b, weight[0]);
                }
                return;
            }
            PairLayout::Exact { stride, exceptions } => {
                if let Some((start, step)) = *stride {
                    let start = start as usize;
                    let step = step as usize;
                    if !row.is_empty() && start + (row.len() - 1) * step < texels.len() {
                        if step == 3 {
                            let (chunks, rest) = texels[start..].as_chunks::<3>();
                            for (pixel, &[texel, _, _]) in row.iter_mut().zip(chunks) {
                                *pixel = texel;
                            }
                            if chunks.len() < row.len() {
                                row[chunks.len()] = rest[0];
                            }
                        } else {
                            for (pixel, chunk) in row.iter_mut().zip(texels[start..].chunks(step)) {
                                *pixel = chunk[0];
                            }
                        }
                        for &(index, weight) in exceptions {
                            let index = index as usize;
                            if let Some(pixel) = row.get_mut(index) {
                                let [a, b] = pair(texels, columns.first[index]);
                                *pixel = a.mix(b, weight);
                            }
                        }
                        return;
                    }
                } else if texels.len() > 1 && (columns.max_first as usize) < texels.len() - 1 {
                    for ((pixel, &first), weight) in
                        row.iter_mut().zip(&columns.first).zip(&columns.weights)
                    {
                        *pixel = texels[first as usize + usize::from(weight[0] == 256)];
                    }
                    for &(index, weight) in exceptions {
                        let index = index as usize;
                        if let Some(pixel) = row.get_mut(index) {
                            let [a, b] = pair(texels, columns.first[index]);
                            *pixel = a.mix(b, weight);
                        }
                    }
                    return;
                }
            }
            PairLayout::Overlapping | PairLayout::Scattered => {}
        }

        /// How many texels are looked up before the first of them are mixed. A processor waits
        /// when it reads in one piece what it has just written in several, but not with this many
        /// between.
        const BLOCK: usize = 64;
        let [mut first, mut second] = [[0; BLOCK]; 2];
        let cols = columns
            .first
            .chunks(BLOCK)
            .zip(columns.weights.chunks(BLOCK));
        if texels.len() > 1 && (columns.max_first as usize) < texels.len() - 1 {
            let t0 = &texels[..texels.len() - 1];
            let t1 = &texels[1..];
            for (row, (columns, weights)) in row.chunks_mut(BLOCK).zip(cols) {
                for ((first, second), &column) in first.iter_mut().zip(&mut second).zip(columns) {
                    let index = column as usize;
                    *first = t0[index];
                    *second = t1[index];
                }
                mix_pairs(row, &first, &second, weights);
            }
            return;
        }
        for (row, (columns, weights)) in row.chunks_mut(BLOCK).zip(cols) {
            for ((first, second), column) in first.iter_mut().zip(&mut second).zip(columns) {
                [*first, *second] = pair(texels, *column);
            }
            mix_pairs(row, &first, &second, weights);
        }
    }

    fn mix_rows(row: &mut [Self], above: &[Self], below: &[Self], weight: u16) {
        let len = row.len().min(above.len()).min(below.len());
        let (row, above, below) = (&mut row[..len], &above[..len], &below[..len]);
        if weight == 0 {
            row.copy_from_slice(above);
        } else if weight >= 256 {
            row.copy_from_slice(below);
        } else if weight == 128 {
            mix_rows_half(row, above, below);
        } else if weight < 128 {
            mix_rows_le127(row, above, below, weight as i16);
        } else {
            mix_rows_le127(row, below, above, (256 - weight) as i16);
        }
    }
}

/// Mixes each texel of a row with another one.
#[inline(always)]
fn mix_pairs(row: &mut [u32], first: &[u32], second: &[u32], weights: &[Channels]) {
    // With AVX2, LLVM turns the loop over eight or more blocks of four into one that moves every
    // byte on its own.
    if cfg!(target_feature = "avx2") && row.len() >= 32 {
        mix_blocks::<8>(row, first, second, weights);
    } else {
        mix_blocks::<4>(row, first, second, weights);
    }
}

/// Mixes `N` texels at a time.
///
/// Not inlined for the same reason as [`crate::blend::blend_weighted`].
#[inline(never)]
fn mix_blocks<const N: usize>(
    row: &mut [u32],
    first: &[u32],
    second: &[u32],
    weights: &[Channels],
) {
    let (blocks, rest) = row.as_chunks_mut::<N>();
    let whole = blocks.len() * N;
    let pairs = first
        .as_chunks::<N>()
        .0
        .iter()
        .zip(second.as_chunks::<N>().0);
    let pairs = pairs.zip(weights.as_chunks::<N>().0);
    for (texels, ((first, second), weights)) in blocks.iter_mut().zip(pairs) {
        let mut bytes = first.map(u32::to_le_bytes);
        let second = second.map(u32::to_le_bytes);
        let others = second.as_flattened().iter().zip(weights.as_flattened());
        for (byte, (other, weight)) in bytes.as_flattened_mut().iter_mut().zip(others) {
            *byte = byte.mix(*other, *weight);
        }
        *texels = bytes.map(u32::from_le_bytes);
    }
    let pairs = first[whole..].iter().zip(&second[whole..]);
    for (texel, ((first, second), weights)) in rest.iter_mut().zip(pairs.zip(&weights[whole..])) {
        *texel = first.mix(*second, weights[0]);
    }
}

/// Rows are stored with transparent texels at the end that make their length a multiple of this,
/// so that they can be blended in whole blocks.
pub(crate) const BLOCK: usize = 4;

/// Rows of texels, all or a part of a texture.
#[derive(Clone, Copy)]
pub(crate) struct Tile<'a, T> {
    /// Starts with the first texel of the tile.
    pub(crate) texels: &'a [T],
    /// How many texels the rows are apart.
    pub(crate) stride: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// Whether what follows a row up to the next block is transparent.
    pub(crate) is_padded: bool,
}

/// Two neighboring texels along one axis and the weight of the second, out of 256.
#[derive(Clone, Copy, Default)]
pub(crate) struct Position {
    pub(crate) first: u32,
    pub(crate) second: u32,
    pub(crate) weight: u16,
}

impl Position {
    /// Samples at a fraction of an axis with `length` texels, but not past the centers of the
    /// outermost ones.
    pub(crate) fn new(fraction: f32, length: usize) -> Self {
        Self::at(Self::fixed(fraction, length), length)
    }

    /// The same position as the distance from the center of the first texel in 1/256 of a texel.
    #[inline(always)]
    fn fixed(fraction: f32, length: usize) -> i32 {
        let last = length as f32 - 0.5;
        ((fraction * length as f32).clamp(0.5, last) * 256.0) as i32 - 128
    }

    #[inline(always)]
    fn at(fixed: i32, length: usize) -> Self {
        let first = (fixed >> 8) as u32;
        Self {
            first,
            second: (first + 1).min(length as u32 - 1),
            weight: (fixed & 0xff) as u16,
        }
    }

    /// The positions of `pixels` when the axis is stretched from `start` over `length` pixels.
    /// A negative length mirrors it.
    pub(crate) fn along(
        pixels: Range<i32>,
        start: f32,
        length: f32,
        texels: usize,
    ) -> impl Iterator<Item = Self> {
        pixels.map(move |pixel| Self::new((pixel as f32 + 0.5 - start) / length, texels))
    }
}

/// Positions along a row. The second texel always follows the first one, so that both are read at
/// once.
pub(crate) struct Columns {
    first: Vec<u32>,
    max_first: u32,
    layout: PairLayout,
    /// The weights of the second texels, once for each channel.
    weights: Vec<Channels>,
}

/// Where the pairs of texels are that the columns are mixed from.
enum PairLayout {
    /// Each pair starts one texel after the last one, as in a picture that is moved by a part of a
    /// pixel. The first and the last pair can be cut off by the edges of the picture.
    Overlapping,
    /// Each pair starts two texels after the last one, as in a picture at half its width.
    Disjoint {
        /// Positions whose weight is not 128, when at most one eighth of the row differs.
        exceptions: Option<Vec<(u32, u16)>>,
    },
    /// Almost every column picks one texel verbatim (`weight == 0` or `256`), as in odd integer
    /// downscales such as 3:1 or 5:1.
    Exact {
        /// `(start, step)` when exact columns follow `start + step * i`, or `None` to gather by
        /// column index.
        stride: Option<(u32, u32)>,
        /// Positions whose weight is neither 0 nor 256, when at most one eighth of the row differs.
        exceptions: SmallVec<[(u32, u16); 16]>,
    },
    Scattered,
}

impl Columns {
    /// `width` is that of the tile.
    pub(crate) fn new(positions: impl Iterator<Item = Position>, width: usize) -> Self {
        let mut max_first = 0;
        let (first, weights): (Vec<u32>, Vec<Channels>) = positions
            .map(|position| {
                let Position {
                    first,
                    second,
                    weight,
                } = position;
                let (first, weight) = if first == second && width > 1 {
                    // The last texel is the second one of the last pair.
                    (first - 1, [256; 4])
                } else {
                    (first, [weight; 4])
                };
                max_first = max_first.max(first);
                (first, weight)
            })
            .unzip();
        let layout = if first.len() >= BLOCK + 2
            && first[1..first.len() - 1]
                .windows(2)
                .all(|p| p[1] == p[0] + 1)
        {
            PairLayout::Overlapping
        } else if !first.is_empty() && width > 1 && first.windows(2).all(|p| p[1] == p[0] + 2) {
            let mut exceptions = Vec::new();
            let mut sparse = true;
            for (index, weight) in weights.iter().enumerate() {
                if weight[0] != 128 {
                    exceptions.push((index as u32, weight[0]));
                    if exceptions.len() * 8 > first.len() {
                        sparse = false;
                        break;
                    }
                }
            }
            PairLayout::Disjoint {
                exceptions: sparse.then_some(exceptions),
            }
        } else if !first.is_empty() && width > 1 {
            let mut exceptions = SmallVec::new();
            let mut sparse = true;
            for (index, weight) in weights.iter().enumerate() {
                if weight[0] != 0 && weight[0] != 256 {
                    exceptions.push((index as u32, weight[0]));
                    if exceptions.len() * 8 > first.len() {
                        sparse = false;
                        break;
                    }
                }
            }
            if sparse {
                let mut exact_iter = first
                    .iter()
                    .zip(&weights)
                    .enumerate()
                    .filter(|(_, (_, w))| w[0] == 0 || w[0] == 256)
                    .map(|(i, (&f, w))| (i as u32, f + u32::from(w[0] == 256)));
                let stride = match (exact_iter.next(), exact_iter.next()) {
                    (Some((i0, idx0)), Some((i1, idx1)))
                        if idx1 > idx0 && (idx1 - idx0).is_multiple_of(i1 - i0) =>
                    {
                        let step = (idx1 - idx0) / (i1 - i0);
                        let start = idx0.checked_sub(i0 * step);
                        start
                            .filter(|&start| {
                                step >= 2
                                    && exact_iter.all(|(i, idx)| idx == start + i * step)
                                    && (start as usize) + (first.len() - 1) * (step as usize)
                                        < width
                            })
                            .map(|start| (start, step))
                    }
                    _ => None,
                };
                PairLayout::Exact { stride, exceptions }
            } else {
                PairLayout::Scattered
            }
        } else {
            PairLayout::Scattered
        };
        Self {
            first,
            max_first,
            weights,
            layout,
        }
    }
}

/// The texel at `first` and the one after it, if the row has more than one.
#[inline(always)]
fn pair<T: Texel>(row: &[T], first: u32) -> [T; 2] {
    let first = first as usize;
    match row.get(first..first + 2) {
        Some(&[first, second]) => [first, second],
        _ => [row.first().copied().unwrap_or_default(); 2],
    }
}

impl<'a, T: Texel> Tile<'a, T> {
    /// Makes a tile of texels that `buffer` keeps. `fill` writes each row, given its number.
    pub(crate) fn build(
        buffer: &'a mut Vec<T>,
        width: usize,
        height: usize,
        mut fill: impl FnMut(usize, &mut [T]),
    ) -> Self {
        let stride = width.next_multiple_of(BLOCK);
        buffer.clear();
        buffer.resize(stride * height, T::default());
        for (y, row) in buffer.chunks_exact_mut(stride).enumerate() {
            fill(y, &mut row[..width]);
        }
        Self {
            texels: buffer,
            stride,
            width,
            height,
            is_padded: true,
        }
    }

    /// Makes a tile of texels that `buffer` already holds, rewriting every row and its padding.
    pub(crate) fn refill(
        buffer: &'a mut Vec<T>,
        width: usize,
        height: usize,
        mut fill: impl FnMut(usize, &mut [T]),
    ) -> Self {
        let stride = width.next_multiple_of(BLOCK);
        debug_assert_eq!(buffer.len(), stride * height);
        for (y, row) in buffer.chunks_exact_mut(stride).enumerate() {
            row[width..].fill(T::default());
            fill(y, &mut row[..width]);
        }
        Self {
            texels: buffer,
            stride,
            width,
            height,
            is_padded: true,
        }
    }

    pub(crate) fn row(&self, y: usize) -> &'a [T] {
        &self.texels[y * self.stride..][..self.width]
    }

    /// The part in `columns` and `rows`, in whole blocks. If the tile has other texels where a
    /// block ends, `buffer` gets a copy.
    pub(crate) fn part<'b>(
        &self,
        columns: Range<usize>,
        rows: Range<usize>,
        buffer: &'b mut Vec<T>,
    ) -> Tile<'b, T>
    where
        'a: 'b,
    {
        if self.is_padded && columns.start.is_multiple_of(BLOCK) && columns.end == self.width {
            Tile {
                texels: &self.texels[rows.start * self.stride + columns.start..],
                width: columns.len(),
                height: rows.len(),
                ..*self
            }
        } else {
            Tile::build(buffer, columns.len(), rows.len(), |y, row| {
                row.copy_from_slice(&self.row(rows.start + y)[columns.clone()]);
            })
        }
    }

    /// What every other way to sample has to give for a pixel.
    #[cfg(test)]
    pub(crate) fn sample(&self, x: Position, y: Position) -> T {
        let across = |row: u32| {
            let row = self.row(row as usize);
            row[x.first as usize].mix(row[x.second as usize], x.weight)
        };
        across(y.first).mix(across(y.second), y.weight)
    }

    /// Samples a row whose positions don't follow the rows of the tile. `position` gives the
    /// fractions of the width and the height for the center of each pixel.
    pub(crate) fn sample_across(&self, row: &mut [T], position: impl Fn(usize) -> [f32; 2]) {
        // Each loop only does one kind of work, so that compilers turn all but the second into
        // SIMD code.
        const MANY: usize = 16;
        for (start, row) in (0..).step_by(MANY).zip(row.chunks_mut(MANY)) {
            let (mut across, mut down) = ([0; MANY], [0; MANY]);
            for (index, (across, down)) in across.iter_mut().zip(&mut down).enumerate() {
                let [x, y] = position(start + index);
                *across = Position::fixed(x, self.width);
                *down = Position::fixed(y, self.height);
            }
            let mut neighbors = [[T::default(); MANY]; 4];
            let [one, two, three, four] = &mut neighbors;
            for index in 0..row.len() {
                let x = Position::at(across[index], self.width);
                let y = Position::at(down[index], self.height);
                let [above, below] = [y.first, y.second].map(|y| self.row(y as usize));
                (one[index], two[index]) = (above[x.first as usize], above[x.second as usize]);
                (three[index], four[index]) = (below[x.first as usize], below[x.second as usize]);
            }
            let mut mixed = [T::default(); MANY];
            for index in 0..MANY {
                let [x, y] = [across[index], down[index]].map(|fixed| (fixed & 0xff) as u16);
                let above = one[index].mix(two[index], x);
                mixed[index] = above.mix(three[index].mix(four[index], x), y);
            }
            row.copy_from_slice(&mixed[..row.len()]);
        }
    }

    /// Does the same as a [`Scaler`] for a tile that is drawn at half its size.
    pub(crate) fn halve_row(&self, columns: Range<usize>, y: usize, row: &mut [T]) {
        let source = |y: usize| {
            let texels = &self.row(y)[columns.start * 2..columns.end * 2];
            texels.as_chunks::<2>().0
        };
        for ((texel, upper), lower) in row.iter_mut().zip(source(y * 2)).zip(source(y * 2 + 1)) {
            *texel = T::mean(*upper, *lower);
        }
    }
}

/// Draws a tile at another size, row by row.
///
/// Rows next to each other often show the same rows of the tile, so the last two of those are
/// kept, already stretched to the new width.
pub(crate) struct Scaler<T> {
    columns: Columns,
    rows: [StretchedRow<T>; 2],
}

#[derive(Default)]
struct StretchedRow<T> {
    number: Option<u32>,
    texels: Vec<T>,
}

impl<T: Texel> Scaler<T> {
    /// `columns` are the positions to sample in each row of a tile that is `width` texels wide.
    pub(crate) fn new(columns: impl Iterator<Item = Position>, width: usize) -> Self {
        Self {
            columns: Columns::new(columns, width),
            rows: Default::default(),
        }
    }

    pub(crate) fn sample_row(&mut self, tile: &Tile<'_, T>, y: Position, row: &mut [T]) {
        let [above, below] = &mut self.rows;
        if y.weight == 0 || y.first == y.second {
            if above.number == Some(y.first) {
                row.copy_from_slice(&above.texels[..row.len()]);
                return;
            }
            if below.number == Some(y.first) {
                std::mem::swap(above, below);
                row.copy_from_slice(&above.texels[..row.len()]);
                return;
            }
            if above.number.is_some_and(|n| y.first > n + 1) {
                T::mix_columns(row, tile.row(y.first as usize), &self.columns);
                return;
            }
            above.number = Some(y.first);
            above.texels.resize(row.len(), T::default());
            T::mix_columns(&mut above.texels, tile.row(y.first as usize), &self.columns);
            row.copy_from_slice(&above.texels[..row.len()]);
            return;
        }
        if below.number == Some(y.first) {
            std::mem::swap(above, below);
        }
        if above.number != Some(y.first) {
            above.number = Some(y.first);
            above.texels.resize(row.len(), T::default());
            T::mix_columns(&mut above.texels, tile.row(y.first as usize), &self.columns);
        }
        if below.number != Some(y.second) {
            below.number = Some(y.second);
            below.texels.resize(row.len(), T::default());
            T::mix_columns(
                &mut below.texels,
                tile.row(y.second as usize),
                &self.columns,
            );
        }
        T::mix_rows(row, &above.texels, &below.texels, y.weight);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifting_or_halving_columns_preserves_the_sample_weights_and_clip() {
        for width in [1, 2, 3, 7, 32, 63, 148, 367, 512] {
            for scale in [1, 2] {
                let pixels = (0..scale * width)
                    .map(|i| (i as u32).wrapping_mul(0x2916_fa83))
                    .collect::<Vec<_>>();
                for start in [0, width / 3] {
                    for offset in [0., 0.125, -0.25, 0.5, -0.5] {
                        let positions = Position::along(
                            start as i32..width as i32,
                            offset,
                            width as f32,
                            pixels.len(),
                        );
                        let columns = Columns::new(positions, pixels.len());
                        let mut row = vec![0; width - start];
                        u32::mix_columns(&mut row, &pixels, &columns);
                        for (i, pixel) in (start..width).zip(row) {
                            let position = Position::new(
                                (i as f32 + 0.5 - offset) / width as f32,
                                pixels.len(),
                            );
                            assert_eq!(
                                pixel,
                                pixels[position.first as usize]
                                    .mix(pixels[position.second as usize], position.weight)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn averaging_neighbors_rounds_each_channel_up_independently() {
        let columns = Columns::new(Position::along(0..256, 0., 256., 512), 512);
        assert!(matches!(
            columns.layout,
            PairLayout::Disjoint {
                exceptions: Some(ref exceptions)
            } if exceptions.is_empty()
        ));
        for a in 0..=255u32 {
            let mut row = [0; 256];
            let pixels = (0..=255u32)
                .flat_map(|b| {
                    [
                        (a * 0x0101_0101) ^ 0xff00_ff00,
                        (b * 0x0101_0101) ^ 0x00ff_00ff,
                    ]
                })
                .collect::<Vec<_>>();
            u32::mix_columns(&mut row, &pixels, &columns);
            for (pixel, pair) in row.iter().zip(pixels.chunks_exact(2)) {
                assert_eq!(*pixel, pair[0].mix(pair[1], 128));
            }
        }
    }

    #[test]
    fn the_mean_of_bytes_is_what_mixing_gives() {
        for upper in [[0, 0], [255, 255], [0, 255], [7, 12], [201, 100], [1, 2]] {
            for lower in [[0, 0], [255, 255], [255, 0], [9, 90], [33, 34]] {
                let across = |[one, other]: [u8; 2]| one.mix(other, 128);
                let expected = across(upper).mix(across(lower), 128);
                assert_eq!(u8::mean(upper, lower), expected, "{upper:?} {lower:?}");
            }
        }
    }

    #[test]
    fn scaling_a_tile_samples_every_pixel() {
        let texels = (0..8 * 6)
            .map(|index: u32| index.wrapping_mul(0x0b05_0b07))
            .collect::<Vec<_>>();
        let tile = Tile {
            texels: &texels,
            stride: 8,
            width: 7,
            height: 6,
            is_padded: false,
        };
        for (width, height) in [(3, 2), (7, 6), (10, 9), (30, 40), (131, 9)] {
            let along = |length: i32, texels| {
                Position::along(0..length, 0.0, length as f32, texels).collect::<Vec<_>>()
            };
            let (columns, rows) = (along(width, 7), along(height, 6));
            let mut scaler = Scaler::new(columns.iter().copied(), 7);
            let mut row = vec![0; columns.len()];
            // A row can be asked for again, or after one below it.
            for y in rows.iter().chain(rows.iter().rev()) {
                scaler.sample_row(&tile, *y, &mut row);
                let expected = columns.iter().map(|x| tile.sample(*x, *y));
                assert!(row.iter().copied().eq(expected), "{width} by {height}");
            }
        }
    }

    #[test]
    fn sampling_across_a_tile_samples_every_pixel() {
        fn check<T: Texel + PartialEq + std::fmt::Debug>(texel: impl Fn(u32) -> T) {
            let mut state = 7_u32;
            let mut fraction = || {
                state = state.wrapping_mul(0x0801_6385).wrapping_add(1);
                // Some positions are outside of the tile.
                (state >> 16) as f32 / 40000.0 - 0.3
            };
            for (width, height) in [(1, 1), (1, 6), (7, 1), (7, 6), (40, 33), (300, 20)] {
                let stride = width + 3;
                let texels = (0..(stride * height) as u32).map(&texel);
                let tile = Tile {
                    texels: &texels.collect::<Vec<_>>(),
                    stride,
                    width,
                    height,
                    is_padded: false,
                };
                for length in 0..50 {
                    let positions = std::iter::repeat_with(|| [fraction(), fraction()]);
                    let positions = positions.take(length).collect::<Vec<_>>();
                    let mut row = vec![T::default(); length];
                    tile.sample_across(&mut row, |index| {
                        positions.get(index).copied().unwrap_or_default()
                    });
                    let expected = positions.iter().map(|&[x, y]| {
                        tile.sample(Position::new(x, width), Position::new(y, height))
                    });
                    let expected = expected.collect::<Vec<_>>();
                    assert_eq!(row, expected, "{width} by {height}");
                }
            }
        }
        check(|index| index.wrapping_mul(0x9e37_79b9));
        check(|index| (index.wrapping_mul(0x9e37_79b9) >> 24) as u8);
    }

    #[test]
    fn halving_a_tile_samples_it_between_its_texels() {
        let texels = (0..8 * 6)
            .map(|index| (index * 5) as u8)
            .collect::<Vec<_>>();
        let tile = Tile {
            texels: &texels,
            stride: 8,
            width: 8,
            height: 6,
            is_padded: true,
        };
        let mut scaler = Scaler::new(Position::along(1..4, 0.0, 4.0, 8), 8);
        for (y, row) in Position::along(0..3, 0.0, 3.0, 6).enumerate() {
            let (mut halved, mut sampled) = ([0; 3], [0; 3]);
            tile.halve_row(1..4, y, &mut halved);
            scaler.sample_row(&tile, row, &mut sampled);
            assert_eq!(halved, sampled);
        }
    }

    #[test]
    fn mix_blocks_matches_per_pixel_mix_for_each_size_and_length() {
        let texels = |seed: u32| {
            let texel = |index: u32| (index ^ seed).wrapping_mul(0x9e37_79b9);
            (0..70).map(texel).collect::<Vec<_>>()
        };
        let (first, second) = (texels(0), texels(0x0b05_0b07));
        let weights = (0..70)
            .map(|index| [index * 64 % 257; 4])
            .collect::<Vec<_>>();
        for length in 0..=70 {
            let expected = (0..length)
                .map(|at| first[at].mix(second[at], weights[at][0]))
                .collect::<Vec<_>>();
            for mix in [mix_blocks::<4>, mix_blocks::<8>] {
                let mut row = vec![0; length];
                mix(&mut row, &first, &second, &weights[..length]);
                assert_eq!(row, expected);
            }
        }
    }

    #[test]
    fn mix_rows_matches_per_pixel_mix_across_all_weights_and_lengths() {
        for w in 0..=256u16 {
            for a in [0u8, 1, 127, 128, 254, 255] {
                for b in [0u8, 1, 127, 128, 254, 255] {
                    let expected = a.mix(b, w);
                    let above = [u32::from_le_bytes([a, b, a ^ 0x55, b ^ 0xaa]); 19];
                    let below = [u32::from_le_bytes([b, a, b ^ 0xaa, a ^ 0x55]); 19];
                    let mut got = [0u32; 19];
                    u32::mix_rows(&mut got, &above, &below, w);
                    let expected_pixel = above[0].mix(below[0], w);
                    assert_eq!(got[0].to_le_bytes()[0], expected, "w={w} a={a} b={b}");
                    assert!(
                        got.iter().all(|&p| p == expected_pixel),
                        "w={w} a={a} b={b}"
                    );
                }
            }
        }
    }

    #[test]
    fn halving_real_widths_uses_sparse_disjoint_exceptions_and_matches_per_pixel_mix() {
        for (src, dst) in [(1920, 960), (3840, 1920), (1440, 720), (720, 360)] {
            let pixels = (0..src)
                .map(|i| (i as u32).wrapping_mul(0x2916_fa83))
                .collect::<Vec<_>>();
            let positions =
                Position::along(0..dst as i32, 0.0, dst as f32, src).collect::<Vec<_>>();
            let columns = Columns::new(positions.iter().copied(), src);
            assert!(
                matches!(
                    columns.layout,
                    PairLayout::Disjoint {
                        exceptions: Some(ref exceptions)
                    } if !exceptions.is_empty()
                ),
                "{src}->{dst} should use sparse disjoint exceptions"
            );
            let mut row = vec![0u32; dst];
            u32::mix_columns(&mut row, &pixels, &columns);
            for (i, (&pixel, &pos)) in row.iter().zip(&positions).enumerate() {
                let expected =
                    pixels[pos.first as usize].mix(pixels[pos.second as usize], pos.weight);
                assert_eq!(pixel, expected, "{src}->{dst} column {i}");
            }
        }
    }

    #[test]
    fn disjoint_density_cutoff_and_short_buffers_match_scalar_mix() {
        let pixels = (0..16u32)
            .map(|i| i.wrapping_mul(0x2916_fa83) ^ 0x1357_2468)
            .collect::<Vec<_>>();
        let make_positions = |non_half: usize| {
            (0..8u32)
                .map(|i| Position {
                    first: i * 2,
                    second: i * 2 + 1,
                    weight: if (i as usize) < non_half { 64 } else { 128 },
                })
                .collect::<Vec<_>>()
        };

        // 1 of 8 differs (exact 1/8 cutoff): stays sparse.
        let sparse_pos = make_positions(1);
        let sparse = Columns::new(sparse_pos.iter().copied(), pixels.len());
        assert!(matches!(
            sparse.layout,
            PairLayout::Disjoint {
                exceptions: Some(ref exceptions)
            } if exceptions.len() == 1 && exceptions[0] == (0, 64)
        ));
        let mut row = vec![0u32; 8];
        u32::mix_columns(&mut row, &pixels, &sparse);
        for (i, &pos) in sparse_pos.iter().enumerate() {
            assert_eq!(
                row[i],
                pixels[pos.first as usize].mix(pixels[pos.second as usize], pos.weight)
            );
        }

        // 2 of 8 differ (> 1/8 cutoff): falls back to dense weights.
        let dense_pos = make_positions(2);
        let dense = Columns::new(dense_pos.iter().copied(), pixels.len());
        assert!(matches!(
            dense.layout,
            PairLayout::Disjoint { exceptions: None }
        ));
        u32::mix_columns(&mut row, &pixels, &dense);
        for (i, &pos) in dense_pos.iter().enumerate() {
            assert_eq!(
                row[i],
                pixels[pos.first as usize].mix(pixels[pos.second as usize], pos.weight)
            );
        }

        // Short row and short texel buffer on sparse Disjoint with an exception at the end.
        let tail_pos = (0..8u32)
            .map(|i| Position {
                first: i * 2,
                second: i * 2 + 1,
                weight: if i == 7 { 200 } else { 128 },
            })
            .collect::<Vec<_>>();
        let tail = Columns::new(tail_pos.iter().copied(), pixels.len());
        let mut short_row = vec![0u32; 4];
        u32::mix_columns(&mut short_row, &pixels, &tail);
        for i in 0..4 {
            assert_eq!(short_row[i], pixels[i * 2].mix(pixels[i * 2 + 1], 128));
        }
        let mut row_short_tex = vec![0u32; 8];
        u32::mix_columns(&mut row_short_tex, &pixels[..10], &tail);
        for i in 0..5 {
            assert_eq!(row_short_tex[i], pixels[i * 2].mix(pixels[i * 2 + 1], 128));
        }

        // Scattered fallback for 1-texel rows, out-of-range texel slices, and exact last valid pair.
        let scat_pos = [
            Position {
                first: 0,
                second: 1,
                weight: 90,
            },
            Position {
                first: 14,
                second: 15,
                weight: 170,
            },
            Position {
                first: 4,
                second: 5,
                weight: 33,
            },
        ];
        let scat = Columns::new(scat_pos.iter().copied(), pixels.len());
        assert!(matches!(scat.layout, PairLayout::Scattered));
        assert_eq!(scat.max_first, 14);
        let mut scat_row = [0u32; 3];
        u32::mix_columns(&mut scat_row, &pixels, &scat);
        for (i, &pos) in scat_pos.iter().enumerate() {
            assert_eq!(
                scat_row[i],
                pixels[pos.first as usize].mix(pixels[pos.second as usize], pos.weight)
            );
        }
        u32::mix_columns(&mut scat_row, &pixels[..6], &scat);
        for (i, &pos) in scat_pos.iter().enumerate() {
            let [a, b] = pair(&pixels[..6], pos.first);
            assert_eq!(scat_row[i], a.mix(b, pos.weight));
        }
        // Boundary: max_first == texels.len() - 1 must fall back to pair().
        u32::mix_columns(&mut scat_row, &pixels[..15], &scat);
        for (i, &pos) in scat_pos.iter().enumerate() {
            let [a, b] = pair(&pixels[..15], pos.first);
            assert_eq!(scat_row[i], a.mix(b, pos.weight));
        }
        let single_pos = [Position {
            first: 0,
            second: 0,
            weight: 0,
        }; 3];
        let single = Columns::new(single_pos.iter().copied(), 1);
        let mut single_row = [0u32; 3];
        u32::mix_columns(&mut single_row, &[0x1122_3344], &single);
        assert_eq!(single_row, [0x1122_3344; 3]);
    }

    #[test]
    fn exact_strided_and_fused_halving_scaler_match_reference() {
        for (src_w, src_h, dst_w, dst_h) in [
            (1920usize, 1080usize, 640usize, 360usize),
            (1280, 720, 640, 360),
            (1920, 1080, 384, 216),
            (63, 21, 21, 7),
        ] {
            let texels: Vec<u32> = (0..src_w * src_h)
                .map(|i| {
                    (i as u32)
                        .wrapping_mul(0x2916_fa83)
                        .wrapping_add(0x1357_9bdf)
                })
                .collect();
            let tile = Tile {
                texels: &texels,
                stride: src_w,
                width: src_w,
                height: src_h,
                is_padded: false,
            };
            let cols = Position::along(0..dst_w as i32, 0.0, dst_w as f32, src_w);
            let mut scaler = Scaler::new(cols, src_w);
            if src_w == dst_w * 3 || src_w == dst_w * 5 {
                assert!(matches!(
                    scaler.columns.layout,
                    PairLayout::Exact {
                        stride: Some((_, step)),
                        ..
                    } if step as usize == src_w / dst_w
                ));
            }
            let mut row = vec![0u32; dst_w];
            for (dy, y_pos) in
                Position::along(0..dst_h as i32, 0.0, dst_h as f32, src_h).enumerate()
            {
                scaler.sample_row(&tile, y_pos, &mut row);
                for (dx, x_pos) in
                    Position::along(0..dst_w as i32, 0.0, dst_w as f32, src_w).enumerate()
                {
                    assert_eq!(
                        row[dx],
                        tile.sample(x_pos, y_pos),
                        "{src_w}x{src_h}->{dst_w}x{dst_h} at ({dx}, {dy})"
                    );
                }
            }
        }
    }
}
