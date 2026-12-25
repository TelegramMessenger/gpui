//! Shaping of one line of code or interface text, without the caches above the text system, and
//! whole frames of a chat that opens. Also many lines at once, on one thread and on several.
use std::{
    borrow::Cow,
    hint::black_box,
    sync::{
        Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use gpui::{
    BenchAppContext, Context, FontRun, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Window, div, font, px, size,
};

#[gpui::bench(inputs = ["code", "cyrillic", "latin", "emoji"], input_name = "text", group = "SimpleText")]
fn shape_line(case: &&str, cx: &mut BenchAppContext) {
    let (family, text) = match *case {
        "code" => (
            "Consolas",
            "        let layout = system.layout_line(text, px(16.), &[FontRun { font_id, len }]);",
        ),
        "cyrillic" => (
            "Segoe UI",
            "Съешь ещё этих мягких французских булок да выпей же чаю, пожалуйста, друг мой",
        ),
        "latin" => (
            "Segoe UI",
            "The quick brown fox jumps over the lazy dog and then goes home to sleep",
        ),
        "emoji" => (
            "Segoe UI",
            "Съешь ещё этих мягких 🥐 булок да выпей же чаю, пожалуйста, друг мой 😀",
        ),
        _ => unreachable!(),
    };
    let system = gpui_platform::current_text_system();
    let plex = include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
    system.add_fonts(vec![Cow::Borrowed(plex)]).unwrap();
    // These are the code and interface fonts of Windows. Other systems use IBM Plex Sans.
    let font_id = system
        .font_id(&font(family))
        .or_else(|_| system.font_id(&font("IBM Plex Sans")))
        .unwrap();
    let runs = [FontRun {
        font_id,
        len: text.len(),
    }];
    let layout = || system.layout_line(text, px(16.), &runs);
    assert!(layout().width > px(0.));
    cx.bench_iter(|_| {
        black_box(layout());
    });
}

/// The same 256 lines on one thread, or split evenly between several.
#[gpui::bench(inputs = [1, 4], input_name = "threads", group = "SimpleText")]
fn shape_lines(threads: &usize, cx: &mut BenchAppContext) {
    let texts = [
        "The quick brown fox jumps over the lazy dog and then goes home to sleep",
        "Съешь ещё этих мягких французских булок да выпей же чаю, пожалуйста",
        "See you at 東京駅 around six, the train leaves at 18:24 🎉",
        "Let me know when you arrive 👍🏽",
    ];
    let lines: Vec<_> = (0..256)
        .map(|ix| format!("{ix} {}", texts[ix % texts.len()]))
        .collect();
    let system = gpui_platform::current_text_system();
    let plex = include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
    system.add_fonts(vec![Cow::Borrowed(plex)]).unwrap();
    let font_id = system.font_id(&font("IBM Plex Sans")).unwrap();
    let layout = |text: &String| {
        let runs = [FontRun {
            font_id,
            len: text.len(),
        }];
        system.layout_line(text, px(16.), &runs)
    };
    assert!(lines.iter().all(|line| layout(line).width > px(0.)));
    let layout = &layout;
    let threads = *threads;
    let ready = Barrier::new(threads + 1);
    let start = Barrier::new(threads + 1);
    let done = Barrier::new(threads + 1);
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        for chunk in lines.chunks(lines.len() / threads) {
            let (ready, start, done, stop) = (&ready, &start, &done, &stop);
            scope.spawn(move || {
                ready.wait();
                loop {
                    start.wait();
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    for line in chunk {
                        black_box(layout(line));
                    }
                    done.wait();
                }
            });
        }
        ready.wait();
        cx.bench_iter(|_| {
            start.wait();
            done.wait();
        });
        stop.store(true, Ordering::Release);
        start.wait();
    });
}

const MESSAGES: usize = 16;

struct Chat {
    opened: usize,
    message: &'static str,
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let first = self.opened * MESSAGES;
        let text = self.message;
        div()
            .size_full()
            .font_family("Segoe UI")
            .text_size(px(14.))
            .children(
                (first..first + MESSAGES).map(|message| div().child(format!("{message}. {text}"))),
            )
    }
}

const MESSAGE: &str = "Съешь ещё этих мягких французских булок да выпей же чаю, а потом напиши \
                       мне, во сколько ты сегодня приедешь и что купить по дороге домой";
