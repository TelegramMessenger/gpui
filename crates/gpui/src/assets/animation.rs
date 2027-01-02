use crate::{BackgroundExecutor, DevicePixels, ImageFrame, Priority, Size, WindowId};
use anyhow::{Result, ensure};
use gpui_scheduler::Instant;
use std::{
    collections::VecDeque,
    mem,
    sync::{Arc, Weak},
    time::Duration,
};

// The browser's main thread can't park while a worker holds the lock.
cfg_select! {
    target_family = "wasm" => {
        use spin::Mutex;
    }
    _ => {
        use parking_lot::Mutex;
    }
}

const MAX_BUFFERED_BYTES: usize = 20 * 1024 * 1024;
const MAX_BUFFERED_FRAMES: usize = 4;

/// How long an animation can go without being painted before its decoder is freed. This starts
/// after the frame on screen ends, because nothing paints it again until then.
const RELEASE_DELAY: Duration = Duration::from_secs(10);

type FrameIterator = Box<dyn Iterator<Item = Result<ImageFrame>> + Send>;
type OpenFrames = Arc<dyn Fn() -> Result<FrameIterator> + Send + Sync>;

#[derive(Clone, Copy)]
pub(crate) enum PlaybackMode {
    Playing,
    Paused,
}

/// Identifies one draw of a window, in which an animation advances at most once. Otherwise a
/// later copy of the image could skip the frame that an earlier copy is about to show.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrawId {
    pub(crate) window: WindowId,
    pub(crate) frame: u64,
}

#[derive(Clone)]
pub(crate) struct StreamedFrame {
    /// Position of the frame within one pass over the animation.
    pub(crate) index: usize,
    /// How many passes follow this one, or `None` without a limit.
    repeats_left: Option<u32>,
    pub(crate) frame: Arc<ImageFrame>,
}

pub(crate) struct PlaybackPosition {
    /// The frame to paint, or `None` for the image's first frame.
    pub(crate) frame: Option<StreamedFrame>,
    /// When to paint again, which has passed if the next frame is late. `None` if the animation
    /// is paused or can't continue.
    pub(crate) frame_end: Option<Instant>,
}

/// An animation decoded during playback. Every element that shows it shares one playhead.
pub(crate) struct AnimationStream {
    open: OpenFrames,
    frame_size: Size<DevicePixels>,
    first_delay: Duration,
    buffered_frames: usize,
    /// How many passes follow the first one, or `None` without a limit.
    pub(super) repeat_count: Option<u32>,
    playback: Arc<Mutex<Playback>>,
}

impl AnimationStream {
    pub(crate) fn new<I>(
        first_frame: &ImageFrame,
        open: impl Fn() -> Result<I> + Send + Sync + 'static,
    ) -> Self
    where
        I: Iterator<Item = Result<ImageFrame>> + Send + 'static,
    {
        Self {
            open: Arc::new(move || Ok(Box::new(open()?) as FrameIterator)),
            frame_size: first_frame.size(),
            first_delay: first_frame.delay,
            buffered_frames: buffered_frames(first_frame.as_bytes().len()),
            repeat_count: None,
            playback: Arc::default(),
        }
    }

