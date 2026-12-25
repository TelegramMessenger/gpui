//! Decodes GIF and WebP animations one frame at a time. The frame iterators of the `image` crate
//! can't move between background tasks, so this uses the decoders behind them.

use super::{
    AnimationPlayer, EncodedAnimation,
    image_adapter::{MAX_CONSECUTIVE_FRAME_ERRORS, frame_delay, rgba_bytes},
};
use crate::ImageFrame;
use anyhow::{Context as _, Result};
use gif::{ColorOutput, DecodeOptions, DisposalMethod};
use image_webp::WebPDecoder;
use parking_lot::Mutex;
use std::{
    io::Cursor,
    sync::{Arc, OnceLock},
    time::Duration,
};

/// An animation whose decoded frames take more than this together is decoded while it plays.
pub(super) const MAX_DECODED_ANIMATION_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(super) enum AnimationFormat {
    Gif,
    WebP,
}

impl AnimationFormat {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Gif => "GIF",
            Self::WebP => "WebP",
        }
    }
}

pub(super) struct LongAnimation {
    source: AnimationSource,
    delays: Vec<Duration>,
    /// The first frame, and those that were read by their index.
    frames: Box<[OnceLock<ImageFrame>]>,
    /// Fills `frames` in order until no other frame can be decoded.
    player: Mutex<Option<Player>>,
}

impl LongAnimation {
    /// Returns `None` if the decoded frames fit into `max_decoded_bytes`, or if none of them can
    /// be decoded within `max_frame_bytes`.
    pub(super) fn new(
        format: AnimationFormat,
        bytes: &[u8],
        (width, height): (u32, u32),
        max_frame_bytes: u64,
        max_decoded_bytes: u64,
    ) -> Option<Self> {
        let delays = match format {
            AnimationFormat::Gif => gif_delays(bytes, max_frame_bytes)?,
            AnimationFormat::WebP => webp_delays(bytes),
        };
        let decoded_bytes = rgba_bytes(width, height).saturating_mul(delays.len() as u64);
        if delays.len() < 2 || decoded_bytes <= max_decoded_bytes {
            return None;
        }

        let source = AnimationSource {
            format,
            bytes: bytes.into(),
            max_frame_bytes,
        };
        let first = source.first_frame()?;
        let frames = std::iter::once(OnceLock::from(first))
            .chain(delays.iter().skip(1).map(|_| OnceLock::new()))
            .collect();
        Some(Self {
            player: Mutex::new(Some(Player::new(source.clone()))),
            source,
            delays,
            frames,
        })
    }
}

impl EncodedAnimation for LongAnimation {
    fn delays(&self) -> &[Duration] {
        &self.delays
    }

    fn frame(&self, index: usize) -> Option<&ImageFrame> {
        if let Some(frame) = self.frames.get(index)?.get() {
            return Some(frame);
        }
        let mut player = self.player.lock();
        let mut previous = self.frames.first()?.get()?;
        for frame in &self.frames[1..=index] {
            previous = frame.get_or_init(|| {
                let next = player
                    .as_mut()
                    .and_then(|player| player.next_frame(Vec::new()));
                if next.is_none() {
                    *player = None;
                }
                // `delays` also counts damaged frames.
                next.unwrap_or_else(|| previous.clone())
            });
        }
        Some(previous)
    }

    fn play(&self) -> Box<dyn AnimationPlayer> {
        Box::new(Player::new(self.source.clone()))
    }
}

struct Player {
    source: AnimationSource,
    /// `None` before the first frame.
    decoder: Option<FrameDecoder>,
    canvas: Vec<u8>,
    drawn: Vec<u8>,
    spare_output: Vec<u8>,
}

impl Player {
    fn new(source: AnimationSource) -> Self {
        Self {
            source,
            decoder: None,
            canvas: Vec::new(),
            drawn: Vec::new(),
            spare_output: Vec::new(),
        }
    }
}

