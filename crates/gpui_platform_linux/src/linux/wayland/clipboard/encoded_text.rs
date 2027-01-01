use super::{ClipboardItem, Connection, DataOffer, ReceiveData};

#[derive(Clone, Copy)]
enum Encoding {
    Latin1,
    Utf16,
    Utf16Le,
    Utf16Be,
}

// Parameters such as format, delsp and application-specific metadata do not
// change the charset. A semicolon inside a quoted value is not a separator.
fn parameter_value(input: &str) -> Option<(&str, &str)> {
    if let Some(quoted) = input.strip_prefix('"') {
        let mut escaped = false;
        for (i, byte) in quoted.bytes().enumerate() {
            if (byte < b' ' && byte != b'\t') || byte == 127 {
                return None;
            }
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                let rest = quoted[i + 1..].trim_start_matches([' ', '\t']);
                return Some((
                    &quoted[..i],
                    if rest.is_empty() {
                        rest
                    } else {
                        rest.strip_prefix(';')?
                    },
                ));
            }
        }
        return None;
    }
    let (value, rest) = input.split_once(';').unwrap_or((input, ""));
    Some((token(value)?, rest))
}

fn token(value: &str) -> Option<&str> {
    let s = value.trim_matches([' ', '\t']);
    (!s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?=".contains(&b)))
    .then_some(s)
}

fn value_eq_ignore_ascii_case(raw_value: &str, expected: &str) -> bool {
    let mut expected_bytes = expected.bytes();
    let mut escaped = false;
    for ch in raw_value.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
            continue;
        }
        let Some(expected_byte) = expected_bytes.next() else {
            return false;
        };
        if !ch.is_ascii() || !(ch as u8).eq_ignore_ascii_case(&expected_byte) {
            return false;
        }
    }
    !escaped && expected_bytes.next().is_none()
}

fn encoding(mime: &str) -> Option<Encoding> {
    let (media, mut rest) = mime.split_once(';')?;
    if !media
        .trim_matches([' ', '\t'])
        .eq_ignore_ascii_case("text/plain")
    {
        return None;
    }
    let mut charset = None;
    let mut format = false;
    let mut delsp = false;
    while !rest.is_empty() {
        rest = rest.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            break;
        }
        if let Some(after_semi) = rest.strip_prefix(';') {
            rest = after_semi;
            continue;
        }
        let (key, raw) = rest.split_once('=')?;
        let key = token(key)?;
        let (value, next) = parameter_value(raw.trim_start_matches([' ', '\t']))?;
        rest = next;
        if key.eq_ignore_ascii_case("charset") {
            if charset.replace(value).is_some() {
                return None;
            }
        } else if key.eq_ignore_ascii_case("format") {
            if format
                || !(value_eq_ignore_ascii_case(value, "flowed")
                    || value_eq_ignore_ascii_case(value, "fixed"))
            {
                return None;
            }
            format = true;
        } else if key.eq_ignore_ascii_case("delsp") {
            if delsp
                || !(value_eq_ignore_ascii_case(value, "yes")
                    || value_eq_ignore_ascii_case(value, "no"))
            {
                return None;
            }
            delsp = true;
        }
    }
    match charset? {
        s if value_eq_ignore_ascii_case(s, "utf-16le") => Some(Encoding::Utf16Le),
        s if value_eq_ignore_ascii_case(s, "utf-16be") => Some(Encoding::Utf16Be),
        s if value_eq_ignore_ascii_case(s, "utf-16") => Some(Encoding::Utf16),
        s if value_eq_ignore_ascii_case(s, "iso-8859-1") => Some(Encoding::Latin1),
        _ => None,
    }
}

fn decode_bytes(bytes: Vec<u8>, encoding: Encoding) -> Option<String> {
    let text: String = match encoding {
        Encoding::Latin1 => bytes.into_iter().map(char::from).collect(),
        order => {
            // Generic UTF-16 needs a BOM. Never silently reverse an explicit order.
            let (bytes, decode): (&[u8], fn([u8; 2]) -> u16) = match bytes.as_slice() {
                [0xff, 0xfe, rest @ ..] if !matches!(order, Encoding::Utf16Be) => {
                    (rest, u16::from_le_bytes)
                }
                [0xfe, 0xff, rest @ ..] if !matches!(order, Encoding::Utf16Le) => {
                    (rest, u16::from_be_bytes)
                }
                [0xff, 0xfe, ..] | [0xfe, 0xff, ..] => return None,
                raw if matches!(order, Encoding::Utf16Le) => (raw, u16::from_le_bytes),
                raw if matches!(order, Encoding::Utf16Be) => (raw, u16::from_be_bytes),
                _ => return None,
            };
            let (pairs, tail) = bytes.as_chunks::<2>();
            if !tail.is_empty() {
                return None;
            }
            char::decode_utf16(pairs.iter().copied().map(decode))
                .collect::<Result<String, _>>()
                .ok()?
        }
    };
    Some(if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text
    })
}

