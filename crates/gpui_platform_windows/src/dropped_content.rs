//! Images and text that another application drags over a window.
use gpui::{
    ClipboardImagePreferences, ClipboardItem, ExternalContent, ExternalContentKinds, ImageFormat,
};
use windows::Win32::{
    Foundation::S_OK,
    System::{
        Com::{
            CoTaskMemFree, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM,
            STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
        },
        Ole::{CF_UNICODETEXT, ReleaseStgMedium},
    },
};

use crate::clipboard::{
    FILE_CONTENTS_FORMAT, FILE_DESCRIPTORS_FORMAT, LockedGlobal, image_entry, image_format,
    order_images, utf16_text,
};

const MAX_FORMATS: usize = 256;
const MAX_FILES: usize = 64;

/// What to read after a drop: at most one image and then one text.
#[derive(Clone, Default)]
pub(crate) struct DroppedContent {
    image: Option<(FORMATETC, ImageFormat)>,
    text: Option<FORMATETC>,
}

impl DroppedContent {
    /// Chooses among the offered formats without asking for an image or a text.
    pub(crate) fn choose(data: &IDataObject, accepted: ExternalContentKinds) -> Self {
        if accepted.is_empty() {
            return Self::default();
        }
        let formats = offered_formats(data);
        let image = || {
            let best = best_image(&formats).map(|(id, format)| (format_etc(id, -1), format));
            // Chromium offers the image of a web page as a file, which a bitmap can't replace.
            if best
                .as_ref()
                .is_some_and(|(_, format)| *format != ImageFormat::BMP)
            {
                return best;
            }
            image_file(data, &formats).or(best)
        };
        let text = CF_UNICODETEXT.0;
        Self {
            image: accepted.image.then(image).flatten(),
            text: (accepted.text && formats.contains(&text)).then(|| format_etc(text, -1)),
        }
    }

    pub(crate) fn kinds(&self) -> ExternalContentKinds {
        ExternalContentKinds {
            image: self.image.is_some(),
            text: self.text.is_some(),
        }
    }

    /// Asks the source for the content. OLE only lends `data` during a call, so this waits.
    pub(crate) fn read(self, data: &IDataObject) -> Option<ClipboardItem> {
        let image = self.image.and_then(|(from, format)| {
            let bytes = read(data, &from)?;
            image_entry(u32::from(from.cfFormat), format, &bytes)
        });
        let text = self
            .text
            .and_then(|from| ExternalContent::text_entry(&utf16_text(&read(data, &from)?)));
        let entries: Vec<_> = image.into_iter().chain(text).collect();
        (!entries.is_empty()).then_some(ClipboardItem { entries })
    }
}

fn format_etc(id: u16, index: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: index,
        tymed: (TYMED_HGLOBAL.0 | TYMED_ISTREAM.0) as u32,
    }
}

fn offered_formats(data: &IDataObject) -> Vec<u16> {
    let mut formats = Vec::new();
    // SAFETY: OLE lends a live data object. `Next` fills one format at a time, whose device
    // description, if any, belongs to the caller.
    unsafe {
        let Ok(offered) = data.EnumFormatEtc(DATADIR_GET.0 as u32) else {
            return formats;
        };
        let mut format = [FORMATETC::default()];
        while formats.len() < MAX_FORMATS && offered.Next(&mut format, None) == S_OK {
            CoTaskMemFree(Some(format[0].ptd as *const _));
            formats.push(format[0].cfFormat);
        }
    }
    formats
}

/// The image that a paste would take too.
fn best_image(formats: &[u16]) -> Option<(u16, ImageFormat)> {
    let images = formats.iter().map(|id| u32::from(*id));
    let mut images: Vec<_> = images
        .filter_map(|id| Some((id, image_format(id)?)))
        .collect();
    order_images(&mut images, Some(&ClipboardImagePreferences::default()));
    let (id, format) = images.into_iter().next()?;
    Some((u16::try_from(id).ok()?, format))
}

/// The first image among the files that the source offers without having them on disk.
fn image_file(data: &IDataObject, formats: &[u16]) -> Option<(FORMATETC, ImageFormat)> {
    let [descriptors, contents] =
        [*FILE_DESCRIPTORS_FORMAT, *FILE_CONTENTS_FORMAT].map(|id| id as u16);
    if !formats.contains(&descriptors) || !formats.contains(&contents) {
        return None;
    }
    let names = file_names(&read(data, &format_etc(descriptors, -1))?);
    names.into_iter().enumerate().find_map(|(index, name)| {
        let (_, extension) = name.rsplit_once('.')?;
        let format = ImageFormat::from_extension(extension)?;
        Some((format_etc(contents, index as i32), format))
    })
}