    /// Moves to the next frame if it is due and decoded, and decodes ahead in the background.
    pub(crate) fn advance(
        &self,
        mode: PlaybackMode,
        draw: DrawId,
        executor: &BackgroundExecutor,
    ) -> PlaybackPosition {
        let now = executor.now();
        let mut playback = self.playback.lock();
        let Playback { shown, active } = &mut *playback;
        match mode {
            PlaybackMode::Playing => {}
            PlaybackMode::Paused => {
                if let Some(active) = active {
                    active.last_used = now;
                }
                return PlaybackPosition {
                    frame: shown.as_ref().and_then(|shown| shown.frame.clone()),
                    frame_end: None,
                };
            }
        }

        let shown = shown.get_or_insert(ShownFrame {
            frame: None,
            end: now.checked_add(self.first_delay),
        });
        let active = active.get_or_insert_with(|| {
            executor
                .spawn(release_when_unused(
                    Arc::downgrade(&self.playback),
                    executor.clone(),
                ))
                .detach();
            ActivePlayback {
                last_used: now,
                last_draw: None,
                upcoming: VecDeque::new(),
                decoder: Decoder::Ready(LoopingFrames {
                    open: self.open.clone(),
                    frame_size: self.frame_size,
                    frames: None,
                    next_index: 0,
                    resume_at: shown.frame.as_ref().map_or(0, |frame| frame.index + 1),
                    repeats_left: shown
                        .frame
                        .as_ref()
                        .map_or(self.repeat_count, |frame| frame.repeats_left),
                    reported_error: false,
                }),
            }
        });
        active.last_used = now;
        if active.last_draw.replace(draw) != Some(draw) {
            shown.replace_if_due(&mut active.upcoming, now);
        }

        if active.upcoming.len() < self.buffered_frames {
            match mem::replace(&mut active.decoder, Decoder::Running) {
                Decoder::Ready(frames) => decode_ahead(
                    frames,
                    Arc::downgrade(&self.playback),
                    self.buffered_frames,
                    executor.clone(),
                ),
                decoder @ (Decoder::Running | Decoder::Finished | Decoder::Ended) => {
                    active.decoder = decoder;
                }
            }
        }
        let frame_end = match active.decoder {
            Decoder::Finished | Decoder::Ended if active.upcoming.is_empty() => None,
            Decoder::Ready(_) | Decoder::Running | Decoder::Finished | Decoder::Ended => shown.end,
        };
        PlaybackPosition {
            frame: shown.frame.clone(),
            frame_end,
        }
    }
}

fn buffered_frames(frame_bytes: usize) -> usize {
    (MAX_BUFFERED_BYTES / frame_bytes.max(1)).clamp(1, MAX_BUFFERED_FRAMES)
}

pub(crate) fn ensure_frame_size(frame: &ImageFrame, expected: Size<DevicePixels>) -> Result<()> {
    let size = frame.size();
    ensure!(
        size == expected,
        "animation frame size {size:?} differs from the first frame's size {expected:?}"
    );
    Ok(())
}

#[derive(Default)]
struct Playback {
    /// Kept while the rest is released, so that playback resumes from it.
    shown: Option<ShownFrame>,
    active: Option<ActivePlayback>,
}

struct ShownFrame {
    /// `None` while that is the image's first frame, before it has been decoded again.
    frame: Option<StreamedFrame>,
    /// `None` if the frame's delay is too long to ever end.
    end: Option<Instant>,
}

struct ActivePlayback {
    last_used: Instant,
    last_draw: Option<DrawId>,
    upcoming: VecDeque<StreamedFrame>,
    decoder: Decoder,
}

enum Decoder {
    Ready(LoopingFrames),
    Running,
    Finished,
    /// The last repeat is decoded, so nothing has to be opened again.
    Ended,
}

impl ShownFrame {
    fn replace_if_due(&mut self, upcoming: &mut VecDeque<StreamedFrame>, now: Instant) {
        if self.frame.is_none() {
            self.frame = upcoming.pop_front();
        }
        let Some(end) = self.end.filter(|end| *end <= now) else {
            return;
        };
        let Some(next) = upcoming.pop_front() else {
            return;
        };
        // Resume from here after a long pause instead of rushing through the missed frames.
        let late = now.saturating_duration_since(end);
        let start = if late < next.frame.delay { end } else { now };
        self.end = start.checked_add(next.frame.delay);
        self.frame = Some(next);
    }
}

/// Repeats an animation until its repeats are used up or a whole pass yields no frames.
struct LoopingFrames {
    open: OpenFrames,
    frame_size: Size<DevicePixels>,
    frames: Option<FrameIterator>,
    next_index: usize,
    /// The first frame of the first pass to play. The ones before it are only decoded.
    resume_at: usize,
    repeats_left: Option<u32>,
    reported_error: bool,
}

impl LoopingFrames {
    fn report_error(&mut self, error: &anyhow::Error) {
        if !self.reported_error {
            log::warn!("Animation playback ended its loop early: {error:#}");
            self.reported_error = true;
        }
    }
}

impl Iterator for LoopingFrames {
    type Item = StreamedFrame;