impl AnimationPlayer for Player {
    fn next_frame(&mut self, output: Vec<u8>) -> Option<ImageFrame> {
        let mut output = if output.is_empty() {
            std::mem::take(&mut self.spare_output)
        } else {
            output
        };
        let frame = match &mut self.decoder {
            Some(decoder) => decoder.next_frame(&mut self.canvas, &mut self.drawn, &mut output),
            None => {
                let mut decoder = self.source.open()?;
                if let FrameDecoder::Gif { canvas_len, .. } = &decoder {
                    self.canvas.resize(*canvas_len, 0);
                    self.canvas.fill(0);
                }
                // Later frames are drawn over the first one.
                decoder.discard_next_frame(&mut self.canvas, &mut self.drawn, &mut output)?;
                self.decoder = Some(decoder);
                self.decoder
                    .as_mut()?
                    .next_frame(&mut self.canvas, &mut self.drawn, &mut output)
            }
        };
        if frame.is_none() {
            self.decoder = None;
            self.spare_output = output;
        }
        frame
    }
}

#[derive(Clone)]
struct AnimationSource {
    format: AnimationFormat,
    bytes: Arc<[u8]>,
    max_frame_bytes: u64,
}

impl AnimationSource {
    fn first_frame(&self) -> Option<ImageFrame> {
        let mut decoder = self.open()?;
        let mut canvas = Vec::new();
        if let FrameDecoder::Gif { canvas_len, .. } = &decoder {
            canvas.resize(*canvas_len, 0);
        }
        decoder.next_frame(&mut canvas, &mut Vec::new(), &mut Vec::new())
    }

    fn open(&self) -> Option<FrameDecoder> {
        let bytes = Cursor::new(self.bytes.clone());
        match self.format {
            AnimationFormat::Gif => {
                let mut options = DecodeOptions::new();
                options.set_color_output(ColorOutput::RGBA);
                let reader = options.read_info(bytes).ok()?;
                let canvas_len = usize::from(reader.width()) * usize::from(reader.height()) * 4;
                Some(FrameDecoder::Gif {
                    reader: Box::new(reader),
                    canvas_len,
                    max_frame_bytes: self.max_frame_bytes,
                })
            }
            AnimationFormat::WebP => {
                let mut reader = WebPDecoder::new(bytes).ok()?;
                reader.set_background_color([0; 4]).ok()?;
                Some(FrameDecoder::WebP(Box::new(reader)))
            }
        }
    }
}

enum FrameDecoder {
    Gif {
        reader: Box<gif::Decoder<Cursor<Arc<[u8]>>>>,
        canvas_len: usize,
        max_frame_bytes: u64,
    },
    WebP(Box<WebPDecoder<Cursor<Arc<[u8]>>>>),
}

impl FrameDecoder {
    fn discard_next_frame(
        &mut self,
        canvas: &mut Vec<u8>,
        drawn: &mut Vec<u8>,
        output: &mut Vec<u8>,
    ) -> Option<()> {
        match self {
            Self::Gif {
                reader,
                max_frame_bytes,
                ..
            } => {
                for _ in 0..MAX_CONSECUTIVE_FRAME_ERRORS {
                    match discard_gif_frame(reader, canvas, drawn, *max_frame_bytes) {
                        Ok(frame) => return frame,
                        Err(error) => {
                            log::debug!("Skipping GIF frame due to decode error: {error}")
                        }
                    }
                }
                None
            }
            Self::WebP(reader) => {
                let len = reader.output_buffer_size()?;
                output.resize(len, 0);
                reader.read_frame(output).ok()?;
                Some(())
            }
        }
    }

