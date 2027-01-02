gpui: GIF and animated WebP images over 20 MiB decoded no longer keep every frame in memory. `img` decodes them during playback, and all copies of one of these images play in sync. `RenderImage::frame_count` is deprecated. [Update code that reads frames by index](#migration).

## Read frames of large animations

If you only show images with `img`, you don't need to change anything.

This affects every `RenderImage` from the built-in decoder, including those from `Image::to_image_data` and clipboard images. For a streamed animation, `as_bytes`, `size`, `frame_duration` and `Window::paint_image` only know the first frame, at index 0. `paint_image` panics for other indices, as it does for any invalid index.

Replace `RenderImage::frame_count`, which returns 1 for a streamed animation. To check for an animation, use `is_animated`:

```rust
// Before
let animated = image.frame_count() > 1;
// After
let animated = image.is_animated();
```

To read the frames, for example to export them or to add up their size for a cache, match on `frames`:

```rust
match image.frames() {
    RenderImageFrames::Retained(frames) => export(frames),
    RenderImageFrames::Streamed { first } => export_still(first),
}
```

If a custom element plays frames itself with `Window::paint_image`, it can only show the first frame of these images. If it loops over `frame_count`, it still compiles but stands still. To only play the animation, give the element an `img` with an `id` as a child, and lay it out and paint it there. To choose which frame to show, for example to scrub or step through them, keep every frame.

To keep every frame in memory as before, wrap the built-in decoder. A single large GIF can then use several gigabytes.

```rust
struct KeepEveryFrame;

impl ImageDecoder for KeepEveryFrame {
    fn decode(
        &self,
        bytes: &[u8],
        format: Option<&ImageFormat>,
        limits: ImageDecodeLimits,
    ) -> anyhow::Result<Option<RenderImage>> {
        let limits = ImageDecodeLimits {
            max_retained_animation_bytes: u64::MAX,
            ..limits
        };
        DefaultImageDecoder.decode(bytes, format, limits)
    }

    fn formats(&self) -> &[ImageFormat] {
        DefaultImageDecoder.formats()
    }

    fn extensions(&self) -> &'static [&'static str] {
        DefaultImageDecoder.extensions()
    }
}
```

To do this for one image, decode it with the wrapper and pass the result to `Window::paint_image`:

```rust
let image = Image::from_bytes(ImageFormat::GIF, bytes);
let image = image.to_image_data_with(cx.svg_renderer(), &KeepEveryFrame)?;
```

To do this for every image, pass `Arc::new(KeepEveryFrame)` to `Application::with_image_decoder`.
