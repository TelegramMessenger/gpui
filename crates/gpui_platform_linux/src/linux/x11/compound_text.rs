//! Rewrites the text in messages of the X11 input method for the `xim` crate.
//!
//! IBus and fcitx 4 let libX11 write the text as Compound Text, which can switch to another
//! character set in the middle of a word. `xim` drops the ASCII that follows a UTF-8 part, takes
//! the switch back to ASCII for text, and doesn't know Big5. A text in UTF-8 alone arrives whole.

use super::get_reply;
use encoding_rs::Encoding;
use x11rb::{
    protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, PropMode},
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};
use xim::{CommitData, Request, XimWrite as _};

const ESCAPE: u8 = 0x1b;

/// Rewrites the text of a message in UTF-8, before `xim` reads the message.
pub(crate) fn rewrite_message(
    event: &mut ClientMessageEvent,
    connection: &XCBConnection,
) -> anyhow::Result<()> {
    let (window, any) = (event.window, AtomEnum::ANY);
    let [length, property, ..] = event.data.as_data32();
    let in_property = event.format == 32;
    let message = if in_property {
        get_reply(
            || "Failed to read a message of the X11 input method",
            connection.get_property(false, window, property, any, 0, length),
        )?
        .value
    } else {
        event.data.as_data8().to_vec()
    };
    let Some(message) = with_utf8(&message) else {
        return Ok(());
    };

    if in_property {
        connection.delete_property(window, property)?;
    }
    // The input method doesn't write to a property with this name.
    let (property, kind) = (event.type_, AtomEnum::STRING);
    connection.change_property8(PropMode::REPLACE, window, property, kind, &message)?;
    let data = [message.len() as u32, property, 0, 0, 0];
    *event = ClientMessageEvent::new(32, window, event.type_, data);
    Ok(())
}

/// Returns a message with its text in UTF-8, unless `xim` can read it as it is.
fn with_utf8(message: &[u8]) -> Option<Vec<u8>> {
    let mut request = xim::read(message).ok()?;
    let text = match &mut request {
        Request::Commit {
            data: CommitData::Chars { commited, .. },
            ..
        } => commited,
        Request::PreeditDraw { preedit_string, .. } => preedit_string,
        _ => return None,
    };
    let utf8 = [b"\x1b%G", decode(text)?.as_bytes(), b"\x1b%@"].concat();
    let is_too_long = utf8.len() > u16::MAX.into();
    if text.is_empty() || *text == utf8 || is_too_long {
        return None;
    }
    *text = utf8;
    let mut message = vec![0; request.size()];
    xim::write(&request, &mut message);
    Some(message)
}

/// Decodes what libX11 writes in a UTF-8 locale.
fn decode(bytes: &[u8]) -> Option<String> {
    decode_text(bytes, None)
}

/// A selection can be much larger than an input method message. Bound the UTF-8
/// result too, and let the reader try another target on malformed legacy text.
pub(super) fn decode_for_paste(bytes: &[u8], max_bytes: usize) -> Option<String> {
    decode_text(bytes, Some(max_bytes))
}

