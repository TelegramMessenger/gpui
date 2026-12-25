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
};

use gpui::{
    BenchAppContext, Context, FontRun, IntoElement, ParentElement as _, Render, Styled as _,
    Window, div, font, px, size,
};

#[gpui::bench(inputs = ["code", "cyrillic", "latin"], input_name = "text", group = "SimpleText")]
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
    end_of_messages: &'static str,
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let first = self.opened * MESSAGES;
        let end = self.end_of_messages;
        div()
            .size_full()
            .font_family("Segoe UI")
            .text_size(px(14.))
            .children((first..first + MESSAGES).map(|message| {
                div().child(format!(
                    "{message}. Съешь ещё этих мягких французских булок да выпей же чаю, а потом \
                     напиши мне, во сколько ты сегодня приедешь и что купить по дороге домой{end}"
                ))
            }))
    }
}

/// Every frame shows messages that no frame before it has shown.
#[gpui::bench(inputs = ["plain", "emoji"], input_name = "messages")]
fn open_chat(case: &&str, cx: &mut BenchAppContext) {
    let end_of_messages = match *case {
        "plain" => "",
        "emoji" => " 😀",
        _ => unreachable!(),
    };
    let emoji = include_bytes!("../../gpui/test_fonts/GpuiTestEmoji.ttf");
    cx.update(|cx| cx.text_system().add_fonts(vec![Cow::Borrowed(emoji)]))
        .unwrap();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(720.)));
    let chat = window.update(|window, cx| {
        window.replace_root(cx, |_, _| Chat {
            opened: 0,
            end_of_messages,
        })
    });
    cx.run_until_idle();
    let glyphs = window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        counts.monochrome_sprites + counts.subpixel_sprites
    });
    assert!(glyphs > MESSAGES * 100, "only {glyphs} glyphs were drawn");
    cx.bench_renderer(chat, |chat, _, cx| {
        chat.opened += 1;
        cx.notify();
    });
}

gpui::bench_group!(benches, shape_line, shape_lines, open_chat);
gpui::bench_main!(benches);
