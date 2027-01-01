use super::*;
use crate::linux::copied_files::{copied_files, paths_from_uri_list};

impl<T: ReceiveData> DataOffer<T> {
    /// Reads the files that another program copied, and the text it offers for them.
    pub(super) fn read_copied_files(&self, connection: &Connection) -> Option<ClipboardItem> {
        if !self.has_mime_type(FILE_LIST_MIME_TYPE) {
            return None;
        }
        let paths = paths_from_uri_list(&self.read_bytes(connection, FILE_LIST_MIME_TYPE)?)?;
        Some(copied_files(paths, self.read_text(connection)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ClipboardEntry, ExternalPaths};
    use std::{os::unix::net::UnixStream, path::PathBuf};

    #[test]
    fn copied_files_are_read_as_paths_with_their_text() {
        struct Source(&'static str);

        impl ReceiveData for Source {
            fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
                let bytes = if mime_type == "text/uri-list" {
                    self.0
                } else {
                    "text"
                };
                File::from(fd.try_clone_to_owned().unwrap())
                    .write_all(bytes.as_bytes())
                    .unwrap();
                true
            }
        }

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let read = |uri_list, mime_types: &[&str]| {
            let mut offer = DataOffer::new(Source(uri_list));
            for &mime_type in mime_types {
                offer.add_mime_type(mime_type.into());
            }
            let item = offer.read_copied_files(&connection)?;
            Some(item.entries)
        };
        let files = "file:///tmp/a%20b.txt\r\nfile:///tmp/c.txt\r\n";
        let paths = ["/tmp/a b.txt", "/tmp/c.txt"].map(PathBuf::from);
        let paths = ClipboardEntry::ExternalPaths(ExternalPaths(paths.into_iter().collect()));
        let text = ClipboardEntry::from("text".to_owned());

        assert_eq!(
            read(files, &["text/uri-list", "UTF8_STRING"]),
            Some(vec![paths.clone(), text])
        );
        assert_eq!(read(files, &["text/uri-list"]), Some(vec![paths]));
        assert_eq!(read(files, &["UTF8_STRING"]), None);
        assert_eq!(
            read(
                "https://example.invalid/",
                &["text/uri-list", "UTF8_STRING"]
            ),
            None
        );
    }
}
