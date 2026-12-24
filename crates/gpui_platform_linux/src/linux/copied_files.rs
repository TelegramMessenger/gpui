use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
use smallvec::SmallVec;
use url::Url;

/// Reads the paths of the local files that a `text/uri-list` names, if it names any.
pub(super) fn paths_from_uri_list(uri_list: &[u8]) -> Option<ExternalPaths> {
    let paths = std::str::from_utf8(uri_list)
        .ok()?
        .lines()
        .filter_map(|uri| Url::parse(uri).ok())
        // `Url::to_file_path` ignores the scheme and would turn `trash:///a.txt` into `/a.txt`.
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .collect::<SmallVec<_>>();
    (!paths.is_empty()).then_some(ExternalPaths(paths))
}

/// The clipboard item for copied files, whose text, if any, follows their paths.
pub(super) fn copied_files(paths: ExternalPaths, text: Option<ClipboardItem>) -> ClipboardItem {
    let mut item = ClipboardItem::from(ClipboardEntry::ExternalPaths(paths));
    item.entries
        .extend(text.into_iter().flat_map(ClipboardItem::into_entries));
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_uri_list_names_local_files() {
        let paths = |uri_list: &str| paths_from_uri_list(uri_list.as_bytes());
        let files = ["/tmp/a b.txt", "/tmp/c.txt"].map(PathBuf::from);
        assert_eq!(
            paths("# comment\r\nfile:///tmp/a%20b.txt\r\ntrash:///d.txt\r\nfile:///tmp/c.txt\r\n"),
            Some(ExternalPaths(files.into_iter().collect()))
        );
        assert_eq!(paths("https://example.invalid/"), None);
        assert_eq!(paths(""), None);
        assert_eq!(paths_from_uri_list(b"file:///\xff"), None);
    }
}