impl<T: ReceiveData> DataOffer<T> {
    pub(super) fn read_encoded_text(&self, connection: &Connection) -> Option<ClipboardItem> {
        self.read_encoded_text_matching(connection, |_| true)
    }

    pub(super) fn read_encoded_text_matching(
        &self,
        connection: &Connection,
        accept: impl Fn(&str) -> bool,
    ) -> Option<ClipboardItem> {
        let mut tried = 0u8;
        for mime in &self.mime_types {
            let Some(encoding) = encoding(mime) else {
                continue;
            };
            let bit = 1 << encoding as u8;
            if tried & bit != 0 {
                continue;
            }
            tried |= bit;
            let bytes = self.read_bytes(connection, mime)?;
            if let Some(text) = decode_bytes(bytes, encoding)
                && accept(&text)
            {
                return Some(ClipboardItem::new_string(text));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        os::{fd::BorrowedFd, unix::net::UnixStream},
    };

    struct Source<'a>(&'a str, &'a [u8]);

    impl ReceiveData for Source<'_> {
        fn receive_data(&self, mime: String, fd: BorrowedFd<'_>) -> bool {
            assert_eq!(mime, self.0);
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(self.1)
                .unwrap();
            true
        }
    }

    #[test]
    fn request_the_original_text_type_and_decode_its_bytes() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        for (mime, bytes, expected) in [
            (
                "text/plain;charset=utf-16le;delsp=yes",
                &[65, 0][..],
                Some("A"),
            ),
            (
                "text/plain; DelSp=No; format=flowed; Charset=\"ISO-8859-1\"",
                &[0xe9][..],
                Some("é"),
            ),
            (
                r#"text/plain;name="a;\"b";charset=utf-16be;x-test=ok"#,
                &[0, 66][..],
                Some("B"),
            ),
            (
                "text/plain;charset=utf-16",
                &[0xff, 0xfe, 65, 0][..],
                Some("A"),
            ),
            (
                "text/plain;charset=utf-16",
                &[0xfe, 0xff, 0, 66][..],
                Some("B"),
            ),
            ("text/plain;charset=utf-16", &[65, 0][..], None),
            (
                "text/plain;charset=utf-16le",
                &[0xff, 0xfe, 65, 0][..],
                Some("A"),
            ),
            (
                "text/plain;charset=utf-16be",
                &[0xff, 0xfe, 65, 0][..],
                None,
            ),
            (
                "text/plain;format=flowed;charset=utf-16le",
                &[65, 0][..],
                Some("A"),
            ),
            (
                "text/plain;charset=iso-8859-1;format=flowed",
                &b"caf\xe9\r\n"[..],
                Some("café\n"),
            ),
            (
                r#"Text/Plain; CHARSET="UTF-16BE""#,
                &[0xd8, 0x3d, 0xde, 0][..],
                Some("😀"),
            ),
            ("text/plain;charset=utf-16le", &[0][..], None),
            ("text/plain;charset=utf-16be", &[0xd8, 0][..], None),
            ("text/plain;charset=utf-16le; ", &[65, 0][..], Some("A")),
            ("text/plain;charset=utf-16le;\t ", &[65, 0][..], Some("A")),
            (
                "text/plain;; charset=utf-16le; ; format=flowed;",
                &[65, 0][..],
                Some("A"),
            ),
            (
                r#"text/plain; ; charset="utf\-16le"; format="fl\owed"; delsp="y\es"; "#,
                &[65, 0][..],
                Some("A"),
            ),
            (
                r#"text/plain;charset="\U\T\F\-16\B\E""#,
                &[0, 66][..],
                Some("B"),
            ),
            (
                r#"text/plain;charset="ISO\-8859\-1";format="fi\xed";delsp="n\o""#,
                &[0xe9][..],
                Some("é"),
            ),
            (
                r#"text/plain;name="a\\";charset="utf\-16";;"#,
                &[0xff, 0xfe, 65, 0][..],
                Some("A"),
            ),
        ] {
            let mut offer = DataOffer::new(Source(mime, bytes));
            offer.add_mime_type(mime.into());
            assert_eq!(
                offer.read_encoded_text(&connection),
                expected.map(|s| ClipboardItem::new_string(s.into()))
            );
        }
    }

