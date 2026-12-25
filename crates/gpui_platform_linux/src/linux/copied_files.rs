use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
use smallvec::SmallVec;
use std::path::PathBuf;
use url::Url;

/// The path that a `file` URL names on this computer. Programs can put the name of the computer into
/// the URL, so that others don't take the file for one of theirs.
/// <https://wiki.freedesktop.org/Specifications/XDND/>
fn local_file_path(url: &Url) -> Option<PathBuf> {
    // `Url::to_file_path` ignores the scheme and would turn `trash:///a.txt` into `/a.txt`.
    if url.scheme() != "file" {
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

/// Reads the local file paths that a `text/uri-list` names.
pub(super) fn parse_uri_list(uri_list: &str) -> SmallVec<[PathBuf; 2]> {
    uri_list
        .lines()
        .filter_map(|uri| Url::parse(uri).ok())
        .filter_map(|url| local_file_path(&url))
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
}