    /// Returns the next frame that can be decoded.
    fn next_frame(
        &mut self,
        canvas: &mut Vec<u8>,
        drawn: &mut Vec<u8>,
        output: &mut Vec<u8>,
    ) -> Option<ImageFrame> {
        match self {
            Self::Gif {
                reader,
                canvas_len: _,
                max_frame_bytes,
            } => {
                for _ in 0..MAX_CONSECUTIVE_FRAME_ERRORS {
                    match next_gif_frame(reader, canvas, drawn, output, *max_frame_bytes) {
                        Ok(frame) => return frame,
                        Err(error) => {
                            log::debug!("Skipping GIF frame due to decode error: {error}");
                        }
                    }
                }
                None
            }
            // This decoder can't get past a damaged frame.
            Self::WebP(reader) => next_webp_frame(reader, output)
                .inspect_err(|error| log::debug!("Ending WebP early due to decode error: {error}"))
                .ok()
                .flatten(),
        }
    }
}

/// Draws a frame like the `image` crate does.
fn next_gif_frame(
    reader: &mut gif::Decoder<Cursor<Arc<[u8]>>>,
    canvas: &mut Vec<u8>,
    drawn: &mut Vec<u8>,
    output: &mut Vec<u8>,
    max_frame_bytes: u64,
) -> Result<Option<ImageFrame>> {
    let (canvas_width, canvas_height) = (reader.width(), reader.height());
    let Some(info) = reader.next_frame_info()? else {
        return Ok(None);
    };
    anyhow::ensure!(
        rgba_bytes(info.width.into(), info.height.into()) <= max_frame_bytes,
        "the frame is too large"
    );
    let (left, top) = (usize::from(info.left), usize::from(info.top));
    let width = usize::from(info.width);
    let (dispose, delay) = (info.dispose, gif_delay(info.delay));
    // Pixels whose color isn't in the palette stay transparent.
    drawn.resize(reader.buffer_size(), 0);
    drawn.fill(0);
    reader.read_into_buffer(drawn)?;

    output.clear();
    output.extend_from_slice(canvas);
    let row_len = usize::from(canvas_width);
    let columns = left.min(row_len)..(left + width).min(row_len);
    let rows = canvas
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(row_len)
        .zip(output.as_chunks_mut::<4>().0.chunks_exact_mut(row_len))
        .skip(top);
    let drawn_rows = drawn.as_chunks::<4>().0.chunks_exact(width.max(1));
    for ((canvas, picture), drawn) in rows.zip(drawn_rows) {
        let pixels = canvas[columns.clone()]
            .iter_mut()
            .zip(&mut picture[columns.clone()]);
        for ((kept, shown), &[red, green, blue, alpha]) in pixels.zip(drawn) {
            if alpha != 0 {
                *shown = [blue, green, red, alpha];
            }
            match dispose {
                DisposalMethod::Any | DisposalMethod::Keep => *kept = *shown,
                DisposalMethod::Background => *kept = [0; 4],
                DisposalMethod::Previous => {}
            }
        }
    }
    ImageFrame::from_bgra(
        canvas_width.into(),
        canvas_height.into(),
        std::mem::take(output),
        delay,
    )
    .map(Some)
}

fn discard_gif_frame(
    reader: &mut gif::Decoder<Cursor<Arc<[u8]>>>,
    canvas: &mut Vec<u8>,
    drawn: &mut Vec<u8>,
    max_frame_bytes: u64,
) -> Result<Option<()>> {
    let canvas_width = reader.width();
    let Some(info) = reader.next_frame_info()? else {
        return Ok(None);
    };
    anyhow::ensure!(
        rgba_bytes(info.width.into(), info.height.into()) <= max_frame_bytes,
        "the frame is too large"
    );
    let left = usize::from(info.left);
    let top = usize::from(info.top);
    let width = usize::from(info.width);
    let dispose = info.dispose;
    drawn.resize(reader.buffer_size(), 0);
    drawn.fill(0);
    reader.read_into_buffer(drawn)?;

    let row_len = usize::from(canvas_width);
    let columns = left.min(row_len)..(left + width).min(row_len);
    let drawn_rows = drawn.as_chunks::<4>().0.chunks_exact(width.max(1));
    for (canvas_row, drawn_row) in canvas
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(row_len)
        .skip(top)
        .zip(drawn_rows)
    {
        for (kept, &[red, green, blue, alpha]) in
            canvas_row[columns.clone()].iter_mut().zip(drawn_row)
        {
            if alpha != 0 {
                match dispose {
                    DisposalMethod::Any | DisposalMethod::Keep => *kept = [blue, green, red, alpha],
                    DisposalMethod::Background => *kept = [0; 4],
                    DisposalMethod::Previous => {}
                }
            }
        }
    }
    Ok(Some(()))
}

