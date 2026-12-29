use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
use smallvec::SmallVec;
use std::path::PathBuf;
use url::Url;

/// The path that a `file` URL names on this computer. Programs can put the name of the computer into
/// the URL, so that others don't take the file for one of theirs.
/// <https://wiki.freedesktop.org/Specifications/XDND/>
fn local_file_path(url: &Url) -> Option<PathBuf> {
    // `Url::to_file_path` ignores the scheme and would turn `trash:///a.txt` into `/a.txt`.
    if url.scheme() != "file" || url.path().contains("%00") {
        return None;
    }
    let names_this_computer = url
        .host_str()
        .is_some_and(|host| gethostname::gethostname().eq_ignore_ascii_case(host));
    if !names_this_computer {
        return url.to_file_path().ok();
    }
    let url = Url::parse(&format!("file://{}", url.path())).ok()?;
    url.to_file_path().ok()
}

/// The most files that a `text/uri-list` names. A person can drag thousands of photos at once.
const MAX_URI_FILES: usize = 65_536;

/// How many lines of a `text/uri-list` are read. Most of the others are comments.
const MAX_URI_LINES: usize = 2 * MAX_URI_FILES;

/// Reads the local file paths that a `text/uri-list` names.
pub(super) fn parse_uri_list(uri_list: &str) -> SmallVec<[PathBuf; 2]> {
    uri_list
        .lines()
        .take(MAX_URI_LINES)
        .filter_map(|uri| Url::parse(uri).ok())
        .filter_map(|url| local_file_path(&url))
        .take(MAX_URI_FILES)
        .collect()
}

/// Reads the paths of the local files that a `text/uri-list` names, if it names any.
pub(super) fn paths_from_uri_list(uri_list: &[u8]) -> Option<ExternalPaths> {
    let paths = parse_uri_list(std::str::from_utf8(uri_list).ok()?);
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

    #[test]
    fn a_uri_list_names_local_files() {
        let paths = |uri_list: &str| paths_from_uri_list(uri_list.as_bytes());
        let files = ["/tmp/a b.txt", "/tmp/c.txt"].map(PathBuf::from);
        assert_eq!(
            paths("# comment\r\nfile:///tmp/a%20b.txt\r\ntrash:///d.txt\r\nfile:///tmp/c.txt\r\n"),
            Some(ExternalPaths(files.iter().cloned().collect()))
        );
        // The name of this computer.
        let name = gethostname::gethostname().into_string().unwrap();
        assert_eq!(
            paths(&format!("file://{name}/tmp/a%20b.txt\r\n")),
            Some(ExternalPaths([files[0].clone()].into_iter().collect()))
        );
        assert_eq!(paths("file://another-computer.invalid/tmp/c.txt"), None);
        assert_eq!(paths("https://example.invalid/"), None);
        assert_eq!(paths(""), None);
        assert_eq!(paths_from_uri_list(b"file:///\xff"), None);
    }

    #[test]
    fn a_uri_list_names_a_limited_number_of_files() {
        let names = |count: usize| {
            (0..count)
                .map(|index| format!("file:///tmp/{index}\r\n"))
                .collect::<String>()
        };
        let paths = parse_uri_list(&names(5_000));
        assert_eq!(paths.len(), 5_000);
        let paths = parse_uri_list(&names(200_000));
        assert_eq!(paths.len(), MAX_URI_FILES);
        assert_eq!(paths[0], PathBuf::from("/tmp/0"));
        let last = MAX_URI_FILES - 1;
        assert_eq!(paths[last], PathBuf::from(format!("/tmp/{last}")));

        let list = format!(
            "{}file:///tmp/late\r\n",
            "# comment\r\n".repeat(MAX_URI_LINES)
        );
        assert!(parse_uri_list(&list).is_empty());
        let list = format!("{}file:///tmp/early\r\n", "# comment\r\n".repeat(100));
        assert_eq!(parse_uri_list(&list).len(), 1);
    }

    #[test]
    fn rejects_file_uris_with_embedded_nul_bytes() {
        assert_eq!(paths_from_uri_list(b"file:///tmp/a%00b.txt\r\n"), None);
        let name = gethostname::gethostname().into_string().unwrap();
        assert_eq!(
            paths_from_uri_list(format!("file://{name}/tmp/a%00b.txt\r\n").as_bytes()),
            None
        );
    }

}