fn decode_text(mut bytes: &[u8], paste_limit: Option<usize>) -> Option<String> {
    let mut text = String::new();
    let mut append = |part: &str| {
        if paste_limit.is_some_and(|limit| part.len() > limit - text.len()) {
            return None;
        }
        text.push_str(part);
        Some(())
    };
    // Only the legacy decoders substitute invalid bytes. A literal U+FFFD in a
    // UTF-8 segment is valid and must survive the paste.
    let legacy = |part: String| {
        (paste_limit.is_none() || !part.contains(char::REPLACEMENT_CHARACTER)).then_some(part)
    };
    // The sets of the bytes below 0x80, which is ASCII at first, and of the others.
    let mut lower = None;
    let mut upper = encoding_rs::WINDOWS_1252;
    loop {
        bytes = match bytes {
            [] => return Some(text),
            [ESCAPE, b'%', b'G', rest @ ..] => {
                let end = rest.windows(3).position(|bytes| bytes == b"\x1b%@");
                let (part, rest) = rest.split_at(end.unwrap_or(rest.len()));
                append(std::str::from_utf8(part).ok()?)?;
                rest.get(3..).unwrap_or_default()
            }
            [ESCAPE, b'%', b'/', _, high, low, rest @ ..] => {
                let length = usize::from(high & 0x7f) * 128 + usize::from(low & 0x7f);
                let (part, rest) = rest.split_at_checked(length)?;
                if let Some(part) = part.strip_prefix(b"big5-0\x02") {
                    for pair in part.chunks(2) {
                        append(&legacy(decode_big5(pair))?)?;
                    }
                } else {
                    let part = part.strip_prefix(b"big5hkscs-0\x02")?;
                    append(&legacy(decode_part(encoding_rs::BIG5, part))?)?;
                }
                rest
            }
            [ESCAPE, b'(', b'B' | b'J', rest @ ..] => {
                lower = None;
                rest
            }
            [ESCAPE, b'$', b'(', set, rest @ ..] => {
                lower = Some(double_byte_set(*set)?);
                rest
            }
            [ESCAPE, b'-' | b')', set, rest @ ..] => {
                upper = single_byte_set(*set)?;
                rest
            }
            [ESCAPE, ..] => return None,
            [first, ..] => {
                let is_upper = *first >= 0x80;
                let double_byte = lower.filter(|_| !is_upper);
                let is_gl_graphic = |byte: &u8| (0x21..=0x7e).contains(byte);
                let is_double_byte = double_byte.is_some() && is_gl_graphic(first);
                // Keep temporary conversions small even for a single long selection.
                // An even boundary keeps pairs together in a double-byte graphic set.
                let len = if paste_limit.is_some() {
                    bytes.len().min(4096)
                } else {
                    bytes.len()
                };
                let end = bytes[..len].iter().position(|byte| {
                    *byte == ESCAPE
                        || (*byte >= 0x80) != is_upper
                        || (double_byte.is_some() && is_gl_graphic(byte) != is_double_byte)
                });
                let (part, rest) = bytes.split_at(end.unwrap_or(len));
                if is_upper {
                    append(&legacy(decode_part(upper, part))?)?;
                } else if let Some(lower) = double_byte.filter(|_| is_double_byte) {
                    let part: Vec<u8> = part.iter().map(|byte| byte | 0x80).collect();
                    let part = legacy(decode_part(lower, &part))?;
                    let signs: String = part.chars().map(|sign| libx11_sign(lower, sign)).collect();
                    append(&signs)?;
                } else {
                    append(std::str::from_utf8(part).ok()?)?;
                }
                rest
            }
        };
    }
}

fn double_byte_set(set: u8) -> Option<&'static Encoding> {
    Some(match set {
        b'A' => encoding_rs::GBK,
        b'B' => encoding_rs::EUC_JP,
        b'C' => encoding_rs::EUC_KR,
        _ => return None,
    })
}

fn single_byte_set(set: u8) -> Option<&'static Encoding> {
    Some(match set {
        b'A' => encoding_rs::WINDOWS_1252,
        b'B' => encoding_rs::ISO_8859_2,
        b'C' => encoding_rs::ISO_8859_3,
        b'D' => encoding_rs::ISO_8859_4,
        b'F' => encoding_rs::ISO_8859_7,
        // Half-width katakana.
        b'I' => encoding_rs::SHIFT_JIS,
        b'L' => encoding_rs::ISO_8859_5,
        b'T' => encoding_rs::WINDOWS_874,
        b'Y' => encoding_rs::ISO_8859_13,
        b'_' => encoding_rs::ISO_8859_14,
        b'b' => encoding_rs::ISO_8859_15,
        _ => return None,
    })
}

fn decode_part(encoding: &'static Encoding, bytes: &[u8]) -> String {
    encoding.decode_without_bom_handling(bytes).0.into_owned()
}

/// Some signs of these sets stand for another character in libX11 than in `encoding_rs`, which
/// follows Windows. libX11 writes the characters of Windows in another way.
fn libx11_sign(set: &'static Encoding, sign: char) -> char {
    match sign {
        '～' if set == encoding_rs::EUC_JP => '〜',
        '－' if set == encoding_rs::EUC_JP => '−',
        '∥' if set == encoding_rs::EUC_JP => '‖',
        '—' if set == encoding_rs::GBK => '―',
        '·' if set == encoding_rs::GBK => '・',
        _ => sign,
    }
}