fn next_webp_frame(
    reader: &mut WebPDecoder<Cursor<Arc<[u8]>>>,
    output: &mut Vec<u8>,
) -> Result<Option<ImageFrame>> {
    let (width, height) = reader.dimensions();
    let len = reader
        .output_buffer_size()
        .context("the frame is too large")?;
    output.resize(len, 0);
    let delay = match reader.read_frame(output) {
        Ok(delay) => frame_delay(Duration::from_millis(delay.into())),
        Err(image_webp::DecodingError::NoMoreFrames) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if reader.has_alpha() {
        for [red, _, blue, _] in output.as_chunks_mut::<4>().0 {
            std::mem::swap(red, blue);
        }
    } else {
        let rgb_len = len;
        let rgba_len = rgb_len / 3 * 4;
        output.reserve(rgba_len.saturating_sub(output.capacity()));
        output.resize(rgba_len, 0);
        for index in (0..rgb_len / 3).rev() {
            let red = output[index * 3];
            let green = output[index * 3 + 1];
            let blue = output[index * 3 + 2];
            output[index * 4..index * 4 + 4].copy_from_slice(&[blue, green, red, 255]);
        }
    }
    ImageFrame::from_bgra(width, height, std::mem::take(output), delay).map(Some)
}

fn gif_delay(hundredths: u16) -> Duration {
    frame_delay(Duration::from_millis(u64::from(hundredths) * 10))
}

/// Reads how long each frame is shown without decoding any pixels. Returns `None` if a frame
/// takes more than `max_frame_bytes`.
fn gif_delays(bytes: &[u8], max_frame_bytes: u64) -> Option<Vec<Duration>> {
    let mut options = DecodeOptions::new();
    options.skip_frame_decoding(true);
    let mut reader = options.read_info(bytes).ok()?;
    let mut delays = Vec::new();
    let mut consecutive_errors = 0;
    while consecutive_errors < MAX_CONSECUTIVE_FRAME_ERRORS {
        match reader.next_frame_info() {
            Ok(Some(frame)) => {
                if rgba_bytes(frame.width.into(), frame.height.into()) > max_frame_bytes {
                    return None;
                }
                consecutive_errors = 0;
                delays.push(gif_delay(frame.delay));
            }
            Ok(None) => break,
            Err(_) => consecutive_errors += 1,
        }
    }
    Some(delays)
}

/// Reads how long each frame is shown from the headers of the `ANMF` chunks.
fn webp_delays(bytes: &[u8]) -> Vec<Duration> {
    let mut delays = Vec::new();
    let mut chunks = bytes.get(12..).unwrap_or_default();
    while let Some((&[a, b, c, d, len @ ..], rest)) = chunks.split_first_chunk::<8>() {
        if [a, b, c, d] == *b"ANMF"
            && let Some(&[low, middle, high]) = rest.get(12..15)
        {
            let millis = u32::from_le_bytes([low, middle, high, 0]);
            delays.push(frame_delay(Duration::from_millis(millis.into())));
        }
        // Chunks are padded to an even length.
        let len = u32::from_le_bytes(len) as usize;
        chunks = rest.get(len.saturating_add(len % 2)..).unwrap_or_default();
    }
    delays
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DefaultImageDecoder, DevicePixels, ImageDecodeLimits, ImageDecoder as _, RenderImage, size,
    };
    use gif::DisposalMethod::{Any, Background, Keep, Previous};
    use image_webp::{ColorType, WebPEncoder};

    /// Left, top, width, height, and what happens to the frame before the next one is drawn.
    const GIF_FRAMES: [(u16, u16, u16, u16, DisposalMethod); 8] = [
        (0, 0, 6, 4, Keep),
        (1, 1, 3, 2, Background),
        (2, 0, 3, 4, Previous),
        // These two are partly and fully outside of the canvas.
        (3, 2, 9, 9, Any),
        (7, 7, 2, 2, Background),
        (0, 1, 2, 3, Background),
        (0, 0, 6, 4, Previous),
        (5, 3, 1, 1, Keep),
    ];

    /// Like [`GIF_FRAMES`], but with flags: 1 clears the frame, and 2 draws without blending.
    const WEBP_FRAMES: [(u8, u8, u8, u8, u8); 5] = [
        (0, 0, 6, 4, 0),
        (2, 2, 3, 2, 1),
        (0, 0, 4, 4, 2),
        (4, 0, 2, 3, 3),
        (0, 2, 6, 1, 0),
    ];

    fn encode_gif(
        (width, height): (u16, u16),
        frames: &[(u16, u16, u16, u16, DisposalMethod)],
    ) -> Vec<u8> {
        let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let mut bytes = Vec::new();
        let mut encoder =
            gif::Encoder::new(&mut bytes, width, height, &palette).expect("GIF header");
        for (ix, &(left, top, width, height, dispose)) in frames.iter().enumerate() {
            let pixels = 0..usize::from(width) * usize::from(height);
            let frame = gif::Frame {
                delay: ix as u16 * 4,
                dispose,
                transparent: Some(0),
                top,
                left,
                width,
                height,
                interlaced: ix % 2 == 1,
                buffer: pixels.map(|pixel| ((pixel + ix) % 4) as u8).collect(),
                ..gif::Frame::default()
            };
            encoder.write_frame(&frame).expect("GIF frame");
        }
        drop(encoder);
        bytes
    }

    fn encode_webp(has_alpha: bool) -> Vec<u8> {
        fn chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let len = (data.len() as u32).to_le_bytes();
            let mut chunk = [name.as_slice(), &len, data].concat();
            chunk.resize(chunk.len().next_multiple_of(2), 0);
            chunk
        }

        let flags = if has_alpha { 0x12 } else { 0x02 };
        let mut chunks = chunk(b"VP8X", &[flags, 0, 0, 0, 5, 0, 0, 3, 0, 0]);
        chunks.extend(chunk(b"ANIM", &[0; 6]));
        for (ix, &(left, top, width, height, flags)) in (0_u8..).zip(&WEBP_FRAMES) {
            let pixels = (0..width * height)
                .flat_map(|pixel| [ix * 50, pixel * 10, 200, pixel % 4 * 85])
                .collect::<Vec<_>>();
            let mut picture = Vec::new();
            WebPEncoder::new(&mut picture)
                .encode(&pixels, width.into(), height.into(), ColorType::Rgba8)
                .expect("WebP picture");
            let mut frame = Vec::new();
            for number in [left / 2, top / 2, width - 1, height - 1, ix * 40] {
                frame.extend([number, 0, 0]);
            }
            frame.push(flags);
            frame.extend(&picture[12..]);
            chunks.extend(chunk(b"ANMF", &frame));
        }
        let mut contents = b"WEBP".to_vec();
        contents.extend(chunks);
        chunk(b"RIFF", &contents)
    }

    fn decode(bytes: &[u8]) -> RenderImage {
        DefaultImageDecoder
            .decode(bytes, None, ImageDecodeLimits::default())
            .expect("the image should decode")
            .expect("the format should be known")
    }

    /// Compares an animation with the frames of a short one, which are decoded at once.
    fn assert_plays(animation: &LongAnimation, expected: &RenderImage) {
        let mut player = animation.play();
        for _ in 0..2 {
            for index in 1..expected.frame_count() {
                let frame = player.next_frame(Vec::new()).expect("another frame");
                assert_eq!(Some(frame.as_bytes()), expected.as_bytes(index));
                assert_eq!(frame.delay, expected.frame_duration(index));
            }
            assert!(player.next_frame(Vec::new()).is_none());
        }
        let mut later_frames = animation.frames.iter().skip(1);
        assert!(later_frames.all(|frame| frame.get().is_none()));

        for index in (0..expected.frame_count().min(animation.delays.len())).rev() {
            let frame = animation.frame(index).expect("a frame");
            assert_eq!(Some(frame.as_bytes()), expected.as_bytes(index));
        }
    }

    #[test]
    fn long_animations_show_the_same_frames_as_short_ones() {
        for (format, bytes) in [
            (AnimationFormat::Gif, encode_gif((6, 4), &GIF_FRAMES)),
            (AnimationFormat::WebP, encode_webp(true)),
            (AnimationFormat::WebP, encode_webp(false)),
        ] {
            let expected = decode(&bytes);
            assert!(expected.play().is_none());
            let animation =
                LongAnimation::new(format, &bytes, (6, 4), u64::MAX, 0).expect("an animation");
            let delays = (0..expected.frame_count()).map(|index| expected.frame_duration(index));
            assert!(delays.eq(animation.delays.iter().copied()));
            assert_plays(&animation, &expected);
            assert!(animation.frame(expected.frame_count()).is_none());
        }
    }

    #[test]
    fn damaged_animations_play_the_frames_that_decode() {
        let gif = encode_gif((6, 4), &GIF_FRAMES);
        let webp = encode_webp(true);
        let cut_gifs = (0..gif.len()).map(|len| (AnimationFormat::Gif, gif[..len].to_vec()));
        let cut_webps = (0..webp.len()).map(|len| (AnimationFormat::WebP, webp[..len].to_vec()));
        // The canvas size comes first, and has to stay small.
        let changed_gifs = (10..gif.len()).map(|ix| {
            let mut bytes = gif.clone();
            bytes[ix] ^= 0xff;
            (AnimationFormat::Gif, bytes)
        });
        let mut played = 0;
        for (format, bytes) in cut_gifs.chain(cut_webps).chain(changed_gifs) {
            if let Some(animation) = LongAnimation::new(format, &bytes, (6, 4), u64::MAX, 0) {
                assert_plays(&animation, &decode(&bytes));
                played += 1;
            }
        }
        assert!(played > gif.len());
    }

    #[test]
    fn only_long_animations_stay_encoded() {
        // The decoded frames take 4 MiB each.
        for (frame_count, stays_encoded) in [(5, false), (6, true)] {
            let frames = vec![(0, 0, 1, 1, Keep); frame_count];
            let image = decode(&encode_gif((1024, 1024), &frames));
            assert_eq!(image.play().is_some(), stays_encoded);
            assert_eq!(image.frame_count(), frame_count);
            assert_eq!(image.frame_duration(3), Duration::from_millis(120));

            let last = frame_count - 1;
            assert_eq!(
                image.size(last),
                size(DevicePixels(1024), DevicePixels(1024))
            );
            assert_eq!(image.as_bytes(last).map(<[u8]>::len), Some(4 << 20));
            assert_eq!(
                image.size(frame_count),
                size(DevicePixels(0), DevicePixels(0))
            );
            assert!(image.as_bytes(frame_count).is_none());
        }
    }

    #[test]
    fn long_animation_with_a_frame_over_the_limit_is_rejected() {
        let mut frames = [(0, 0, 1, 1, Keep); 6];
        frames[1] = (0, 0, 1025, 1025, Keep);
        let limits = ImageDecodeLimits {
            max_image_bytes: 0,
            max_frame_bytes: 4 << 20,
        };
        let error = DefaultImageDecoder
            .decode(&encode_gif((1024, 1024), &frames), None, limits)
            .expect_err("the second frame is too large");
        assert!(error.to_string().contains("exceeds the limit"), "{error}");
    }
}
