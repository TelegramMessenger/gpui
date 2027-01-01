use super::*;
use std::os::unix::net::UnixStream;

#[test]
fn invalid_utf8_falls_back_to_the_other_text_type() {
    struct Source(&'static str);

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            let bytes: &[u8] = if mime_type == self.0 {
                &[0xff]
            } else {
                assert!(matches!(
                    mime_type.as_str(),
                    "UTF8_STRING" | "text/plain;charset=utf-8"
                ));
                "café\r\n".as_bytes()
            };
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(bytes)
                .unwrap();
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let mime = "text/plain;charset=utf-8";
    for (invalid, valid) in [(mime, "UTF8_STRING"), ("UTF8_STRING", mime)] {
        let mut offer = DataOffer::new(Source(invalid));
        offer.add_mime_type(invalid.into());
        offer.add_mime_type(invalid.into());
        offer.add_mime_type("text/html".into());
        assert_eq!(offer.read_text(&connection), None);
        offer.add_mime_type(valid.into());
        assert_eq!(
            offer.read_text(&connection),
            Some(ClipboardItem::new_string("café\n".into()))
        );
    }
}

#[test]
fn an_empty_text_gives_way_to_an_image() {
    struct Source {
        text: &'static [u8],
        image: &'static [u8],
        requests: std::cell::RefCell<Vec<String>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            let is_image = mime_type == "image/png";
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(if is_image { self.image } else { self.text })
                .unwrap();
            self.requests.borrow_mut().push(mime_type);
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let preferences = ClipboardImagePreferences::new(&[]);
    let text_type = "text/plain;charset=utf-8";
    let image: ClipboardItem = Image::from_bytes(ImageFormat::PNG, b"png".to_vec()).into();
    let text = |text: &str| ClipboardItem::new_string(text.into());
    for (sent_text, sent_image, expected, requests) in [
        (&b""[..], &b"png"[..], image, 2),
        (b"text", b"png", text("text"), 1),
        (b"", b"", text(""), 2),
    ] {
        let mut offer = DataOffer::new(Source {
            text: sent_text,
            image: sent_image,
            requests: Default::default(),
        });
        offer.add_mime_type(text_type.into());
        offer.add_mime_type("image/png".into());
        assert_eq!(
            offer.read_text_or_image(&connection, &preferences),
            Some(expected)
        );
        assert_eq!(
            *offer.inner.requests.borrow(),
            [text_type, "image/png"][..requests]
        );
    }
}

#[test]
fn text_with_damaged_utf8_is_pasted_without_a_better_type() {
    struct Source;

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            let bytes: &[u8] = match mime_type.as_str() {
                "UTF8_STRING" => "naïve\r\n".as_bytes(),
                "image/png" => b"png",
                _ => b"na\xefve\r\nend",
            };
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(bytes)
                .unwrap();
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let preferences = ClipboardImagePreferences::new(&[]);
    let text = |text: &str| Some(ClipboardItem::new_string(text.into()));
    let image: ClipboardItem = Image::from_bytes(ImageFormat::PNG, b"png".to_vec()).into();
    let damaged = "text/plain;charset=utf-8";
    for (mime_types, expected) in [
        (&["text/plain"][..], text("na\u{fffd}ve\nend")),
        (&[damaged], text("na\u{fffd}ve\nend")),
        (&[damaged, "UTF8_STRING"], text("naïve\n")),
        (&[damaged, "image/png"], Some(image)),
    ] {
        let mut offer = DataOffer::new(Source);
        for &mime_type in mime_types {
            offer.add_mime_type(mime_type.into());
        }
        let pasted = offer.read_text_or_image(&connection, &preferences);
        assert_eq!(pasted, expected, "{mime_types:?}");
    }
}

#[test]
fn only_the_drag_offer_can_authorize_a_file_transfer() {
    #[derive(PartialEq)]
    struct Source(u32);

    impl ReceiveData for Source {
        fn receive_data(&self, _: String, _: BorrowedFd<'_>) -> bool {
            panic!("checking an offer should not request data");
            true
        }
    }

    let mut clipboard = DataOffer::new(Source(1));
    clipboard.add_mime_type(FILE_LIST_MIME_TYPE.into());
    let mut drag = DataOffer::new(Source(2));
    drag.add_mime_type("text/plain".into());
    let mut offers = [clipboard, drag];
    assert!(!DataOffer::offers_files(&offers, &Source(2)));
    assert!(!DataOffer::offers_files(&offers, &Source(3)));
    offers[1].add_mime_type(FILE_LIST_MIME_TYPE.into());
    assert!(DataOffer::offers_files(&offers, &Source(2)));
}

#[test]
fn invalid_utf8_retries_rfc2045_utf8_aliases_at_most_once() {
    struct Source {
        valid_mime: &'static str,
        requests: std::cell::RefCell<Vec<String>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            self.requests.borrow_mut().push(mime_type.clone());
            let bytes: &[u8] = if mime_type == self.valid_mime {
                "café\r\n".as_bytes()
            } else {
                &[0xff]
            };
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(bytes)
                .unwrap();
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let alias = "text/plain; charset=UTF-8";
    let flowed = "text/plain; charset=utf-8; format=flowed";
    let mut offer = DataOffer::new(Source {
        valid_mime: flowed,
        requests: Default::default(),
    });
    for mime in [
        "text/plain;charset=utf-8",
        "text/plain;charset=utf-8",
        alias,
        alias,
        flowed,
    ] {
        offer.add_mime_type(mime.into());
    }
    assert_eq!(
        offer.read_text(&connection),
        Some(ClipboardItem::new_string("café\n".into()))
    );
    assert_eq!(
        *offer.inner.requests.borrow(),
        ["text/plain;charset=utf-8", alias, flowed]
    );
}

#[test]
fn invalid_utf8_checks_all_utf8_candidates_after_preferred_types_fail() {
    struct Source {
        requests: std::cell::RefCell<Vec<String>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            self.requests.borrow_mut().push(mime_type.clone());
            let bytes: &[u8] = match mime_type.as_str() {
                "text/plain; charset=UTF-8" => b"ok",
                _ => &[0xff],
            };
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(bytes)
                .unwrap();
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let alias = "text/plain; charset=UTF-8";
    let mut offer = DataOffer::new(Source {
        requests: Default::default(),
    });
    for mime in ["text/plain;charset=utf-8", "UTF8_STRING", alias] {
        offer.add_mime_type(mime.into());
    }
    assert_eq!(
        offer.read_text(&connection),
        Some(ClipboardItem::new_string("ok".into()))
    );
    assert_eq!(
        *offer.inner.requests.borrow(),
        ["text/plain;charset=utf-8", "UTF8_STRING", alias]
    );
}

#[test]
fn invalid_utf8_retry_stops_immediately_on_stalled_transfer() {
    #[derive(Default)]
    struct Source {
        requests: std::cell::RefCell<Vec<(String, Option<File>)>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            let mut file = File::from(fd.try_clone_to_owned().unwrap());
            let held = match mime_type.as_str() {
                "text/plain;charset=utf-8" => {
                    file.write_all(&[0xff]).unwrap();
                    None
                }
                "UTF8_STRING" => Some(file),
                _ => {
                    file.write_all(b"ok").unwrap();
                    None
                }
            };
            self.requests.borrow_mut().push((mime_type, held));
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let preferences = ClipboardImagePreferences::new(&[]);
    let mut offer = DataOffer::new(Source::default());
    for mime in [
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "text/plain; charset=UTF-8",
    ] {
        offer.add_mime_type(mime.into());
    }
    assert_eq!(offer.read_text_or_image(&connection, &preferences), None);
    let requests = offer.inner.requests.take();
    let requested_mimes: Vec<&str> = requests.iter().map(|(mime, _)| mime.as_str()).collect();
    assert_eq!(requested_mimes, ["text/plain;charset=utf-8", "UTF8_STRING"]);
    assert!(offer.stalled.get());
}

#[test]
fn invalid_utf8_limits_distinct_text_transfers() {
    #[derive(Default)]
    struct Source(Cell<usize>);

    impl ReceiveData for Source {
        fn receive_data(&self, _: String, fd: BorrowedFd<'_>) -> bool {
            self.0.set(self.0.get() + 1);
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(&[0xff])
                .unwrap();
            true
        }
    }

    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let mut offer = DataOffer::new(Source::default());
    for i in 0..8 {
        let mime = format!("text/plain; charset=utf-8; x-id={i}");
        offer.add_mime_type(mime.clone());
        offer.add_mime_type(mime);
    }
    let preferences = ClipboardImagePreferences::new(&[]);
    assert_eq!(
        offer.read_text_or_image(&connection, &preferences),
        Some(ClipboardItem::new_string("\u{fffd}".into()))
    );
    assert_eq!(offer.inner.0.get(), 4);
}