    fn next(&mut self) -> Option<StreamedFrame> {
        let mut reopened = false;
        loop {
            if let Some(frames) = &mut self.frames {
                let frame = frames.next().map(|frame| {
                    let frame = frame?;
                    ensure_frame_size(&frame, self.frame_size)?;
                    anyhow::Ok(frame)
                });
                match frame {
                    Some(Ok(frame)) => {
                        let index = self.next_index;
                        self.next_index += 1;
                        return Some(StreamedFrame {
                            index,
                            repeats_left: self.repeats_left,
                            frame: Arc::new(frame),
                        });
                    }
                    Some(Err(error)) => self.report_error(&error),
                    None => {}
                }
                self.resume_at = 0;
                if !reopened && let Some(left) = &mut self.repeats_left {
                    if *left == 0 {
                        return None;
                    }
                    *left -= 1;
                }
            }
            self.frames = None;
            if reopened {
                return None;
            }
            reopened = true;
            self.next_index = 0;
            match (self.open)() {
                Ok(frames) => self.frames = Some(frames),
                Err(error) => {
                    self.report_error(&error);
                    return None;
                }
            }
        }
    }
}

/// Decodes one frame per task, so that an animation that never catches up can't occupy a
/// background thread for as long as it plays.
fn decode_ahead(
    mut frames: LoopingFrames,
    playback: Weak<Mutex<Playback>>,
    buffered_frames: usize,
    executor: BackgroundExecutor,
) {
    let decode = {
        let executor = executor.clone();
        async move {
            let frame = frames.next();
            {
                let Some(playback) = playback.upgrade() else {
                    return;
                };
                let mut playback = playback.lock();
                let Some(active) = &mut playback.active else {
                    return;
                };
                let Some(frame) = frame else {
                    active.decoder = match frames.repeats_left {
                        Some(0) => Decoder::Ended,
                        Some(_) | None => Decoder::Finished,
                    };
                    return;
                };
                if frame.index >= frames.resume_at {
                    active.upcoming.push_back(frame);
                }
                if active.upcoming.len() >= buffered_frames {
                    active.decoder = Decoder::Ready(frames);
                    return;
                }
            }
            decode_ahead(frames, playback, buffered_frames, executor);
        }
    };
    executor.spawn_with_priority(Priority::Low, decode).detach();
}

