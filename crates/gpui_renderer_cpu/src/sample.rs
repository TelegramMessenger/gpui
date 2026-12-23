//! Parts of textures, and bilinear filtering with weights of 8 bits as in graphics hardware.

use std::ops::Range;

use crate::blend::{Channels, four_or_fewer, with_four};

/// What a texture is made of.
pub(crate) trait Texel: Copy + Default {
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
        let columns = columns.first.chunks(4).zip(columns.weights.chunks(4));
        for (row, (first, weights)) in row.chunks_mut(4).zip(columns) {
            let pairs = four_or_fewer(first).map(|first| pair(texels, first));
            let weights = four_or_fewer(weights);
            with_four(row, 0, |row| {
                *row = pairs.map(|[first, _]| first);
                mix_four(row, &pairs.map(|[_, second]| second), &weights);
            });
        }
    }

    fn mix_rows(row: &mut [Self], above: &[Self], below: &[Self], weight: u16) {
        let (blocks, rest) = row.as_chunks_mut::<4>();
        let (above, rest_above) = above.as_chunks::<4>();
        let (below, rest_below) = below.as_chunks::<4>();
        for ((texels, above), below) in blocks.iter_mut().zip(above).zip(below) {
            let mut bytes = above.map(u32::to_le_bytes);
            let below = below.map(u32::to_le_bytes);
            for (byte, below) in bytes
                .as_flattened_mut()
                .iter_mut()
                .zip(below.as_flattened())
            {
                *byte = byte.mix(*below, weight);
            }
            *texels = bytes.map(u32::from_le_bytes);
        }
        for ((texel, above), below) in rest.iter_mut().zip(rest_above).zip(rest_below) {
            *texel = above.mix(*below, weight);
        }
    }
}

/// Mixes each of four texels with another one.
///
/// Not inlined for the same reason as [`crate::blend::blend_weighted`].
#[inline(never)]
fn mix_four(texels: &mut [u32; 4], others: &[u32; 4], weights: &[Channels; 4]) {
    let others = others.map(u32::to_le_bytes);
    let mut bytes = texels.map(u32::to_le_bytes);
    for ((byte, other), weight) in bytes
        .as_flattened_mut()
        .iter_mut()
        .zip(others.as_flattened())
        .zip(weights.as_flattened())
    {
        *byte = byte.mix(*other, *weight);
    }
    *texels = bytes.map(u32::from_le_bytes);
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
    first: u32,
    second: u32,
    weight: u16,
}

impl Position {
    /// Samples at a fraction of an axis with `length` texels, but not past the centers of the
    /// outermost ones.
    pub(crate) fn new(fraction: f32, length: usize) -> Self {
        let last = length as f32 - 0.5;
        let fixed = ((fraction * length as f32).clamp(0.5, last) * 256.0) as i32 - 128;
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
    /// The weights of the second texels, once for each channel.
    weights: Vec<Channels>,
}

impl Columns {
    /// `width` is that of the tile.
    fn new(positions: impl Iterator<Item = Position>, width: usize) -> Self {
        let (first, weights) = positions
            .map(|position| {
                let Position {
                    first,
                    second,
                    weight,
                } = position;
                if first == second && width > 1 {
                    // The last texel is the second one of the last pair.
                    (first - 1, [256; 4])
                } else {
                    (first, [weight; 4])
                }
            })
            .unzip();
        Self { first, weights }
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

    pub(crate) fn sample(&self, x: Position, y: Position) -> T {
        let across = |row: u32| {
            let row = self.row(row as usize);
            row[x.first as usize].mix(row[x.second as usize], x.weight)
        };
        across(y.first).mix(across(y.second), y.weight)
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
        if below.number == Some(y.first) {
            std::mem::swap(above, below);
        }
        for (stretched, number) in [(&mut *above, y.first), (&mut *below, y.second)] {
            if stretched.number == Some(number) {
                continue;
            }
            stretched.number = Some(number);
            stretched.texels.resize(row.len(), T::default());
            T::mix_columns(
                &mut stretched.texels,
                tile.row(number as usize),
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
        for (width, height) in [(3, 2), (7, 6), (10, 9), (30, 40)] {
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
}
