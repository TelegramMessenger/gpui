use super::*;
use crate::linux::copied_files::{copied_files, paths_from_uri_list};

impl Inner {
    /// Reads the files that another program copied, and the text it offers for them.
    pub(super) fn read_copied_files(
        &self,
        reader: &XContext,
        selection: ClipboardKind,
        targets: &[Atom],
    ) -> Result<Option<ClipboardItem>> {
        let is_silent = std::cell::Cell::new(false);
        let read = |target| {
            let is_offered =
                self.atom_of(selection) == self.atoms.CLIPBOARD && targets.contains(&target);
            if !is_offered || is_silent.get() {
                return None;
            }
            let deadline = Instant::now() + LONG_TIMEOUT_DUR;
            let data = self.read_single(reader, selection, target, deadline);
            // An owner that did not answer in time is not asked again.
            is_silent.set(data.is_err() && Instant::now() >= deadline);
            data.ok().filter(|data| data.format == target)
        };
        let files = self.files_and_text(|target| Some(read(target)?.bytes));
        if files.is_none() && is_silent.get() {
            return Err(Error::ContentNotAvailable);
        }
        Ok(files)
    }

    /// The files that this application copied, and the text that it offers for them.
    pub(super) fn own_copied_files(&self, data: &[Arc<ClipboardData>]) -> Option<ClipboardItem> {
        self.files_and_text(|target| {
            let data = data.iter().find(|data| data.format == target)?;
            Some(data.bytes.clone())
        })
    }

    fn files_and_text(&self, read: impl Fn(Atom) -> Option<Vec<u8>>) -> Option<ClipboardItem> {
        let paths = paths_from_uri_list(&read(self.atoms.URI_LIST)?)?;
        let text = read(self.atoms.UTF8_STRING)
            .and_then(|text| String::from_utf8(text).ok())
            .map(normalize_clipboard_line_endings)
            .map(ClipboardItem::new_string);
        Some(copied_files(paths, text))
    }
}
