use crate::ImageFrame;
use anyhow::{Context as _, Result, bail, ensure};
use gif::{ColorOutput, DisposalMethod};
use std::{io::Cursor, time::Duration};

/// Some errors take a few attempts to get past. Others repeat forever.
const MAX_CONSECUTIVE_ERRORS: usize = 16;

/// Composites GIF frames onto the canvas. Unlike `image::Frames`, this is `Send`, so playback
/// can continue it on any background thread.
pub(crate) struct GifFrames<B: AsRef<[u8]>> {
    decoder: Option<gif::Decoder<Cursor<B>>>,
    size: (usize, usize),
    canvas: Vec<u8>,
    max_frame_bytes: u64,
}

impl<B: AsRef<[u8]>> GifFrames<B> {
    pub(crate) fn new(bytes: B, max_frame_bytes: u64) -> Result<Self> {
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(ColorOutput::RGBA);
        let decoder = options.read_info(Cursor::new(bytes))?;
        let (width, height) = (decoder.width(), decoder.height());
        let canvas_bytes = check_canvas(width.into(), height.into(), max_frame_bytes)?;
        Ok(Self {
            decoder: Some(decoder),
            size: (width.into(), height.into()),
            canvas: vec![0; canvas_bytes],
            max_frame_bytes,
        })
    }
}

impl<B: AsRef<[u8]>> Iterator for GifFrames<B> {
    type Item = Result<ImageFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        let Self {
            decoder: decoder_slot,
            size: (canvas_width, canvas_height),
            canvas,
            max_frame_bytes,
        } = self;
        let mut errors = 0;
        loop {
            let decoder = decoder_slot.as_mut()?;
            let frame = match decoder.next_frame_info() {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    *decoder_slot = None;
                    return None;
                }
                Err(error) => {
                    errors += 1;
                    let is_last = matches!(error, gif::DecodingError::Io(_))
                        || errors >= MAX_CONSECUTIVE_ERRORS;
                    if !is_last {
                        log::debug!("Skipping invalid GIF data: {error}");
                        continue;
                    }
                    log::debug!("Ignoring the rest of a GIF due to decode error: {error}");
                    *decoder_slot = None;
                    return None;
                }
            };
            errors = 0;
            let (left, top) = (usize::from(frame.left), usize::from(frame.top));
            let (width, height) = (usize::from(frame.width), usize::from(frame.height));
            let dispose = frame.dispose;
            let delay = Duration::from_millis(u64::from(frame.delay) * 10);

            // A frame can be larger than the canvas.
            let frame_bytes = rgba_bytes(frame.width.into(), frame.height.into());
            if frame_bytes > *max_frame_bytes {
                *decoder_slot = None;
                return Some(Err(anyhow::anyhow!(
                    "GIF frame of {width}x{height} pixels exceeds the limit of \
                     {max_frame_bytes} bytes"
                )));
            }
            let mut pixels = vec![0; decoder.buffer_size()];
            if let Err(error) = decoder.read_into_buffer(&mut pixels) {
                log::debug!("Skipping GIF frame due to decode error: {error}");
                continue;
            }

            let mut output = canvas.clone();
            let visible_width = width.min(canvas_width.saturating_sub(left));
            let visible_height = height.min(canvas_height.saturating_sub(top));
            if visible_width > 0 {
                for (y, row) in pixels
                    .chunks_exact(width * 4)
                    .take(visible_height)
                    .enumerate()
                {
                    let start = ((top + y) * *canvas_width + left) * 4;
                    let range = start..start + visible_width * 4;
                    let output = &mut output[range.clone()];
                    for (target, source) in output
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(row.as_chunks::<4>().0)
                    {
                        let [red, green, blue, alpha] = *source;
                        if alpha != 0 {
                            *target = [blue, green, red, alpha];
                        }
                    }
                    match dispose {
                        DisposalMethod::Any | DisposalMethod::Keep => {
                            canvas[range].copy_from_slice(output);
                        }
                        DisposalMethod::Background => canvas[range].fill(0),
                        DisposalMethod::Previous => {}
                    }
                }
            }
            return Some(ImageFrame::from_bgra(
                *canvas_width as u32,
                *canvas_height as u32,
                output,
                delay,
            ));
        }
    }
}

pub(crate) struct WebPFrames<B: AsRef<[u8]>> {
    decoder: Option<image_webp::WebPDecoder<Cursor<B>>>,
}

impl<B: AsRef<[u8]>> WebPFrames<B> {
    pub(crate) fn new(bytes: B, max_frame_bytes: u64) -> Result<Self> {
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(bytes))?;
        ensure!(decoder.is_animated(), "WebP image is not animated");
        let (width, height) = decoder.dimensions();
        check_canvas(width, height, max_frame_bytes)?;
        decoder.set_background_color([0; 4])?;
        Ok(Self {
            decoder: Some(decoder),
        })
    }
}

impl<B: AsRef<[u8]>> Iterator for WebPFrames<B> {
    type Item = Result<ImageFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        let decoder = self.decoder.as_mut()?;
        let (width, height) = decoder.dimensions();
        let mut pixels = vec![0; decoder.output_buffer_size()?];
        let delay = match decoder.read_frame(&mut pixels) {
            Ok(delay) => Duration::from_millis(delay.into()),
            Err(error) => {
                if !matches!(error, image_webp::DecodingError::NoMoreFrames) {
                    log::debug!("Ignoring the rest of a WebP due to decode error: {error}");
                }
                self.decoder = None;
                return None;
            }
        };
        let pixels = if decoder.has_alpha() {
            for [red, _, blue, _] in pixels.as_chunks_mut::<4>().0 {
                std::mem::swap(red, blue);
            }
            pixels
        } else {
            pixels
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[red, green, blue]| [blue, green, red, 255])
                .collect()
        };
        Some(ImageFrame::from_bgra(width, height, pixels, delay))
    }
}

