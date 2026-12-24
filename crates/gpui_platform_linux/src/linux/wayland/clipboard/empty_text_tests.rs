use super::*;
use std::os::unix::net::UnixStream;

struct Source;

impl ReceiveData for Source {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        if mime_type == "image/png" {
            File::from(fd.try_clone_to_owned().unwrap())
                .write_all(b"png")
                .unwrap();
        }
    }
}

#[test]
fn an_image_is_pasted_when_the_text_beside_it_is_empty() {
    let (client, _server) = UnixStream::pair().unwrap();
    let connection = Connection::from_socket(client).unwrap();
    let mut offer = DataOffer::new(Source);
    offer.add_mime_type(TEXT_MIME_TYPES[0].into());
    offer.add_mime_type("image/png".into());
    let preferences = ClipboardImagePreferences::new(&[]);
    assert_eq!(
        offer
            .read_text(&connection)
            .or_else(|| offer.read_image(&connection, &preferences)),
        Some(Image::from_bytes(ImageFormat::PNG, b"png".to_vec()).into())
    );
}