const MESSAGE_WITH_EMOJI: &str = "Съешь ещё этих мягких французских булок да выпей же чаю, а \
                                  потом напиши мне, во сколько ты сегодня приедешь и что купить \
                                  по дороге домой 😀";
const MESSAGE_WITH_SYMBOLS: &str = "✓ Съешь ещё этих мягких французских булок да выпей же чаю, а \
                                    потом напиши мне, во сколько ты сегодня приедешь и что купить \
                                    по дороге домой ⭐";

/// Every frame shows messages that no frame before it has shown.
#[gpui::bench(inputs = ["plain", "emoji", "symbols", "chinese", "japanese", "korean", "arabic", "hebrew", "hindi", "thai", "thai_long"], input_name = "messages")]
fn open_chat(case: &&str, cx: &mut BenchAppContext) {
    let message = match *case {
        "plain" => MESSAGE,
        "emoji" => MESSAGE_WITH_EMOJI,
        "symbols" => MESSAGE_WITH_SYMBOLS,
        "chinese" => "今天天气很好，我们一起去公园散步吧，然后再去吃午饭，你觉得怎么样",
        "japanese" => "今日は天気がいいので、公園を散歩してから、お昼ご飯を食べに行きましょう",
        "korean" => "오늘은 날씨가 좋으니 공원에서 산책하고 점심을 먹으러 갑시다",
        "arabic" => "سلام، امروز هوا خیلی خوب است، می\u{200c}خواهی بعد از ظهر با هم به پارک برویم؟",
        "hebrew" => {
            "שלום, היום מזג האוויר נעים מאוד, אולי נלך יחד לפארק ואחר כך נאכל ארוחת צהריים?"
        }
        "hindi" => "नमस्ते, आज मौसम बहुत अच्छा है, क्या हम शाम को पार्क में घूमने चलें और फिर खाना खाएँ?",
        "thai" => "สวัสดี วันนี้อากาศดีมาก ไปเดินเล่น ที่สวนกันไหม แล้วค่อยไปกินข้าว",
        "thai_long" => "มนุษย์ทั้งหลายเกิดมามีอิสระและเสมอภาคกันในเกียรติศักดิ์ และสิทธิ",
        _ => unreachable!(),
    };
    let emoji = include_bytes!("../../gpui/test_fonts/GpuiTestEmoji.ttf");
    cx.update(|cx| cx.text_system().add_fonts(vec![Cow::Borrowed(emoji)]))
        .unwrap();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(720.)));
    let chat =
        window.update(|window, cx| window.replace_root(cx, |_, _| Chat { opened: 0, message }));
    cx.run_until_idle();
    let glyphs = window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        counts.monochrome_sprites + counts.subpixel_sprites
    });
    assert!(glyphs > MESSAGES * 25, "only {glyphs} glyphs were drawn");
    cx.bench_renderer(chat, |chat, _, cx| {
        chat.opened += 1;
        cx.notify();
    });
}

struct EmojiPanel {
    font_size: f32,
    emoji: Vec<SharedString>,
}

impl Render for EmojiPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let emoji = self.emoji.iter().cloned();
        div()
            .size_full()
            .flex()
            .flex_wrap()
            .font_family("Segoe UI")
            .text_size(px(self.font_size))
            .children(emoji.map(|emoji| div().size(px(40.)).child(emoji)))
    }
}

/// Every frame shows emoji in a size in which no frame before it has shown them. Windows keeps
/// pictures of glyphs even after a program has ended, so each run starts with another size.
#[gpui::bench(inputs = [72], input_name = "emoji")]
fn open_emoji_panel(count: &usize, cx: &mut BenchAppContext) {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let font_size = 28. + time.subsec_micros() as f32 / 1e6;
    let emoji = ('\u{1f600}'..='\u{1f64f}').take(*count);
    let emoji = emoji.map(|emoji| emoji.to_string().into()).collect();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(360.), px(400.)));
    let panel =
        window.update(|window, cx| window.replace_root(cx, |_, _| EmojiPanel { font_size, emoji }));
    cx.run_until_idle();
    cx.bench_renderer(panel, |panel, _, cx| {
        panel.font_size += 1. / 1024.;
        cx.notify();
    });
}

gpui::bench_group!(
    benches,
    shape_line,
    shape_lines,
    open_chat,
    open_emoji_panel
);
gpui::bench_main!(benches);