/// Decodes a character of the Big5 that libX11 uses in Taiwan. Its signs from 0xc6a1 on are in
/// another order than in `encoding_rs`, and a few others are different characters.
fn decode_big5(bytes: &[u8]) -> String {
    let sign = match bytes {
        b"\xa1\x45" => "•",
        b"\xa1\x4e" => "､",
        b"\xa1\xc2" => "‾",
        b"\xa1\xe3" => "∼",
        b"\xa1\xf2" => "♁",
        b"\xa1\xf3" => "☉",
        b"\xa2\x41" => "／",
        b"\xa2\x42" => "＼",
        _ => "",
    };
    if !sign.is_empty() {
        return sign.into();
    }
    if let [first @ 0xc6..=0xc7, second @ (0x40..=0x7e | 0xa1..=0xfe)] = *bytes {
        // 157 characters start with the same byte.
        let column = second - if second < 0x80 { 0x40 } else { 0x62 };
        let index = usize::from(first - 0xc6) * 157 + usize::from(column);
        let mut signs = ("ヾゝゞ々".chars())
            .chain('ぁ'..='ん')
            .chain('ァ'..='ヶ')
            .chain("ДЕЁЖЗИЙКЛМ".chars())
            .chain('У'..='Я')
            .chain("абвгдеё".chars())
            .chain('ж'..='я')
            .chain('①'..='⑩')
            .chain('⑴'..='⑽');
        if let Some(sign) = index.checked_sub(63).and_then(|index| signs.nth(index)) {
            return sign.into();
        }
    }
    decode_part(encoding_rs::BIG5, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Written by libX11 1.8.7 in the UTF-8 locales of these countries.
    #[test]
    fn reads_text_that_switches_character_sets() {
        for (bytes, text) in [
            // Vietnam and the United States.
            (&b"vi\x1b%G\xe1\xbb\x87\x1b%@t "[..], "việt "),
            (b"\x1b-B\xa3\x1b-A\xf3d\x1b-B\xbc", "Łódź"),
            (b"\x1b-C\xc6u \xf8i", "Ĉu ĝi"),
            (b"\x1b-D\xc0da\x1b-B\xbei \x1b-D\xf3", "Ādaži ķ"),
            (b"\x1b-F\xc5\xeb\xeb\xdc\xe4\xe1", "Ελλάδα"),
            (
                b"\x1b-L\xbf\xe0\xd8\xd2\xd5\xe2, \xdc\xd8\xe0",
                "Привет, мир",
            ),
            (b"\x1b-Y\xb4ok\xa1", "“ok”"),
            (b"\x1b-_\xd0", "Ŵ"),
            (b"\x1b-b\xbduf", "œuf"),
            (b"caf\xe9", "café"),
            (b"\x1b$(CGQ19\x1b(B abc", "한국 abc"),
            // Japan.
            (b"2026\x1b$(BG/\x1b(B12\x1b$(B7n", "2026年12月"),
            (b"\x1b)I\xb6\xc5 ok", "ｶﾅ ok"),
            // China.
            (b"\x1b$(ADc:C#,\x1b(Bok", "你好，ok"),
            // Taiwan.
            (b"\x1b%/2\x80\x8bbig5-0\x02\xbbO\xa5_101", "臺北101"),
            (
                b"\x1b%/2\x80\x93big5-0\x02\xc6\xaf\xc7b\xc7\xb4\xc7\xe8\xc7\xe9\xc7\xfc",
                "かナЖя①⑽",
            ),
            // Hong Kong.
            (
                b"\x1b%/2\x80\x90big5hkscs-0\x02\xad\xbb\xb4\xe4 ok",
                "香港 ok",
            ),
            // Thailand.
            (b"\x1b-T\xe4\xb7\xc2 ok", "ไทย ok"),
        ] {
            assert_eq!(decode(bytes).as_deref(), Some(text));
        }
    }

    // Written by libX11 1.8.7 too. Windows reads these signs as `10～20`, `－5`, `∕` and so on.
    #[test]
    fn keeps_signs_that_windows_reads_as_other_characters() {
        for (bytes, text) in [
            (
                &b"10\x1b$(B!A\x1b(B20\x1b$(B!]\x1b(B5\x1b$(B!B"[..],
                "10〜20−5‖",
            ),
            (b"\x1b$(C\"&#-!+", "～－∥"),
            (b"\x1b$(A!*!$", "―・"),
            (
                b"\x1b%/2\x80\x97big5-0\x02\xa2A\xa2B\xa1E\xa1\xe3\xa1\xc2\xa1N\xa1\xf3\xa1\xf2",
                "／＼•∼‾､☉♁",
            ),
        ] {
            assert_eq!(decode(bytes).as_deref(), Some(text));
        }
    }

    #[test]
    fn rewrites_only_messages_whose_text_needs_it() {
        let commit = |text: &[u8]| Request::Commit {
            input_method_id: 1,
            input_context_id: 2,
            data: CommitData::Chars {
                commited: text.to_vec(),
                syncronous: false,
            },
        };
        let preedit = |text: &[u8]| Request::PreeditDraw {
            input_method_id: 1,
            input_context_id: 2,
            caret: 3,
            chg_first: 4,
            chg_length: 5,
            status: xim::PreeditDrawStatus::empty(),
            preedit_string: text.to_vec(),
            feedbacks: vec![xim::Feedback::UNDERLINE; 4],
        };
        let rewrite = |request: &Request| {
            let mut message = vec![0; request.size()];
            xim::write(request, &mut message);
            with_utf8(&message).map(|message| xim::read::<Request>(&message).unwrap())
        };

        let (from, to) = (
            b"vi\x1b%G\xe1\xbb\x87\x1b%@t",
            "\x1b%Gviệt\x1b%@".as_bytes(),
        );
        assert_eq!(rewrite(&commit(from)), Some(commit(to)));
        assert_eq!(rewrite(&preedit(from)), Some(preedit(to)));

        // UTF-8 already, no text, Hebrew from a server in an old locale, and a text that would be
        // too long for a message.
        for text in [to, b"", b"\x1b-H\xf9", &[0xe9; 40_000]] {
            assert_eq!(rewrite(&commit(text)), None);
            assert_eq!(rewrite(&preedit(text)), None);
        }
    }

    #[test]
    fn falls_through_for_invalid_big5_trail_bytes() {
        for first in 0xc6..=0xc7 {
            for second in (0x7f..=0xa0).chain(std::iter::once(0xff)) {
                let bytes = [first, second];
                let expected = decode_part(encoding_rs::BIG5, &bytes);
                assert_eq!(
                    decode_big5(&bytes),
                    expected,
                    "unexpected decoding for Big5 bytes {first:#04x} {second:#04x}",
                );
            }
        }
        assert_eq!(decode_big5(b"\xc6\xa1"), "ヾ");
        assert_eq!(decode_big5(b"\xc6\x7f"), "\u{FFFD}\x7f");
        assert_eq!(decode_big5(b"\xc7\x7f"), "\u{FFFD}\x7f");
        assert_eq!(decode_big5(b"\xc7\x80"), "\u{FFFD}");
        assert_eq!(decode_big5(b"\xc7\xa0"), "\u{FFFD}");
        assert_eq!(decode_big5(b"\xc6\xff"), "\u{FFFD}");
        assert_eq!(decode_big5(b"\xc7\xff"), "\u{FFFD}");
        assert_eq!(
            decode(b"\x1b%/2\x80\x8bbig5-0\x02\xc6\x7f\xc7\x80").as_deref(),
            Some("\u{FFFD}\x7f\u{FFFD}"),
        );
    }

    #[test]
    fn preserves_controls_and_spaces_in_double_byte_gl_sets() {
        for (bytes, text) in [
            (&b"\x1b$(BG/\nG/\x1b(B"[..], "年\n年"),
            (b"\x1b$(BG/\tG/\x1b(B", "年\t年"),
            (b"\x1b$(BG/\r\nG/\x1b(B", "年\r\n年"),
            (b"\x1b$(BG/ 7n\x1b(B", "年 月"),
            (b"\x1b$(BG/\x7fG/\x1b(B", "年\x7f年"),
            (b"\x1b$(B\nG/\x1b(B", "\n年"),
            (b"\x1b$(B!\nG/\x1b(B", "\u{FFFD}\n年"),
            (b"\x1b$(ADc\n:C\x1b(B", "你\n好"),
            (b"\x1b$(ADc\t:C\x1b(B", "你\t好"),
            (b"\x1b$(CGQ\n19\x1b(B", "한\n국"),
            (b"\x1b$(CGQ\t19\x1b(B", "한\t국"),
            (b"\x1b$(BG/\nG/\xe9\x1b(B", "年\n年é"),
        ] {
            assert_eq!(decode(bytes).as_deref(), Some(text), "bytes: {bytes:?}");
        }
    }
}
