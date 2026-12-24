use super::*;
use std::os::unix::net::UnixStream;

#[test]
fn invalid_utf8_falls_back_to_the_other_text_type() {
    struct Source(&'static str);

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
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
fn only_the_drag_offer_can_authorize_a_file_transfer() {
    #[derive(PartialEq)]
    struct Source(u32);

    impl ReceiveData for Source {
        fn receive_data(&self, _: String, _: BorrowedFd<'_>) {
            panic!("checking an offer should not request data");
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
