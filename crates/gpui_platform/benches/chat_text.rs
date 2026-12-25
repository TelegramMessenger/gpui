//! Whole frames of a chat with messages that no frame before has shown.
use std::iter;

use gpui::{
    BenchAppContext, Context, IntoElement, ParentElement as _, Render, Styled as _, Window, div,
    px, size,
};

const MESSAGES: usize = 16;
const WORDS_IN_MESSAGE: usize = 24;

const ENGLISH: &str = "I you we they the a an and but or so if when then that this what where \
    who how why not yes no ok hi thanks please sorry sure maybe really just only also still again \
    already never always today tomorrow tonight morning evening week time day home work office \
    office, home. today? great! good nice new old big small first last next other same right left \
    can could will would should must have had has do did does go went come came see saw know knew \
    think thought want need like love look find found give take make made say said tell told ask \
    call send write read wait meet talk play buy pay open close start stop help for from with \
    without about after before between under over into out up down here there";
const RUSSIAN: &str = "я ты мы вы они он она это что как где когда если то и а но или да нет не \
    ну вот так уже ещё снова опять всегда никогда сегодня завтра вчера утром вечером днём ночью \
    дома домой работа работе привет спасибо пожалуйста извини конечно может быть можно нужно надо \
    хочу хочешь будет будем был была были есть нету пойдём поехали приеду приедешь купить купи \
    возьми дай скажи сказал сказала думаю знаю знаешь вижу смотри жду ждём пиши напиши позвони \
    хорошо, ладно. правда? отлично! большой новый старый первый последний другой такой самый для \
    от до из на в с у к по про без после перед между под над тут там здесь туда сюда";

struct Chat {
    words: Vec<&'static str>,
    opened: usize,
}

impl Render for Chat {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let first = self.opened * MESSAGES;
        let message = |message: usize| {
            let mut text = String::new();
            for position in 0..WORDS_IN_MESSAGE {
                let place = message * WORDS_IN_MESSAGE + position;
                let word = if self.words.is_empty() {
                    // No line before had any of these words.
                    let mut rest = place + 26usize.pow(4);
                    let letters = iter::from_fn(|| {
                        let letter = char::from(b'a' + (rest % 26) as u8);
                        rest /= 26;
                        (rest > 0).then_some(letter)
                    });
                    letters.collect::<String>()
                } else {
                    let mixed = place.wrapping_mul(0x9E37_79B9) >> 7;
                    self.words[mixed % self.words.len()].to_owned()
                };
                // Two sentences, each with a capital letter at the start.
                if position % 12 == 0 {
                    let mut letters = word.chars();
                    text.extend(letters.next().into_iter().flat_map(char::to_uppercase));
                    text.push_str(letters.as_str());
                } else {
                    text.push_str(&word);
                }
                text.push_str(if position % 12 == 11 { ". " } else { " " });
            }
            text.push_str(&message.to_string());
            div().child(text)
        };
        div()
            .size_full()
            .font_family("Segoe UI")
            .text_size(px(14.))
            .children((first..first + MESSAGES).map(message))
    }
}

#[gpui::bench(inputs = ["english", "russian", "unknown words"], input_name = "text")]
fn chat(case: &&str, cx: &mut BenchAppContext) {
    let words = match *case {
        "english" => ENGLISH.split_whitespace().collect(),
        "russian" => RUSSIAN.split_whitespace().collect(),
        "unknown words" => Vec::new(),
        _ => unreachable!(),
    };
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(720.)));
    let chat =
        window.update(|window, cx| window.replace_root(cx, |_, _| Chat { words, opened: 0 }));
    cx.run_until_idle();
    let glyphs = window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        counts.monochrome_sprites + counts.subpixel_sprites
    });
    assert!(glyphs > MESSAGES * 50, "only {glyphs} glyphs were drawn");
    cx.bench_renderer(chat, |chat, _, cx| {
        chat.opened += 1;
        cx.notify();
    });
}

gpui::bench_group!(benches, chat);
gpui::bench_main!(benches);
