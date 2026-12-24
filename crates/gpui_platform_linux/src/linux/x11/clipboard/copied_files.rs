use super::*;
use crate::linux::copied_files::{copied_files, paths_from_uri_list};

impl Inner {
    /// Reads the files that another program copied, and the text it offers for them.
    pub(super) fn read_copied_files(
        &self,
        reader: &XContext,
        selection: ClipboardKind,
        targets: &[Atom],
    ) -> Option<ClipboardItem> {
        let read = |target| {
            let is_offered =
                self.atom_of(selection) == self.atoms.CLIPBOARD && targets.contains(&target);
            let deadline = Instant::now() + LONG_TIMEOUT_DUR;
            is_offered
                .then(|| self.read_single(reader, selection, target, deadline))?
                .ok()
                .filter(|data| data.format == target)
        };
        let paths = paths_from_uri_list(&read(self.atoms.URI_LIST)?.bytes)?;
        let text = read(self.atoms.UTF8_STRING)
            .and_then(|data| String::from_utf8(data.bytes).ok())
            .map(ClipboardItem::new_string);
        Some(copied_files(paths, text))
    }
}