    struct MultiSource<'a>(&'a [(&'a str, &'a [u8])]);

    impl ReceiveData for MultiSource<'_> {
        fn receive_data(&self, mime: String, fd: BorrowedFd<'_>) -> bool {
            let (_, bytes) = self.0.iter().find(|(offered, _)| *offered == mime).unwrap();
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(bytes)
                .unwrap();
            true
        }
    }

    #[test]
    fn try_next_supported_type_when_previous_payload_cannot_be_decoded() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let first = "text/plain;charset=utf-16le";
        let second = "text/plain;charset=iso-8859-1";
        let invalid_utf16 = [0x00, 0xd8]; // Unpaired UTF-16 surrogate.
        let latin1 = [0xe9];
        let offered = [(first, &invalid_utf16[..]), (second, &latin1[..])];
        let mut offer = DataOffer::new(MultiSource(&offered));
        offer.add_mime_type(first.into());
        offer.add_mime_type(second.into());

        assert_eq!(
            offer.read_encoded_text(&connection),
            Some(ClipboardItem::new_string("é".into()))
        );
    }

    #[test]
    fn reads_each_encoding_once_even_when_the_offer_repeats_it() {
        #[derive(Default)]
        struct Repeated(std::cell::Cell<usize>);

        impl ReceiveData for Repeated {
            fn receive_data(&self, mime: String, fd: BorrowedFd<'_>) -> bool {
                self.0.set(self.0.get() + 1);
                let data = if mime.ends_with("iso-8859-1") { 65 } else { 0 };
                File::from(fd.try_clone_to_owned().unwrap())
                    .write_all(&[data])
                    .unwrap();
                true
            }
        }

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(Repeated::default());
        for mime in [
            "text/plain;charset=utf-16le",
            "text/plain;charset=utf-16le",
            "text/plain;charset=UTF-16LE;format=flowed",
            "text/plain;charset=iso-8859-1",
        ] {
            offer.add_mime_type(mime.into());
        }
        assert_eq!(
            offer.read_encoded_text(&connection),
            Some(ClipboardItem::new_string("A".into()))
        );
        assert_eq!(offer.inner.0.get(), 2);
    }

    #[test]
    fn ignore_other_or_ambiguous_formats() {
        for mime in [
            "text/plain;delsp=maybe;charset=utf-16le",
            "text/plain;delsp=yes;delsp=no;charset=utf-16le",
            "text/plain;name=\"unclosed;charset=utf-16le",
            "text/plain;name=\"quoted\"bad;charset=utf-16le",
            "text/plain;bad key=value;charset=utf-16le",
            "text/plain;name=\"hidden;charset=utf-16le\"",
            "text/plain;name=x\r\n;charset=utf-16le",
            "text/plain;charset=utf-16le;name=\"x;y\";CHARSET=iso-8859-1",
            "text/html;charset=utf-16le",
            "text/plain;charset=utf-8",
            "text/plain;charset=utf-16le;charset=utf-16be",
            "text/plain;format=flowed;charset=unknown",
            "text/plain;charset=utf-16le;format=flowed;format=fixed",
            r#"text/plain;charset="utf-16le\""#,
            r#"text/plain;charset="utf-16le\\""#,
            r#"text/plain;charset="utf-16le\"#,
            r#"text/plain;charset="utf-16le"extra"#,
            "text/plain;charset=\"utf-16\x00le\"",
            "text/plain;charset=\"utf-16\\\x00le\"",
            "text/plain;charset=\"utf-16\\\x7fle\"",
            "text/plain;charset=\"utf-16\r\nle\"",
            "text/plain; ;",
            "text/plain;charset=utf-16le; \n",
            r#"text/plain;charset="utf-16le";format="fl\owed";format="fixed""#,
            r#"text/plain;charset="utf-16le";delsp="y\es";delsp="no""#,
            r#"text/plain;charset="utf\-16le";charset=utf-16be"#,
            r#"text/plain;charset="utf-16le";format="fl\ow";delsp="yes""#,
            r#"text/plain;charset="utf-16le";delsp="y\e""#,
            r#"text/plain;name="a\\";charset="utf-16le\";x=1"#,
            r#"text/plain;charset="utf-16l\é""#,
            r#"text/plain;charset=utf\-16le"#,
        ] {
            assert!(encoding(mime).is_none());
        }
        assert!(!value_eq_ignore_ascii_case("utf-16le\\", "utf-16le"));
    }
}
