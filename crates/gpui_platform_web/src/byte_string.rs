//! Conversions between HTTP header bytes and JavaScript's `ByteString`, where each character
//! stands for one byte.

use gpui::http_client::http::{HeaderMap, HeaderName, HeaderValue};
use std::borrow::Cow;

pub(crate) fn from_bytes(bytes: &[u8]) -> String {
    let extra = bytes.iter().filter(|byte| !byte.is_ascii()).count();
    let mut out = String::with_capacity(bytes.len() + extra);
    out.extend(bytes.iter().copied().map(char::from));
    out
}

/// Returns `None` when the text has a character above `U+00FF`, which no `ByteString` has.
pub(crate) fn to_bytes(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|character| u8::try_from(character).ok())
        .collect()
}

fn value_to_byte_string(value: &HeaderValue) -> Cow<'_, str> {
    match value.to_str() {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => Cow::Owned(from_bytes(value.as_bytes())),
    }
}

/// One value for each header name. `Headers.set` replaces the value of a name, so repeated
/// headers are joined the way `Headers.append` joins them.
pub(crate) fn request_headers(
    headers: &HeaderMap,
) -> impl Iterator<Item = (&HeaderName, Cow<'_, str>)> {
    headers.keys().map(|name| {
        let mut values = headers.get_all(name).iter();
        let first = value_to_byte_string(
            values
                .next()
                .expect("every key from HeaderMap::keys has at least one value"),
        );
        let Some(second) = values.next() else {
            return (name, first);
        };

        let second = value_to_byte_string(second);
        let mut joined = String::with_capacity(first.len() + 2 + second.len());
        joined.push_str(&first);
        joined.push_str(", ");
        joined.push_str(&second);
        for value in values {
            joined.push_str(", ");
            joined.push_str(&value_to_byte_string(value));
        }
        (name, Cow::Owned(joined))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_bytes_survive_the_browser() {
        let utf8 = "filename=\"Übersicht.pdf\"".as_bytes();
        let text = from_bytes(utf8);
        assert_eq!(text, "filename=\"Ã\u{9c}bersicht.pdf\"");
        assert_eq!(to_bytes(&text).as_deref(), Some(utf8));
        assert_eq!(to_bytes("é").as_deref(), Some(&[0xe9][..]));
        assert_eq!(to_bytes("ф"), None);
    }

    #[test]
    fn repeated_request_headers_keep_every_value() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("anthropic-beta", "first"),
            ("accept", "text/event-stream"),
            ("anthropic-beta", "second"),
        ] {
            headers.append(name, value.parse().unwrap());
        }

        let sent: Vec<_> = request_headers(&headers)
            .map(|(name, value)| (name.as_str(), value))
            .collect();

        assert_eq!(
            sent,
            [
                ("anthropic-beta", Cow::from("first, second")),
                ("accept", Cow::from("text/event-stream")),
            ]
        );
        assert!(matches!(sent[0].1, Cow::Owned(_)));
        assert!(matches!(sent[1].1, Cow::Borrowed(_)));
    }

    #[test]
    fn request_headers_encodes_non_ascii_and_joins_three_values() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-disposition",
            HeaderValue::from_bytes("filename=\"Übersicht.pdf\"".as_bytes()).unwrap(),
        );
        headers.append("x-multi", HeaderValue::from_static("one"));
        headers.append("x-multi", HeaderValue::from_bytes(b"caf\xe9").unwrap());
        headers.append("x-multi", HeaderValue::from_static("three"));

        let sent: Vec<_> = request_headers(&headers)
            .map(|(name, value)| (name.as_str(), value))
            .collect();

        assert_eq!(
            sent,
            [
                (
                    "content-disposition",
                    Cow::from("filename=\"Ã\u{9c}bersicht.pdf\""),
                ),
                ("x-multi", Cow::from("one, caf\u{e9}, three")),
            ]
        );
        assert!(matches!(sent[0].1, Cow::Owned(_)));
        assert!(matches!(sent[1].1, Cow::Owned(_)));
    }
}