async fn release_when_unused(playback: Weak<Mutex<Playback>>, executor: BackgroundExecutor) {
    let mut wait = RELEASE_DELAY;
    loop {
        executor.timer(wait).await;
        let Some(playback) = playback.upgrade() else {
            return;
        };
        let mut playback = playback.lock();
        let Some(active) = &playback.active else {
            return;
        };
        let now = executor.now();
        let used_until = playback
            .shown
            .as_ref()
            .and_then(|shown| shown.end)
            .map_or(active.last_used, |end| end.max(active.last_used));
        let remaining = used_until
            .saturating_duration_since(now)
            .saturating_add(RELEASE_DELAY)
            .saturating_sub(now.saturating_duration_since(used_until));
        wait = match &active.decoder {
            Decoder::Ended if active.upcoming.is_empty() => return,
            Decoder::Ready(_) | Decoder::Finished | Decoder::Ended if remaining.is_zero() => {
                let released = playback.active.take();
                // Unlock first, because the main thread may wait for the lock.
                drop(playback);
                drop(released);
                return;
            }
            Decoder::Ready(_) | Decoder::Finished | Decoder::Ended => remaining,
            // The running task hands its decoder back to this playback, not to a newer one.
            Decoder::Running => remaining.max(Duration::from_secs(1)),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render,
        RenderImage, RenderImageFrames, RequestFrameOptions, Styled as _, TestAppContext,
        VisualTestContext, Window, div, img, px,
    };
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst},
    };

    const DELAY: Duration = Duration::from_millis(100);

    fn frame(value: u8, delay: Duration) -> ImageFrame {
        ImageFrame::from_bgra(1, 1, vec![value, 0, 0, 255], delay).unwrap()
    }

    /// A streamed animation whose frames hold their position, and a count of the frames decoded
    /// during playback.
    fn animation_with_delay(
        frame_count: u8,
        delay: Duration,
    ) -> (Arc<RenderImage>, Arc<AtomicUsize>) {
        let decoded = Arc::new(AtomicUsize::new(0));
        let image = RenderImage::from_animation(0, {
            let decoded = decoded.clone();
            move || {
                let decoded = decoded.clone();
                Ok((0..frame_count).map(move |value| {
                    decoded.fetch_add(1, SeqCst);
                    Ok(frame(value, delay))
                }))
            }
        })
        .unwrap();
        decoded.store(0, SeqCst);
        (Arc::new(image), decoded)
    }

    fn animation(frame_count: u8) -> (Arc<RenderImage>, Arc<AtomicUsize>) {
        animation_with_delay(frame_count, DELAY)
    }

    fn playback(image: &RenderImage) -> &Mutex<Playback> {
        &image.stream().unwrap().playback
    }

    fn shown(image: &RenderImage) -> Option<(usize, u8)> {
        let playback = playback(image).lock();
        let StreamedFrame { index, frame, .. } = playback.shown.as_ref()?.frame.as_ref()?;
        Some((*index, frame.as_bytes()[0]))
    }

    fn upcoming(image: &RenderImage) -> Option<usize> {
        let playback = playback(image).lock();
        Some(playback.active.as_ref()?.upcoming.len())
    }

    fn next_draw() -> DrawId {
        static NEXT_FRAME: AtomicU64 = AtomicU64::new(0);
        DrawId {
            window: WindowId::from(1),
            frame: NEXT_FRAME.fetch_add(1, SeqCst),
        }
    }

    fn advance(image: &RenderImage, cx: &TestAppContext, mode: PlaybackMode) {
        let stream = image.stream().unwrap();
        stream.advance(mode, next_draw(), &cx.executor());
        cx.run_until_parked();
    }

    #[crate::test]
    fn frames_play_in_order_and_loop(cx: &mut TestAppContext) {
        let (image, _) = animation(6);
        let first_frame_end = cx.executor().now() + DELAY;
        let stream = image.stream().unwrap();
        let position = stream.advance(PlaybackMode::Playing, next_draw(), &cx.executor());
        cx.run_until_parked();
        assert_eq!(position.frame_end, Some(first_frame_end));
        assert_eq!(shown(&image), None);
        advance(&image, cx, PlaybackMode::Playing);
        for index in (0..6).chain(0..6).chain(0..2) {
            assert_eq!(shown(&image), Some((index, index as u8)));
            cx.advance_clock(DELAY / 2);
            advance(&image, cx, PlaybackMode::Playing);
            assert_eq!(shown(&image), Some((index, index as u8)));
            cx.advance_clock(DELAY / 2);
            advance(&image, cx, PlaybackMode::Playing);
            advance(&image, cx, PlaybackMode::Playing);
        }
    }

    #[crate::test]
    fn decoding_stays_within_the_buffer(cx: &mut TestAppContext) {
        let (image, decoded) = animation(u8::MAX);
        for decoded_frames in [0, 1, 1].map(|shown| shown + MAX_BUFFERED_FRAMES) {
            advance(&image, cx, PlaybackMode::Playing);
            assert_eq!(decoded.load(SeqCst), decoded_frames);
            assert_eq!(upcoming(&image), Some(MAX_BUFFERED_FRAMES));
        }

        assert_eq!(buffered_frames(1), MAX_BUFFERED_FRAMES);
        assert_eq!(buffered_frames(MAX_BUFFERED_BYTES / 2), 2);
        assert_eq!(buffered_frames(MAX_BUFFERED_BYTES * 5), 1);
    }

    #[crate::test]
    fn paused_animations_hold_their_frame_and_resume_from_it(cx: &mut TestAppContext) {
        let (image, decoded) = animation(6);
        advance(&image, cx, PlaybackMode::Paused);
        assert_eq!(decoded.load(SeqCst), 0);

        advance(&image, cx, PlaybackMode::Playing);
        advance(&image, cx, PlaybackMode::Playing);
        cx.advance_clock(DELAY * 20);
        advance(&image, cx, PlaybackMode::Paused);
        assert_eq!(shown(&image), Some((0, 0)));

        advance(&image, cx, PlaybackMode::Playing);
        advance(&image, cx, PlaybackMode::Playing);
        assert_eq!(shown(&image), Some((1, 1)));
    }

    #[crate::test]
    fn released_animations_resume_after_the_frame_they_showed(cx: &mut TestAppContext) {
        for last_shown in [0, 2, 5] {
            let (image, _) = animation(6);
            advance(&image, cx, PlaybackMode::Playing);
            advance(&image, cx, PlaybackMode::Playing);
            for _ in 0..last_shown {
                cx.advance_clock(DELAY);
                advance(&image, cx, PlaybackMode::Playing);
            }
            cx.advance_clock(RELEASE_DELAY / 2);
            advance(&image, cx, PlaybackMode::Paused);
            cx.advance_clock(RELEASE_DELAY - Duration::from_millis(1));
            cx.run_until_parked();
            assert!(upcoming(&image).is_some());
            cx.advance_clock(Duration::from_millis(1));
            cx.run_until_parked();
            assert!(upcoming(&image).is_none());

            for index in [last_shown, (last_shown + 1) % 6, (last_shown + 2) % 6] {
                advance(&image, cx, PlaybackMode::Playing);
                assert_eq!(shown(&image), Some((index, index as u8)));
                cx.advance_clock(DELAY);
            }
        }
    }

    /// The main thread waits for the lock while painting, so nothing slow may happen under it.
    #[crate::test]
    fn released_decoders_are_dropped_outside_the_lock(cx: &mut TestAppContext) {
        struct DropProbe {
            playback: Arc<OnceLock<Weak<Mutex<Playback>>>>,
            dropped_unlocked: Arc<OnceLock<bool>>,
        }

        impl Drop for DropProbe {
            fn drop(&mut self) {
                if let Some(playback) = self.playback.get().and_then(Weak::upgrade) {
                    let unlocked = playback.try_lock().is_some();
                    self.dropped_unlocked.set(unlocked).unwrap();
                }
            }
        }

        let playback = Arc::new(OnceLock::new());
        let dropped_unlocked = Arc::new(OnceLock::new());
        let image = RenderImage::from_animation(0, {
            let (playback, dropped_unlocked) = (playback.clone(), dropped_unlocked.clone());
            move || {
                let probe = DropProbe {
                    playback: playback.clone(),
                    dropped_unlocked: dropped_unlocked.clone(),
                };
                Ok(std::iter::repeat_with(move || {
                    let _probe = &probe;
                    Ok(frame(0, DELAY))
                }))
            }
        })
        .unwrap();
        playback
            .set(Arc::downgrade(&image.stream().unwrap().playback))
            .unwrap();
        advance(&image, cx, PlaybackMode::Playing);
        assert_eq!(dropped_unlocked.get(), None);
        cx.advance_clock(DELAY + RELEASE_DELAY);
        cx.run_until_parked();
        assert_eq!(dropped_unlocked.get(), Some(&true));
    }

    #[crate::test]
    fn the_longest_delay_holds_the_frame_until_release(cx: &mut TestAppContext) {
        let (image, _) = animation_with_delay(3, Duration::MAX);
        for _ in 0..3 {
            advance(&image, cx, PlaybackMode::Playing);
            cx.advance_clock(DELAY);
        }
        assert_eq!(shown(&image), Some((0, 0)));
        cx.advance_clock(RELEASE_DELAY);
        cx.run_until_parked();
        assert_eq!(upcoming(&image), None);
    }

    #[test]
    fn late_frames_hold_the_current_one_without_being_skipped() {
        let decoded = |index: usize| StreamedFrame {
            repeats_left: None,
            index,
            frame: Arc::new(frame(index as u8, DELAY)),
        };
        for (late, until_next) in [
            (Duration::ZERO, DELAY),
            (DELAY / 4, DELAY * 3 / 4),
            (DELAY * 3, DELAY),
        ] {
            let start = Instant::now();
            let mut upcoming = VecDeque::new();
            let mut shown = ShownFrame {
                frame: None,
                end: Some(start + DELAY),
            };
            let mut shown_at = |now: Instant, arrived: &[usize]| {
                upcoming.extend(arrived.iter().copied().map(decoded));
                shown.replace_if_due(&mut upcoming, now);
                shown.frame.as_ref().unwrap().index
            };
            assert_eq!(shown_at(start, &[0]), 0);
            let arrival = start + DELAY + late;
            assert_eq!(shown_at(arrival, &[]), 0);
            assert_eq!(shown_at(arrival, &[1, 2]), 1);
            let next = arrival + until_next;
            assert_eq!(shown_at(next - Duration::from_millis(1), &[]), 1);
            assert_eq!(shown_at(next, &[]), 2);
        }
    }

    #[crate::test(iterations = 20)]
    fn a_decoder_that_cannot_keep_up_lets_other_work_run(cx: &mut TestAppContext) {
        const FRAMES_WHILE_STARVED: usize = 1000;
        let playback = Arc::new(OnceLock::<Weak<Mutex<Playback>>>::new());
        let other_work_ran = Arc::new(AtomicBool::new(false));
        let decoded = Arc::new(AtomicUsize::new(0));
        let image = RenderImage::from_animation(0, {
            let (playback, other_work_ran, decoded) =
                (playback.clone(), other_work_ran.clone(), decoded.clone());
            move || {
                let (playback, other_work_ran, decoded) =
                    (playback.clone(), other_work_ran.clone(), decoded.clone());
                Ok(std::iter::repeat_with(move || {
                    let decoded = decoded.fetch_add(1, SeqCst) + 1;
                    if let Some(playback) = playback.get()
                        && !other_work_ran.load(SeqCst)
                        && decoded < FRAMES_WHILE_STARVED
                    {
                        let playback = playback.upgrade().unwrap();
                        playback.lock().active.as_mut().unwrap().upcoming.clear();
                    }
                    Ok(frame(0, DELAY))
                }))
            }
        })
        .unwrap();
        let stream = image.stream().unwrap();
        playback.set(Arc::downgrade(&stream.playback)).unwrap();
        stream.advance(PlaybackMode::Playing, next_draw(), &cx.executor());
        cx.executor()
            .spawn(async move { other_work_ran.store(true, SeqCst) })
            .detach();
        cx.run_until_parked();
        assert!(decoded.load(SeqCst) < FRAMES_WHILE_STARVED);
    }

    /// An animation that loads, and then plays `pass` in every loop. Also counts the loops.
    fn animation_playing(
        pass: impl Fn() -> Vec<Result<ImageFrame>> + Send + Sync + 'static,
    ) -> (RenderImage, Arc<AtomicUsize>) {
        let opened = Arc::new(AtomicUsize::new(0));
        let image = RenderImage::from_animation(0, {
            let opened = opened.clone();
            move || {
                Ok(if opened.fetch_add(1, SeqCst) == 0 {
                    vec![Ok(frame(0, DELAY)), Ok(frame(1, DELAY))]
                } else {
                    pass()
                }
                .into_iter())
            }
        })
        .unwrap();
        opened.store(1, SeqCst);
        (image, opened)
    }

    #[crate::test]
    fn a_pass_without_frames_stops_decoding(cx: &mut TestAppContext) {
        let (image, opened) = animation_playing(|| vec![Err(anyhow::anyhow!("broken"))]);
        for _ in 0..3 {
            advance(&image, cx, PlaybackMode::Playing);
        }
        assert_eq!(shown(&image), None);
        assert_eq!(opened.load(SeqCst), 2);
    }

    #[crate::test]
    fn a_frame_of_another_size_ends_the_loop(cx: &mut TestAppContext) {
        let (image, _) = animation_playing(|| {
            vec![
                Ok(frame(0, DELAY)),
                ImageFrame::from_bgra(2, 1, vec![0; 8], DELAY),
                Ok(frame(2, DELAY)),
            ]
        });
        advance(&image, cx, PlaybackMode::Playing);
        for _ in 0..3 {
            advance(&image, cx, PlaybackMode::Playing);
            assert_eq!(shown(&image), Some((0, 0)));
            cx.advance_clock(DELAY);
        }
    }

    #[test]
    fn loading_checks_the_frames_and_picks_the_storage() {
        let load = |max_retained_bytes, widths: &'static [u32]| {
            RenderImage::from_animation(max_retained_bytes, move || {
                Ok(widths.iter().map(|&width| match width {
                    0 => Err(anyhow::anyhow!("broken")),
                    width => ImageFrame::from_bgra(width, 1, vec![0; width as usize * 4], DELAY),
                }))
            })
        };
        let retained = |image: RenderImage| match image.frames() {
            RenderImageFrames::Retained(frames) => Some(frames.len()),
            RenderImageFrames::Streamed { first: _ } => None,
        };
        assert_eq!(retained(load(12, &[1, 1, 1]).unwrap()), Some(3));
        assert_eq!(retained(load(11, &[1, 1, 1]).unwrap()), None);
        assert_eq!(retained(load(0, &[1]).unwrap()), Some(1));
        for invalid in [&[][..], &[0], &[1, 0], &[1, 2]] {
            assert!(load(u64::MAX, invalid).is_err(), "{invalid:?}");
        }
    }

    #[derive(Clone, Copy)]
    enum Placement {
        Visible,
        Hidden,
        Clipped,
    }

    struct Copies {
        image: Option<Arc<RenderImage>>,
        placement: Placement,
    }

    impl Render for Copies {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let copies = self.image.iter().flat_map(|image| {
                ["first", "second"].map(|id| img(image.clone()).id(id).size(px(10.)))
            });
            let content = div().children(copies);
            div()
                .size(px(50.))
                .overflow_hidden()
                .child(match self.placement {
                    Placement::Visible => content,
                    Placement::Hidden => content.invisible(),
                    Placement::Clipped => content.absolute().top(px(100.)),
                })
        }
    }

    fn open_copies(
        image: &Arc<RenderImage>,
        placement: Placement,
        cx: &mut TestAppContext,
    ) -> (Entity<Copies>, VisualTestContext) {
        let image = Some(image.clone());
        let (view, mut cx) = cx.add_window_view(|_, _| Copies { image, placement });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        (view, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx);
        });
        cx.run_until_parked();
    }

    fn resident(image: &RenderImage, cx: &mut VisualTestContext) -> Vec<usize> {
        cx.update(|window, _| {
            (0..6)
                .filter(|index| window.has_image_frame_atlas_entry(image.id, *index))
                .collect()
        })
    }

    #[crate::test]
    fn copies_share_a_playhead_and_keep_only_the_painted_tile(cx: &mut TestAppContext) {
        for delay in [DELAY, Duration::ZERO] {
            let (image, _) = animation_with_delay(6, delay);
            let (view, mut cx) = open_copies(&image, Placement::Visible, cx);
            let cx = &mut cx;
            while shown(&image).is_none() {
                draw(cx);
            }
            let (start, _) = shown(&image).unwrap();
            for step in 1..8 {
                cx.advance_clock(delay);
                draw(cx);
                let index = (start + step) % 6;
                assert_eq!(shown(&image), Some((index, index as u8)));
                assert_eq!(resident(&image, cx), [index]);
                assert!(cx.update(|window, _| window.has_image_atlas_entry(&image)));
            }

            view.update(cx, |copies, _| copies.image = None);
            draw(cx);
            assert!(resident(&image, cx).is_empty());
            assert!(!cx.update(|window, _| window.has_image_atlas_entry(&image)));
        }
    }

    /// Runs what is due and delivers a vsync. Returns whether the window drew.
    fn vsync(cx: &mut VisualTestContext) -> bool {
        cx.run_until_parked();
        let window = cx.platform_window();
        let draw_count = window.draw_count();
        window.simulate_frame_request(RequestFrameOptions::default());
        let drew = window.draw_count() > draw_count;
        cx.run_until_parked();
        drew
    }

    #[track_caller]
    fn settle(cx: &mut VisualTestContext) {
        assert!(
            (0..10).any(|_| !vsync(cx)),
            "the window never stops drawing"
        );
    }

    #[crate::test]
    fn windows_redraw_only_when_a_frame_ends(cx: &mut TestAppContext) {
        let (image, _) = animation(6);
        let (view, mut cx) = open_copies(&image, Placement::Visible, cx);
        let cx = &mut cx;
        settle(cx);
        for index in (1..6).chain(0..3) {
            cx.advance_clock(DELAY / 2);
            assert!(!vsync(cx));
            cx.advance_clock(DELAY / 2);
            assert!(vsync(cx));
            assert!(!vsync(cx));
            assert_eq!(shown(&image), Some((index, index as u8)));
            assert_eq!(resident(&image, cx), [index]);
        }

        let place = |placement, cx: &mut VisualTestContext| {
            view.update(cx, |copies, cx| {
                copies.placement = placement;
                cx.notify();
            })
        };
        place(Placement::Clipped, cx);
        cx.advance_clock(DELAY);
        settle(cx);
        cx.advance_clock(DELAY * 5);
        assert!(!vsync(cx));

        place(Placement::Visible, cx);
        assert!(vsync(cx));
        assert_eq!(shown(&image), Some((3, 3)));
        cx.advance_clock(DELAY);
        assert!(vsync(cx));
        assert_eq!(shown(&image), Some((4, 4)));
    }

    #[crate::test]
    fn long_frames_end_without_decoding_again(cx: &mut TestAppContext) {
        let delay = RELEASE_DELAY * 3;
        let (image, decoded) = animation_with_delay(3, delay);
        let (view, mut cx) = open_copies(&image, Placement::Visible, cx);
        let cx = &mut cx;
        settle(cx);
        for index in [1, 2, 0, 1] {
            cx.advance_clock(delay - Duration::from_millis(1));
            assert!(!vsync(cx));
            assert_eq!(upcoming(&image), Some(MAX_BUFFERED_FRAMES));
            let decoded_before = decoded.load(SeqCst);
            cx.advance_clock(Duration::from_millis(1));
            settle(cx);
            assert_eq!(resident(&image, cx), [index]);
            // The first redraw also takes the image's first frame from the buffer.
            assert!(decoded.load(SeqCst) <= decoded_before + 2);
        }

        view.update(cx, |copies, _| copies.image = None);
        draw(cx);
        cx.advance_clock(delay + RELEASE_DELAY);
        cx.run_until_parked();
        assert_eq!(upcoming(&image), None);
    }

    #[crate::test]
    fn a_new_image_does_not_wait_for_the_end_of_the_old_one(cx: &mut TestAppContext) {
        let (slow, _) = animation_with_delay(3, DELAY * 100);
        let (fast, _) = animation(3);
        let (view, mut cx) = open_copies(&slow, Placement::Visible, cx);
        let cx = &mut cx;
        settle(cx);
        view.update(cx, |copies, cx| {
            copies.image = Some(fast.clone());
            cx.notify();
        });
        settle(cx);
        cx.advance_clock(DELAY);
        assert!(vsync(cx));
        assert_eq!(resident(&fast, cx), [1]);
    }

    #[crate::test]
    fn windows_keep_redrawing_until_a_late_frame_arrives(cx: &mut TestAppContext) {
        let (image, _) = animation(6);
        let (_, mut cx) = open_copies(&image, Placement::Visible, cx);
        let cx = &mut cx;
        settle(cx);
        let decoded = {
            let mut playback = playback(&image).lock();
            let active = playback.active.as_mut().unwrap();
            active.decoder = Decoder::Running;
            mem::take(&mut active.upcoming)
        };
        cx.advance_clock(DELAY);
        for _ in 0..3 {
            assert!(vsync(cx));
        }
        playback(&image).lock().active.as_mut().unwrap().upcoming = decoded;
        assert!(vsync(cx));
        assert_eq!(resident(&image, cx), [1]);
        assert!(!vsync(cx));
    }

    #[crate::test]
    fn animations_that_cannot_play_do_not_redraw(cx: &mut TestAppContext) {
        let (image, _) = animation_playing(|| vec![Err(anyhow::anyhow!("broken"))]);
        let (_, mut cx) = open_copies(&Arc::new(image), Placement::Visible, cx);
        let cx = &mut cx;
        for _ in 0..3 {
            cx.advance_clock(DELAY);
            vsync(cx);
        }
        cx.advance_clock(DELAY);
        assert!(!vsync(cx));
    }

    #[crate::test]
    fn only_painted_animations_are_decoded(cx: &mut TestAppContext) {
        for placement in [Placement::Hidden, Placement::Clipped] {
            let (image, decoded) = animation(6);
            let (view, mut cx) = open_copies(&image, placement, cx);
            let cx = &mut cx;
            for _ in 0..5 {
                draw(cx);
                cx.advance_clock(DELAY);
            }
            assert_eq!(decoded.load(SeqCst), 0);

            view.update(cx, |copies, _| copies.placement = Placement::Visible);
            draw(cx);
            assert!(decoded.load(SeqCst) > 0);
        }
    }

    #[crate::test]
    fn inactive_windows_keep_showing_the_same_frame(cx: &mut TestAppContext) {
        let (image, _) = animation(6);
        let (_, mut cx) = open_copies(&image, Placement::Visible, cx);
        let cx = &mut cx;
        while shown(&image) != Some((2, 2)) {
            draw(cx);
            cx.advance_clock(DELAY);
        }
        cx.deactivate_window();
        draw(cx);
        cx.advance_clock(DELAY);
        settle(cx);
        cx.advance_clock(DELAY);
        assert!(!vsync(cx));
        cx.advance_clock(RELEASE_DELAY * 2);
        cx.run_until_parked();
        assert_eq!(upcoming(&image), None);
        draw(cx);
        assert_eq!(shown(&image), Some((2, 2)));
        assert_eq!(resident(&image, cx), [2]);
    }
}