/// Reads a `FILEGROUPDESCRIPTORW`: the number of files, then a `FILEDESCRIPTORW` for each.
fn file_names(bytes: &[u8]) -> Vec<String> {
    const DESCRIPTOR_SIZE: usize = 592;
    const NAME_OFFSET: usize = 72;

    let Some((count, files)) = bytes.split_first_chunk() else {
        return Vec::new();
    };
    let count = u32::from_le_bytes(*count) as usize;
    let files = files.chunks_exact(DESCRIPTOR_SIZE);
    files
        .take(count.min(MAX_FILES))
        .map(|file| utf16_text(&file[NAME_OFFSET..]))
        .collect()
}

fn read(data: &IDataObject, format: &FORMATETC) -> Option<Vec<u8>> {
    // SAFETY: OLE lends a live data object, and the caller of `GetData` owns the medium. Its
    // `tymed` says which field of the union is set, and nothing uses it after its release.
    unsafe {
        let mut medium = data.GetData(format).ok()?;
        let bytes = read_medium(&medium);
        ReleaseStgMedium(&mut medium);
        bytes.filter(|bytes| !bytes.is_empty())
    }
}

/// # Safety
/// `medium` has to be what `IDataObject::GetData` returned.
unsafe fn read_medium(medium: &STGMEDIUM) -> Option<Vec<u8>> {
    if medium.tymed == TYMED_HGLOBAL.0 as u32 {
        // SAFETY: The type of the medium says that this field is set.
        let locked = LockedGlobal::lock(unsafe { medium.u.hGlobal })?;
        let bytes = locked.as_bytes();
        return (bytes.len() <= ExternalContent::MAX_BYTES).then(|| bytes.to_vec());
    }
    if medium.tymed != TYMED_ISTREAM.0 as u32 {
        return None;
    }
    // SAFETY: The type of the medium says that this field is set.
    let stream = unsafe { medium.u.pstm.as_ref() }?;
    // Sources often leave the stream at its end, where they finished writing. One that can't seek
    // is read from where it is.
    // SAFETY: The stream is live, and its new position isn't asked for.
    let _ = unsafe { stream.Seek(0, STREAM_SEEK_SET, None) };
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let mut read = 0;
        // SAFETY: `chunk` is writable for as many bytes as the stream may write.
        let result = unsafe {
            stream.Read(
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                Some(&mut read),
            )
        };
        result.ok().ok()?;
        if read == 0 {
            return Some(bytes);
        }
        bytes.extend_from_slice(chunk.get(..read as usize)?);
        if bytes.len() > ExternalContent::MAX_BYTES {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::image_format_id;
    use windows::Win32::{
        System::{
            Com::{STGMEDIUM_0, STREAM_SEEK_END},
            Ole::{CF_DIB, CF_DIBV5},
        },
        UI::Shell::SHCreateMemStream,
    };

    #[test]
    fn a_stream_is_read_from_its_start() {
        // SAFETY: The memory stream is live for all calls, and the medium is released once.
        let bytes = unsafe {
            let stream = SHCreateMemStream(Some(b"image")).unwrap();
            stream.Seek(0, STREAM_SEEK_END, None).unwrap();
            let mut medium = STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: std::mem::ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            };
            let bytes = read_medium(&medium);
            ReleaseStgMedium(&mut medium);
            bytes
        };
        assert_eq!(bytes.as_deref(), Some(&b"image"[..]));
    }

    #[test]
    fn the_image_is_chosen_as_for_a_paste() {
        let png = image_format_id(&ImageFormat::PNG).unwrap() as u16;
        let bitmaps = [CF_UNICODETEXT.0, CF_DIB.0, CF_DIBV5.0];
        assert_eq!(best_image(&bitmaps), Some((CF_DIBV5.0, ImageFormat::BMP)));
        assert_eq!(
            best_image(&[CF_DIBV5.0, png]),
            Some((png, ImageFormat::PNG))
        );
        assert_eq!(best_image(&[CF_UNICODETEXT.0]), None);
    }

    #[test]
    fn file_names_are_read_within_the_descriptors() {
        let mut bytes = 3_u32.to_le_bytes().to_vec();
        for name in ["notes.txt", "a cat.PNG"] {
            let mut file = vec![0; 592];
            let name = name.encode_utf16().flat_map(u16::to_le_bytes);
            for (byte, at) in name.zip(72..) {
                file[at] = byte;
            }
            bytes.extend(file);
        }
        assert_eq!(file_names(&bytes), ["notes.txt", "a cat.PNG"]);
        assert_eq!(file_names(&bytes[..600]), ["notes.txt"]);
        assert!(file_names(&bytes[..3]).is_empty());
        bytes[0] = 1;
        assert_eq!(file_names(&bytes), ["notes.txt"]);
    }
}