pub(crate) fn rgba_bytes(width: u32, height: u32) -> u64 {
    (u64::from(width) * u64::from(height)).saturating_mul(4)
}

fn check_canvas(width: u32, height: u32, max_frame_bytes: u64) -> Result<usize> {
    ensure!(width > 0 && height > 0, "animation has an empty canvas");
    let bytes = rgba_bytes(width, height);
    if bytes > max_frame_bytes {
        bail!(
            "animation frame of {width}x{height} pixels needs {bytes} bytes to decode, \
             which exceeds the limit of {max_frame_bytes} bytes"
        );
    }
    usize::try_from(bytes).context("animation frame is too large")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::AnimationDecoder as _;

    fn gif(frames: &[(u16, u16, u16, u16, DisposalMethod, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
        let mut encoder = gif::Encoder::new(&mut bytes, 4, 3, &palette).unwrap();
        for (index, (left, top, width, height, dispose, pixels)) in frames.iter().enumerate() {
            encoder
                .write_frame(&gif::Frame {
                    left: *left,
                    top: *top,
                    width: *width,
                    height: *height,
                    dispose: *dispose,
                    delay: index as u16 + 1,
                    transparent: Some(0),
                    buffer: (*pixels).into(),
                    ..Default::default()
                })
                .unwrap();
        }
        drop(encoder);
        bytes
    }

    /// The frames the `image` crate finds, or `None` for each error. Some errors repeat forever.
    fn expected_frames(bytes: &[u8]) -> Option<Vec<Option<(Duration, Vec<u8>)>>> {
        let frames = image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
            .ok()?
            .into_frames()
            .take(64)
            .map(|frame| {
                let frame = frame.ok()?;
                let delay = frame.delay().into();
                let mut pixels = frame.into_buffer().into_raw();
                for [red, _, blue, _] in pixels.as_chunks_mut::<4>().0 {
                    std::mem::swap(red, blue);
                }
                Some((delay, pixels))
            })
            .collect();
        Some(frames)
    }

    fn actual_frames(bytes: &[u8]) -> Option<Vec<(Duration, Vec<u8>)>> {
        let frames = GifFrames::new(bytes, u64::MAX)
            .ok()?
            .map(|frame| {
                let ImageFrame { image, delay } = frame.unwrap();
                (delay, image.into_bytes())
            })
            .collect();
        Some(frames)
    }

    fn assert_matches_image_crate(bytes: &[u8]) {
        let expected = expected_frames(bytes).unwrap();
        let expected = expected.into_iter().map(Option::unwrap).collect::<Vec<_>>();
        assert!(expected.len() > 1);
        assert_eq!(actual_frames(bytes), Some(expected));
    }

    /// Frames after damaged data still play if the `image` crate recovers them.
    #[test]
    fn damaged_gifs_keep_the_frames_the_image_crate_finds() {
        let full = [1, 2, 3, 0, 3, 2, 1, 0, 1, 1, 2, 2];
        let intact = gif(&[
            (0, 0, 4, 3, DisposalMethod::Keep, &full),
            (1, 1, 2, 2, DisposalMethod::Background, &[0, 3, 2, 0]),
            (0, 0, 4, 3, DisposalMethod::Previous, &full),
            (0, 0, 1, 1, DisposalMethod::Keep, &[2]),
        ]);
        let mut recovered = 0;
        for position in 13..intact.len() {
            for value in [0, 1, 2, 0x21, 0x2C, 0x3B, 0x7F, 0xFF] {
                let mut bytes = intact.clone();
                bytes[position] = value;
                let found = expected_frames(&bytes);
                let expected = found
                    .as_ref()
                    .map(|found| found.iter().flatten().cloned().collect::<Vec<_>>());
                assert_eq!(
                    actual_frames(&bytes),
                    expected,
                    "byte {position} set to {value}"
                );
                let found = found.unwrap_or_default();
                recovered += usize::from(
                    found
                        .iter()
                        .skip_while(|frame| frame.is_some())
                        .any(Option::is_some),
                );
            }
        }
        assert!(recovered > 0);
    }

    #[test]
    fn gif_compositing_matches_the_image_crate() {
        let full = [1, 2, 3, 0, 3, 2, 1, 0, 1, 1, 2, 2];
        for dispose in [
            DisposalMethod::Any,
            DisposalMethod::Keep,
            DisposalMethod::Background,
            DisposalMethod::Previous,
        ] {
            assert_matches_image_crate(&gif(&[
                (0, 0, 4, 3, DisposalMethod::Keep, &full),
                (1, 1, 2, 2, dispose, &[0, 3, 2, 0]),
                (0, 0, 4, 3, dispose, &[0; 12]),
                (3, 2, 3, 2, dispose, &[1, 2, 3, 1, 2, 3]),
                (9, 9, 1, 1, dispose, &[1]),
                (0, 0, 1, 1, DisposalMethod::Keep, &[0]),
            ]));
        }
    }
}
