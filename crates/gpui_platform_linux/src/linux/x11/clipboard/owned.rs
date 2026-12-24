use super::{Clipboard, ClipboardData, Result, WaitConfig, into_unknown};
use gpui::{ClipboardEntry, ClipboardItem, ClipboardKind, Image};
use x11rb::protocol::xproto::ConnectionExt as _;

enum Buffer<'a> {
    Text(&'a mut String),
    Image(&'a mut Image),
}

/// Only move a buffer the selection can reproduce byte for byte. The text
/// of a file list or several entries would lose the original boundaries.
fn buffer(item: &mut ClipboardItem, kind: ClipboardKind) -> Option<Buffer<'_>> {
    let [entry] = item.entries.as_mut_slice() else {
        return None;
    };
    match entry {
        ClipboardEntry::String(string) => Some(Buffer::Text(&mut string.text)),
        ClipboardEntry::Image(image) => match kind {
            ClipboardKind::Standard => Some(Buffer::Image(image)),
            ClipboardKind::Primary => None,
        },
        ClipboardEntry::ExternalPaths(_) => None,
    }
}

impl Clipboard {
    /// Return the part the client needs to keep for a local paste, including
    /// text metadata and image identity. The selection server owns the bytes.
    pub(in crate::linux::x11) fn set_owned(
        &self,
        mut item: ClipboardItem,
        kind: ClipboardKind,
        wait: WaitConfig,
    ) -> Result<ClipboardItem> {
        let Some(buffer) = buffer(&mut item, kind) else {
            self.set(&item, kind, wait)?;
            return Ok(item);
        };
        let data = match buffer {
            Buffer::Text(text) => ClipboardData {
                bytes: std::mem::take(text).into_bytes(),
                format: self.inner.atoms.UTF8_STRING,
            },
            Buffer::Image(image) => {
                let conn = &self.inner.server.conn;
                let atom = conn.intern_atom(false, image.format.mime_type().as_bytes());
                let atom = atom.map_err(into_unknown)?.reply();
                ClipboardData {
                    bytes: std::mem::take(&mut image.bytes),
                    format: atom.map_err(into_unknown)?.atom,
                }
            }
        };
        self.inner.write(vec![data.into()], kind, wait)?;
        Ok(item)
    }

    /// Read the original bytes without applying text or image conversions.
    pub(in crate::linux::x11) fn restore(
        &self,
        mut item: ClipboardItem,
        kind: ClipboardKind,
    ) -> Option<ClipboardItem> {
        if let Some(buffer) = buffer(&mut item, kind) {
            let selection = self.inner.selection_of(kind);
            let bytes = selection.data.read().as_ref()?.first()?.bytes.clone();
            match buffer {
                Buffer::Text(text) => *text = String::from_utf8(bytes).ok()?,
                Buffer::Image(image) => image.bytes = bytes,
            }
        }
        Some(item)
    }
}
