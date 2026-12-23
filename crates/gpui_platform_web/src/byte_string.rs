//! Conversions between HTTP header bytes and JavaScript's `ByteString`, where each character
//! stands for one byte.

use gpui::http_client::http::{HeaderMap, HeaderName};

pub(crate) fn from_bytes(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

/// Returns `None` when the text has a character above `U+00FF`, which no `ByteString` has.
pub(crate) fn to_bytes(text: String) -> Option<Vec<u8>> {
    let mut bytes = text.into_bytes();
    if bytes.is_ascii() {
        return Some(bytes);
    }

    let mut read = bytes
        .chunks_exact(16)
        .take_while(|chunk| chunk.is_ascii())
        .count()
        * 16;
    while bytes[read].is_ascii() {
        read += 1;
    }
    let mut write = read;
    while read < bytes.len() {
        let byte = bytes[read];
        if byte.is_ascii() {
            bytes[write] = byte;
            read += 1;
        } else if matches!(byte, 0xC2 | 0xC3) {
            bytes[write] = ((byte & 0x03) << 6) | (bytes[read + 1] & 0x3F);
            read += 2;
        } else {
            return None;
        }
        write += 1;
    }
    bytes.truncate(write);
    Some(bytes)
}

/// One value for each header name. `Headers.set` replaces the value of a name, so repeated
/// headers are joined the way `Headers.append` joins them.
pub(crate) fn request_headers(headers: &HeaderMap) -> impl Iterator<Item = (&HeaderName, String)> {
    headers.keys().map(|name| {
        let values: Vec<String> = headers
            .get_all(name)
            .iter()
            .map(|value| from_bytes(value.as_bytes()))
            .collect();
        (name, values.join(", "))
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
        assert_eq!(to_bytes(text).as_deref(), Some(utf8));
        assert_eq!(to_bytes("é".to_owned()).as_deref(), Some(&[0xe9][..]));
        assert_eq!(to_bytes("ф".to_owned()), None);

        let ascii = "text/html; charset=utf-8".to_owned();
        let ascii_ptr = ascii.as_ptr();
        let ascii_bytes = to_bytes(ascii).unwrap();
        assert_eq!(ascii_bytes, b"text/html; charset=utf-8");
        assert_eq!(ascii_bytes.as_ptr(), ascii_ptr);

        let all_bytes: Vec<u8> = (0u8..=u8::MAX).collect();
        let encoded = from_bytes(&all_bytes);
        let encoded_ptr = encoded.as_ptr();
        let decoded = to_bytes(encoded).unwrap();
        assert_eq!(decoded, all_bytes);
        assert_eq!(decoded.as_ptr(), encoded_ptr);

        assert_eq!(to_bytes(format!("{}\u{0100}", "a".repeat(33))), None);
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
                ("anthropic-beta", "first, second".to_owned()),
                ("accept", "text/event-stream".to_owned()),
            ]
        );
    }
}
