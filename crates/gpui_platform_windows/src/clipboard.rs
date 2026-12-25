use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt as _, OsStringExt as _},
    path::Path,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::Result;
use itertools::Itertools;
use windows::Win32::{
    Foundation::{E_ACCESSDENIED, HANDLE, HGLOBAL, HWND, POINT},
    System::{
        DataExchange::{
            CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats,
            GetClipboardData, GetClipboardFormatNameW, GetClipboardOwner, OpenClipboard,
            RegisterClipboardFormatW, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
    },
    UI::Shell::{DROPFILES, DragQueryFileW, HDROP},
};
use windows::core::{Owned, PCWSTR};

use gpui::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString, ExternalPaths,
    Image, ImageDecodeLimits, ImageFormat,
};

use crate::platform::shell_path;

const DRAGDROP_GET_FILES_COUNT: u32 = 0xFFFFFFFF;

static CLIPBOARD_HASH_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal text hash")));
static CLIPBOARD_METADATA_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GPUI internal metadata")));
static CLIPBOARD_PNG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("PNG")));

static CLIPBOARD_GIF_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("GIF")));
static CLIPBOARD_JPEG_FORMAT: LazyLock<u32> =
    LazyLock::new(|| register_clipboard_format(windows::core::w!("JFIF")));

fn image_format_id(format: &ImageFormat) -> Result<u32> {
    match format.mime_type() {
        "image/png" => Ok(*CLIPBOARD_PNG_FORMAT),
        "image/gif" => Ok(*CLIPBOARD_GIF_FORMAT),
        "image/jpeg" => Ok(*CLIPBOARD_JPEG_FORMAT),
        mime => {
            let name = windows::core::HSTRING::from(mime);
            // SAFETY: `name` owns the null-terminated UTF-16 string for the call.
            let id = unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) };
            anyhow::ensure!(id != 0, "could not register clipboard format {mime}");
            Ok(id)
        }
    }
}

fn image_format(id: u32) -> Option<ImageFormat> {
    if id == CF_DIB.0 as u32 || id == CF_DIBV5.0 as u32 {
        return Some(ImageFormat::BMP);
    }
    if id < 0xc000 {
        return None;
    }
    if id == *CLIPBOARD_PNG_FORMAT {
        return Some(ImageFormat::PNG);
    }
    if id == *CLIPBOARD_GIF_FORMAT {
        return Some(ImageFormat::GIF);
    }
    if id == *CLIPBOARD_JPEG_FORMAT {
        return Some(ImageFormat::JPEG);
    }
    let mut buffer = [0u16; 256];
    // SAFETY: the binding passes the length of the writable buffer.
    let len = unsafe { GetClipboardFormatNameW(id, &mut buffer) };
    let name = String::from_utf16(&buffer[..len as usize]).ok()?;
    ImageFormat::from_mime_type(&name)
}

fn register_clipboard_format(format: PCWSTR) -> u32 {
    let ret = unsafe { RegisterClipboardFormatW(format) };
    if ret == 0 {
        panic!(
            "Error when registering clipboard format: {}",
            std::io::Error::last_os_error()
        );
    }
    log::debug!(
        "Registered clipboard format {} as {}",
        unsafe { format.display() },
        ret
    );
    ret
}

fn get_clipboard_data(format: u32) -> Option<LockedGlobal> {
    let global = HGLOBAL(unsafe { GetClipboardData(format).ok() }?.0);
    LockedGlobal::lock(global)
}

/// An image of `item` in the formats that other programs read: PNG, unless `item` has one,
/// `CF_DIBV5` when it has transparency, and `CF_DIB`, from which Windows makes every other
/// bitmap format.
fn image_fallbacks(item: &ClipboardItem) -> Vec<(u32, Vec<u8>)> {
    let limits = ImageDecodeLimits::default();
    let images = item.entries().iter().filter_map(|entry| match entry {
        ClipboardEntry::Image(image) if image.format != ImageFormat::SVG => Some(image),
        _ => None,
    });
    // The clipboard keeps one image of a format, the last. The bitmap has to show the same one.
    let png = images
        .clone()
        .rfind(|image| image.format == ImageFormat::PNG);
    let frame = images
        .filter(|image| png.is_none_or(|png| std::ptr::eq(*image, png)))
        .find_map(|image| {
            crate::wic::decode_first_frame(image.bytes(), limits)
                .map_err(|error| {
                    log::debug!("No clipboard fallbacks for {:?}: {error:#}", image.format)
                })
                .ok()
        });
    let Some(frame) = frame else {
        return Vec::new();
    };

    let mut fallbacks = Vec::new();
    if png.is_none() {
        match crate::wic::encode_png(&frame, limits) {
            Ok(png) => fallbacks.push((*CLIPBOARD_PNG_FORMAT, png)),
            Err(error) => log::debug!("No clipboard PNG fallback: {error:#}"),
        }
    }
    if frame.has_transparency() {
        fallbacks.push((CF_DIBV5.0 as u32, crate::wic::encode_dibv5(&frame)));
    }
    fallbacks.push((CF_DIB.0 as u32, crate::wic::encode_dib(&frame)));
    fallbacks
}

pub(crate) fn write_to_clipboard(owner: HWND, item: ClipboardItem) {
    let result: Result<()> = (|| {
        let formats = prepare_formats(&item)?;
        if formats.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(!owner.is_invalid(), "missing clipboard owner");
        let Some(_clip) = ClipboardGuard::open(Some(owner)) else {
            return Ok(());
        };
        // SAFETY: The guard keeps the clipboard open for the live platform HWND.
        unsafe { EmptyClipboard()? };
        // SAFETY: This only queries the owner assigned by EmptyClipboard.
        anyhow::ensure!(
            unsafe { GetClipboardOwner()? } == owner,
            "lost clipboard ownership"
        );
        publish_formats(formats, |format, global| {
            // SAFETY: The unlocked allocation belongs to us until the call succeeds.
            unsafe { SetClipboardData(format, Some(HANDLE(global.0)))? };
            Ok(())
        })
    })();

    if let Err(e) = result {
        log::error!("Failed to write to clipboard: {e}");
    }
}

fn publish_formats<T>(
    formats: Vec<(u32, T)>,
    mut set: impl FnMut(u32, &T) -> Result<()>,
) -> Result<()> {
    for (format, data) in formats {
        set(format, &data)?;
        // Only a successful SetClipboardData transfers ownership to Windows.
        std::mem::forget(data);
    }
    Ok(())
}

fn prepare_formats(item: &ClipboardItem) -> Result<Vec<(u32, Owned<HGLOBAL>)>> {
    let mut formats = Vec::new();
    let mut paths = DropFiles::default();
    let mut file_index = None;
    let mut text = joined_string(item);
    for entry in item.entries() {
        match entry {
            ClipboardEntry::String(_) => {
                if let Some(text) = text.take() {
                    prepare_string(&text, &mut formats)?;
                }
            }
            ClipboardEntry::Image(image) => {
                formats.push((
                    image_format_id(&image.format)?,
                    global_bytes(image.bytes())?,
                ));
            }
            ClipboardEntry::ExternalPaths(files) => {
                for path in files.paths() {
                    file_index.get_or_insert(formats.len());
                    anyhow::ensure!(path.to_str().is_some(), "invalid UTF-16 clipboard path");
                    paths.push(path)?;
                }
            }
        }
    }
    if let Some(index) = file_index {
        formats.insert(index, (CF_HDROP.0 as u32, paths.into_global()?));
    }
    for (format, bytes) in image_fallbacks(item) {
        formats.push((format, global_bytes(&bytes)?));
    }
    Ok(formats)
}

/// The clipboard holds one `CF_UNICODETEXT`, so join the strings as macOS does.
fn joined_string(item: &ClipboardItem) -> Option<ClipboardString> {
    item.entries()
        .iter()
        .filter_map(|entry| match entry {
            ClipboardEntry::String(string) => Some(string.clone()),
            ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_) => None,
        })
        .reduce(|mut joined, string| {
            joined.text.push_str(&string.text);
            // It describes one of the strings, not the whole text.
            joined.metadata = None;
            joined
        })
}

pub(crate) fn read_from_clipboard(
    preferences: Option<&ClipboardImagePreferences>,
) -> Option<ClipboardItem> {
    let _clip = ClipboardGuard::open(None)?;

    let mut entries = Vec::new();
    let mut have_text = false;
    let mut images = Vec::new();
    let mut image_index = 0;
    let mut have_files = false;

    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };

        if !have_text && format == CF_UNICODETEXT.0 as u32 {
            if let Some(entry) = read_string() {
                entries.push(entry);
                have_text = true;
            }
        } else if !have_files && format == CF_HDROP.0 as u32 {
            if let Some(entry) = read_files() {
                entries.push(entry);
                have_files = true;
            }
        } else if let Some(image) = image_format(format) {
            if images.is_empty() {
                image_index = entries.len();
            }
            images.push((format, image));
        }
    }

    order_images(&mut images, preferences);
    if let Some(entry) = images
        .into_iter()
        .find_map(|(id, format)| read_image(id, format))
    {
        entries.insert(image_index, entry);
    }

    if entries.is_empty() {
        log_unsupported_clipboard_formats();
        return None;
    }
    Some(ClipboardItem {
        entries: without_empty_text(entries),
    })
}

fn without_empty_text(mut entries: Vec<ClipboardEntry>) -> Vec<ClipboardEntry> {
    if entries.len() > 1 {
        entries.retain(|entry| {
            !matches!(entry, ClipboardEntry::String(text) if text.text.is_empty() && text.metadata.is_none())
        });
    }
    entries
}

fn order_images(
    images: &mut [(u32, ImageFormat)],
    preferences: Option<&ClipboardImagePreferences>,
) {
    let dib_rank = |id: u32| u8::from(id == CF_DIB.0 as u32);
    if let Some(preferences) = preferences {
        images.sort_by_key(|(id, format)| (preferences.rank(format), dib_rank(*id)));
    } else {
        static BUILT_INS: LazyLock<ClipboardImagePreferences> =
            LazyLock::new(ClipboardImagePreferences::default);
        images.sort_by_key(|(id, format)| {
            if !BUILT_INS.formats().contains(format) {
                3u8
            } else if *id == CF_DIB.0 as u32 {
                2
            } else if *id == CF_DIBV5.0 as u32 {
                1
            } else {
                0
            }
        });
    }
}

pub(crate) fn with_file_names<F>(hdrop: HDROP, mut f: F)
where
    F: FnMut(OsString),
{
    let file_count = unsafe { DragQueryFileW(hdrop, DRAGDROP_GET_FILES_COUNT, None) };
    for file_index in 0..file_count {
        let filename_length = unsafe { DragQueryFileW(hdrop, file_index, None) } as usize;
        let mut buffer = vec![0u16; filename_length + 1];
        let ret = unsafe { DragQueryFileW(hdrop, file_index, Some(buffer.as_mut_slice())) };
        if ret == 0 {
            log::error!("unable to read file name of dragged file");
            continue;
        }
        f(OsString::from_wide(&buffer[..ret as usize]));
    }
}

/// The CF_HDROP file list used by both the clipboard and OLE drag-and-drop.
#[derive(Default)]
pub(crate) struct DropFiles {
    wide: Vec<u16>,
}

impl DropFiles {
    pub(crate) fn push(&mut self, path: &Path) -> Result<()> {
        let path = shell_path(path)?;
        let start = self.wide.len();
        self.wide.extend(path.as_os_str().encode_wide());
        if self.wide[start..].contains(&0) {
            self.wide.truncate(start);
            anyhow::bail!("file path contains a nul character");
        }
        self.wide.push(0);
        Ok(())
    }

    pub(crate) fn into_global(self) -> Result<Owned<HGLOBAL>> {
        let Self { mut wide } = self;
        anyhow::ensure!(!wide.is_empty(), "empty file list");
        wide.push(0);

        let header_size = std::mem::size_of::<DROPFILES>();
        // SAFETY: The allocation holds the DROPFILES header followed by `wide`. GlobalLock
        // returns aligned memory and the header size keeps the path list u16-aligned.
        unsafe {
            let global = Owned::new(GlobalAlloc(
                GMEM_MOVEABLE,
                header_size + std::mem::size_of_val(wide.as_slice()),
            )?);
            let ptr = GlobalLock(*global);
            anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
            ptr.cast::<DROPFILES>().write(DROPFILES {
                pFiles: header_size as u32,
                pt: POINT::default(),
                fNC: false.into(),
                fWide: true.into(),
            });
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                ptr.cast::<u8>().add(header_size).cast::<u16>(),
                wide.len(),
            );
            GlobalUnlock(*global).ok();
            Ok(global)
        }
    }
}

fn global_bytes<T: Copy>(data: &[T]) -> Result<Owned<HGLOBAL>> {
    // SAFETY: The locked allocation has room for the entire slice and does not overlap it.
    unsafe {
        let global = Owned::new(GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(data))?);
        let ptr = GlobalLock(*global);
        anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as _, data.len());
        GlobalUnlock(*global).ok();
        Ok(global)
    }
}

fn get_clipboard_string(format: u32) -> Option<String> {
    let locked = get_clipboard_data(format)?;
    let bytes = locked.as_bytes();
    let words_len = bytes.len() / std::mem::size_of::<u16>();
    if words_len == 0 {
        return Some(String::new());
    }
    let slice = unsafe { std::slice::from_raw_parts(bytes.as_ptr() as *const u16, words_len) };
    let actual_len = slice.iter().position(|&c| c == 0).unwrap_or(words_len);
    Some(String::from_utf16_lossy(&slice[..actual_len]))
}

fn prepare_string(item: &ClipboardString, formats: &mut Vec<(u32, Owned<HGLOBAL>)>) -> Result<()> {
    // CF_UNICODETEXT is null-terminated, so replace embedded NUL characters with spaces.
    let text = item.text.replace('\0', " ").replace("\r\n", "\n");
    // Windows applications expect CRLF line endings in CF_UNICODETEXT.
    let wide: Vec<u16> = text
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain(Some(0))
        .collect_vec();
    formats.push((CF_UNICODETEXT.0 as u32, global_bytes(&wide)?));

    if let Some(metadata) = item.metadata.as_ref() {
        let hash_bytes = ClipboardString::text_hash(&text).to_ne_bytes();
        formats.push((*CLIPBOARD_HASH_FORMAT, global_bytes(&hash_bytes)?));

        let wide: Vec<u16> = metadata.encode_utf16().chain(Some(0)).collect_vec();
        formats.push((*CLIPBOARD_METADATA_FORMAT, global_bytes(&wide)?));
    }
    Ok(())
}

fn read_string() -> Option<ClipboardEntry> {
    // Normalize to LF so that apps the same line endings on every platform.
    let mut text = get_clipboard_string(CF_UNICODETEXT.0 as u32)?.replace("\r\n", "\n");
    let metadata = read_clipboard_metadata(&text);
    if metadata.is_none() && text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Some(ClipboardEntry::String(ClipboardString { text, metadata }))
}

fn read_clipboard_metadata(text: &str) -> Option<String> {
    let locked = get_clipboard_data(*CLIPBOARD_HASH_FORMAT)?;
    let hash_bytes: [u8; 8] = locked.as_bytes().get(..8)?.try_into().ok()?;
    let hash = u64::from_ne_bytes(hash_bytes);
    if hash != ClipboardString::text_hash(text) {
        return None;
    }
    get_clipboard_string(*CLIPBOARD_METADATA_FORMAT)
}

fn read_image(id: u32, format: ImageFormat) -> Option<ClipboardEntry> {
    let locked = get_clipboard_data(id)?;
    if locked.as_bytes().is_empty() {
        return None;
    }
    let bytes = if id == CF_DIB.0 as u32 || id == CF_DIBV5.0 as u32 {
        convert_dib_to_bmp(locked.as_bytes())?
    } else {
        locked.as_bytes().to_vec()
    };
    Some(ClipboardEntry::Image(Image::from_bytes(format, bytes)))
}

fn read_files() -> Option<ClipboardEntry> {
    // SAFETY: The clipboard stays open while DragQueryFileW borrows the HDROP handle.
    let hdrop = HDROP(unsafe { GetClipboardData(CF_HDROP.0 as u32) }.ok()?.0);
    file_entry(hdrop)
}

fn file_entry(hdrop: HDROP) -> Option<ClipboardEntry> {
    let mut filenames = Vec::new();
    with_file_names(hdrop, |name| filenames.push(std::path::PathBuf::from(name)));
    if filenames.is_empty() {
        return None;
    }
    Some(ClipboardEntry::ExternalPaths(ExternalPaths(
        filenames.into(),
    )))
}

/// Whether a DIB with a complete header is long enough for the rows it announces.
fn dib_holds_every_row(dib: &[u8]) -> Option<bool> {
    let header = u32::from_le_bytes(dib.get(0..4)?.try_into().ok()?);
    if header == 12 {
        let width = u64::from(u16::from_le_bytes(dib.get(4..6)?.try_into().ok()?));
        let height = u64::from(u16::from_le_bytes(dib.get(6..8)?.try_into().ok()?));
        let bits = u64::from(u16::from_le_bytes(dib.get(10..12)?.try_into().ok()?));
        if !matches!(bits, 1 | 4 | 8 | 24) {
            return Some(false);
        }
        // BITMAPCOREHEADER stores 3-byte RGBTRIPLE palette entries.
        let palette_bytes = if bits <= 8 { (1u64 << bits) * 3 } else { 0 };
        let stride = (width * bits).div_ceil(32) * 4;
        let rows = stride.checked_mul(height)?;
        let start = u64::from(header) + palette_bytes;
        return Some(start.checked_add(rows)? <= dib.len() as u64);
    }
    if header < 40 || dib.len() < 40 {
        return Some(false);
    }

    let dword = |at: usize| Some(u32::from_le_bytes(dib[at..at + 4].try_into().ok()?));
    let bits = u64::from(dword(12)? >> 16);
    let (compression, used) = (dword(16)?, dword(32)?);
    // Other compressions have no fixed size.
    if !matches!(compression, 0 | 3) {
        return Some(true);
    }
    let colors = match bits {
        1..=8 if used == 0 => 1 << bits,
        _ => u64::from(used),
    };
    let masks = if compression == 3 && header == 40 {
        12
    } else {
        0
    };
    // BI_RGB and BI_BITFIELDS store DWORD-aligned rows, top-down with a negative height.
    let stride = (u64::from(dword(4)?) * bits).div_ceil(32) * 4;
    let rows = stride.checked_mul(u64::from(dword(8)?.cast_signed().unsigned_abs()))?;
    let start = u64::from(header) + colors * 4 + masks;
    Some(start.checked_add(rows)? <= dib.len() as u64)
}

/// DIB is BMP without the 14-byte BITMAPFILEHEADER. Prepend one.
fn convert_dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if !dib_holds_every_row(dib)? {
        return None;
    }

    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    let file_size = u32::try_from(dib.len()).ok()?.checked_add(14)?;
    let pixel_offset = if header_size == 12 {
        let bit_count = u16::from_le_bytes(dib[10..12].try_into().ok()?);
        let palette_bytes = if bit_count <= 8 {
            (1u32 << bit_count) * 3
        } else {
            0
        };
        header_size.checked_add(14)?.checked_add(palette_bytes)?
    } else {
        let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
        let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
        let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
        let colors = if matches!(bit_count, 1..=8) && colors_used == 0 {
            1u32 << bit_count
        } else {
            colors_used
        };
        let mut offset = header_size
            .checked_add(14)?
            .checked_add(colors.checked_mul(4)?)?;
        if compression == 3 {
            // BI_BITFIELDS stores three masks after a 40-byte header. Some producers
            // repeat the embedded masks after larger headers too.
            let masks = dib.get(40..52)?;
            if header_size == 40 {
                offset = offset.checked_add(12)?;
            } else if dib.get(header_size as usize..)?.starts_with(masks) {
                // The first pixels can match the masks. Only skip a second copy if
                // there is still room for every DWORD-aligned row, including top-down DIBs.
                let width = u32::from_le_bytes(dib[4..8].try_into().ok()?);
                let height = i32::from_le_bytes(dib[8..12].try_into().ok()?).unsigned_abs();
                let stride = (u64::from(width) * u64::from(bit_count)).div_ceil(32) * 4;
                let pixels = stride.checked_mul(u64::from(height))?;
                let after_masks = offset.checked_add(12)?;
                if u64::from(after_masks).checked_add(pixels)? <= u64::from(file_size) {
                    offset = after_masks;
                }
            }
        }
        offset
    };
    if pixel_offset > file_size {
        return None;
    }

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]); // reserved
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

fn log_unsupported_clipboard_formats() {
    let count = unsafe { CountClipboardFormats() };
    let mut format = 0;
    for _ in 0..count {
        format = unsafe { EnumClipboardFormats(format) };
        let mut buffer = [0u16; 64];
        unsafe { GetClipboardFormatNameW(format, &mut buffer) };
        let format_name = String::from_utf16_lossy(&buffer);
        log::warn!(
            "Try to paste with unsupported clipboard format: {}, {}.",
            format,
            format_name
        );
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    /// Clipboard managers and remote desktop clients open the clipboard for a moment after
    /// each change, so wait for them instead of losing the copy or paste.
    fn open(owner: Option<HWND>) -> Option<Self> {
        const RETRY_FOR: Duration = Duration::from_millis(100);
        const RETRY_INTERVAL: Duration = Duration::from_millis(5);

        let started_at = Instant::now();
        loop {
            // SAFETY: Writers supply the live platform HWND; readers need no owner.
            match unsafe { OpenClipboard(owner) } {
                Ok(()) => return Some(Self),
                Err(e) if e.code() == E_ACCESSDENIED && started_at.elapsed() < RETRY_FOR => {
                    std::thread::sleep(RETRY_INTERVAL);
                }
                Err(e) => {
                    log::error!("Failed to open clipboard: {e}");
                    return None;
                }
            }
        }
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        if let Err(e) = unsafe { CloseClipboard() } {
            log::error!("Failed to close clipboard: {e}");
        }
    }
}

struct LockedGlobal {
    global: HGLOBAL,
    ptr: *const u8,
    size: usize,
}

impl LockedGlobal {
    fn lock(global: HGLOBAL) -> Option<Self> {
        let size = unsafe { GlobalSize(global) };
        let ptr = unsafe { GlobalLock(global) };
        if ptr.is_null() {
            return None;
        }
        Some(Self {
            global,
            ptr: ptr as *const u8,
            size,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }
}

impl Drop for LockedGlobal {
    fn drop(&mut self) {
        unsafe { GlobalUnlock(self.global).ok() };
    }
}

#[cfg(test)]
mod empty_text_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::ComApartment;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    fn files(paths: &[&str]) -> ClipboardEntry {
        ClipboardEntry::ExternalPaths(ExternalPaths(
            paths.iter().copied().map(Into::into).collect(),
        ))
    }

    #[test]
    fn clipboard_prepares_one_file_list_alongside_text_and_images() {
        let mut item = ClipboardItem::new_string_with_json_metadata("copy".into(), vec![5]);
        item.entries.extend([
            files(&[r"C:\Temp\雪.txt"]),
            Image::from_bytes(ImageFormat::PNG, vec![1, 2, 3]).into(),
            files(&[r"C:\Temp\🦀 folder"]),
        ]);
        let formats = prepare_formats(&item).unwrap();
        assert_eq!(
            formats.iter().map(|(id, _)| *id).collect_vec(),
            [
                CF_UNICODETEXT.0 as u32,
                *CLIPBOARD_HASH_FORMAT,
                *CLIPBOARD_METADATA_FORMAT,
                CF_HDROP.0 as u32,
                *CLIPBOARD_PNG_FORMAT,
            ]
        );
        let mut names = Vec::new();
        with_file_names(HDROP(formats[3].1.0), |name| names.push(name));
        assert_eq!(names, [r"C:\Temp\雪.txt", r"C:\Temp\🦀 folder"]);
    }

    fn png_fallback(item: &ClipboardItem) -> Option<Vec<u8>> {
        let mut fallbacks = image_fallbacks(item).into_iter();
        fallbacks.find_map(|(format, bytes)| (format == *CLIPBOARD_PNG_FORMAT).then_some(bytes))
    }

    #[test]
    fn clipboard_joins_string_entries_into_one_text() {
        for marked in 0..2 {
            let mut strings = ["first\n", "second"].map(|text| ClipboardString::new(text.into()));
            // It describes one of the strings, so the whole text comes without it.
            strings[marked].metadata = Some("[5]".into());
            let [first, second] = strings;
            let item = ClipboardItem {
                entries: vec![first.into(), files(&[r"C:\Temp\file.txt"]), second.into()],
            };
            let formats = prepare_formats(&item).unwrap();
            assert_eq!(
                formats.iter().map(|(id, _)| *id).collect_vec(),
                [CF_UNICODETEXT.0 as u32, CF_HDROP.0 as u32]
            );

            let text = LockedGlobal::lock(*formats[0].1).unwrap();
            let expected = "first\r\nsecond\0"
                .encode_utf16()
                .flat_map(u16::to_ne_bytes)
                .collect_vec();
            assert!(text.as_bytes().starts_with(&expected));
        }
    }

    #[test]
    fn clipboard_rejects_the_entire_item_if_any_path_is_invalid() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt as _, path::PathBuf};

        for invalid in [
            PathBuf::new(),
            PathBuf::from("C:\\bad\0name"),
            PathBuf::from(OsString::from_wide(&[0xd800])),
        ] {
            let mut item = ClipboardItem::new_string("copy".into());
            item.entries.extend([
                files(&[r"C:\Temp\valid.txt"]),
                ClipboardEntry::ExternalPaths(ExternalPaths([invalid].into_iter().collect())),
            ]);
            assert!(prepare_formats(&item).is_err());
        }
    }

    #[test]
    fn clipboard_skips_an_empty_drop_list() {
        // into_global appends the second NUL that terminates the empty list.
        let empty = DropFiles { wide: vec![0] }.into_global().unwrap();
        assert!(file_entry(HDROP(empty.0)).is_none());

        let mut files = DropFiles::default();
        let path = Path::new(r"C:\Temp\file.txt");
        files.push(path).unwrap();
        let data = files.into_global().unwrap();
        let Some(ClipboardEntry::ExternalPaths(paths)) = file_entry(HDROP(data.0)) else {
            panic!("missing clipboard file");
        };
        assert_eq!(paths.paths(), &[path.to_path_buf()]);
    }

    #[test]
    fn clipboard_omits_empty_file_lists_without_losing_other_formats() {
        let mut item = ClipboardItem {
            entries: vec![files(&[])],
        };
        assert!(prepare_formats(&item).unwrap().is_empty());
        item.entries
            .extend(ClipboardItem::new_string("copy".into()).entries);
        let formats = prepare_formats(&item).unwrap();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].0, CF_UNICODETEXT.0 as u32);
    }

    #[test]
    fn clipboard_resolves_relative_paths_for_the_receiving_process() {
        let item = ClipboardItem {
            entries: vec![files(&["relative.txt"])],
        };
        let formats = prepare_formats(&item).unwrap();
        let mut names = Vec::new();
        with_file_names(HDROP(formats[0].1.0), |name| {
            names.push(std::path::PathBuf::from(name))
        });
        assert_eq!(names, [std::path::absolute("relative.txt").unwrap()]);
    }

    #[test]
    fn clipboard_writes_file_paths_the_shell_can_open() {
        let item = ClipboardItem {
            entries: vec![files(&[
                r"\\?\C:\Temp\file.txt",
                r"\\?\UNC\server\share\file.txt",
                "C:/Temp/folder/file.txt",
            ])],
        };
        let formats = prepare_formats(&item).unwrap();
        let mut names = Vec::new();
        with_file_names(HDROP(formats[0].1.0), |name| names.push(name));
        assert_eq!(
            names,
            [
                r"C:\Temp\file.txt",
                r"\\server\share\file.txt",
                r"C:\Temp\folder\file.txt",
            ]
        );
    }

    #[test]
    fn clipboard_releases_failed_and_pending_formats_only() {
        use std::cell::Cell;

        struct Allocation<'a>(&'a Cell<bool>);
        impl Drop for Allocation<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let freed = [const { Cell::new(false) }; 3];
        let formats = vec![
            (CF_UNICODETEXT.0 as u32, Allocation(&freed[0])),
            (CF_HDROP.0 as u32, Allocation(&freed[1])),
            (*CLIPBOARD_PNG_FORMAT, Allocation(&freed[2])),
        ];
        let mut attempted = Vec::new();
        let result = publish_formats(formats, |format, _| {
            attempted.push(format);
            anyhow::ensure!(format != CF_HDROP.0 as u32, "simulated failure");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(attempted, [CF_UNICODETEXT.0 as u32, CF_HDROP.0 as u32]);
        assert_eq!(freed.map(Cell::into_inner), [false, true, true]);
    }

    #[test]
    fn clipboard_waits_for_another_program_to_close_it() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        // The clipboard is only opened. Nothing reads or changes it.
        let (send, receive) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            // Without an owner window here, Windows would let the other thread in as well.
            // SAFETY: The system class needs no instance. The window ends with this thread.
            let owner = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::w!("STATIC"),
                    None,
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            };
            let clipboard = ClipboardGuard::open(Some(owner.unwrap()));
            send.send(clipboard.is_some()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        });
        assert!(receive.recv().unwrap());
        let clipboard = ClipboardGuard::open(None);
        other.join().unwrap();
        assert!(clipboard.is_some());
    }

    #[test]
    #[ignore = "writes to the disposable GitHub-hosted desktop clipboard"]
    fn isolated_clipboard_round_trips() {
        assert_eq!(
            std::env::var("GPUI_TEST_RUNNER").as_deref(),
            Ok("github-hosted")
        );
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let _desktop = crate::WindowsPlatform::lock_desktop_for_test();
        use gpui::Platform as _;
        let platform = crate::WindowsPlatform::new(true).unwrap();
        let write_to_clipboard =
            |item| platform.write_clipboard(gpui::ClipboardKind::Standard, item);
        for (text, native, expected) in [
            ("before\0after", "before after", "before after"),
            ("a\nb\nc", "a\r\nb\r\nc", "a\nb\nc"),
            ("a\r\nb\nc\rd", "a\r\nb\r\nc\rd", "a\nb\nc\rd"),
        ] {
            let item =
                |value: &str| ClipboardItem::new_string_with_json_metadata(value.into(), vec![5]);
            write_to_clipboard(item(text));
            assert_eq!(
                {
                    let _clip = ClipboardGuard::open(None).unwrap();
                    get_clipboard_string(CF_UNICODETEXT.0 as u32)
                }
                .as_deref(),
                Some(native)
            );
            assert_eq!(read_from_clipboard(None), Some(item(expected)));
        }
        for (received, expected) in [
            ("\u{feff}https://t.me/telegram", "https://t.me/telegram"),
            ("\u{feff}\u{feff}ёж", "\u{feff}ёж"),
            ("a\u{feff}b", "a\u{feff}b"),
        ] {
            write_to_clipboard(ClipboardItem::new_string(received.into()));
            assert_eq!(
                read_from_clipboard(None),
                Some(ClipboardItem::new_string(expected.into()))
            );
            let tagged = ClipboardItem::new_string_with_json_metadata(received.into(), vec![3]);
            write_to_clipboard(tagged.clone());
            assert_eq!(read_from_clipboard(None), Some(tagged));
        }
        let text = "héllo\n世界 🦀";
        for item in [
            ClipboardItem::new_string_with_json_metadata(text.into(), vec![3, 4]),
            // Same text, so a stale metadata hash would still match.
            ClipboardItem::new_string(text.into()),
            ClipboardItem::new_string(String::new()),
            ClipboardItem::new_string("replacement".into()),
        ] {
            write_to_clipboard(item.clone());
            assert_eq!(read_from_clipboard(None), Some(item));
        }
        let image = Image::from_bytes(
            ImageFormat::PNG,
            include_bytes!("../../gpui/examples/image/app-icon.png").to_vec(),
        );
        write_to_clipboard(ClipboardItem::new_string("before".into()));
        write_to_clipboard(ClipboardItem::new_image(&image));
        let result = read_from_clipboard(None).expect("missing clipboard image");
        let [gpui::ClipboardEntry::Image(actual)] = result.entries() else {
            panic!("expected only an image");
        };
        assert_eq!(actual.format, image.format);
        // Win32 global allocations can contain padding after the payload.
        assert!(actual.bytes().starts_with(image.bytes()));
        let paths = files(&[r"C:\Temp\雪.txt", r"C:\Temp\🦀 folder"]);
        let files_only = ClipboardItem {
            entries: vec![paths.clone()],
        };
        write_to_clipboard(files_only.clone());
        assert_eq!(read_from_clipboard(None), Some(files_only.clone()));
        let mut invalid = ClipboardItem::new_string("do not publish".into());
        invalid.entries.push(files(&[r"C:\valid", "C:\\bad\0path"]));
        write_to_clipboard(invalid);
        assert_eq!(read_from_clipboard(None), Some(files_only));
        let mut mixed = ClipboardItem::new_string_with_json_metadata(text.into(), vec![5]);
        mixed.entries.extend([paths, image.clone().into()]);
        write_to_clipboard(mixed.clone());
        let result = read_from_clipboard(None).unwrap();
        assert_eq!(result.entries()[..2], mixed.entries()[..2]);
        let [ClipboardEntry::Image(actual)] = &result.entries()[2..] else {
            panic!("missing image alongside files");
        };
        assert_eq!(actual.format, image.format);
        assert!(actual.bytes().starts_with(image.bytes()));
        let after = ClipboardItem::new_string("after".into());
        write_to_clipboard(after.clone());
        assert_eq!(read_from_clipboard(None), Some(after));
    }

    const GIF: &[u8] = b"GIF89a\x02\0\x02\0\x80\0\0\xff\0\0\0\0\0\
        \x2c\x01\0\x01\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b";

    #[test]
    fn clipboard_png_checks_the_logical_canvas_before_encoding() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let mut limits = ImageDecodeLimits {
            max_frame_bytes: 16,
            ..ImageDecodeLimits::default()
        };
        crate::wic::decode_first_frame(GIF, limits).unwrap();
        limits.max_frame_bytes = 15;
        let error = crate::wic::decode_first_frame(GIF, limits).err().unwrap();
        assert!(error.to_string().contains("canvas exceeds"), "{error}");
    }

    #[test]
    fn rejects_overflowing_dib_pixel_offsets() {
        let mut dib = [0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[14..16].copy_from_slice(&8u16.to_le_bytes());
        dib[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(convert_dib_to_bmp(&dib).is_none());

        dib[32..36].copy_from_slice(&1u32.to_le_bytes());
        dib[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(convert_dib_to_bmp(&dib).is_none());
    }

    #[test]
    fn clipboard_png_uses_the_bytes_and_skips_failed_conversions() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let bad = Image::from_bytes(ImageFormat::JPEG, b"not an image".to_vec());
        let mut item = ClipboardItem::from(bad.clone());
        assert!(png_fallback(&item).is_none());
        let mut dib = [0u8; 44];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1u32.to_le_bytes());
        dib[8..12].copy_from_slice(&1u32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib[40..43].copy_from_slice(&[30, 20, 10]);
        let image = Image::from_bytes(
            ImageFormat::from_mime_type("image/x-custom-bitmap").unwrap(),
            convert_dib_to_bmp(&dib).unwrap(),
        );
        item.entries.push(image.into());
        let png = png_fallback(&item).unwrap();
        let pixels = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(pixels.as_raw(), &[10, 20, 30, 255]);
        assert_eq!(item.entries[0], ClipboardEntry::Image(bad));
    }

    #[test]
    fn clipboard_true_color_dib_skips_the_optional_palette() {
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1u32.to_le_bytes());
        dib[8..12].copy_from_slice(&1u32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib[32..36].copy_from_slice(&1u32.to_le_bytes());
        dib.extend_from_slice(&[0, 0, 0, 0]); // palette
        dib.extend_from_slice(&[30, 20, 10, 0]); // padded row

        let bmp = convert_dib_to_bmp(&dib).unwrap();
        let image = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).unwrap();
        assert_eq!(image.into_rgb8().into_raw(), [10, 20, 30]);

        dib[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(convert_dib_to_bmp(&dib).is_none());
    }

    #[test]
    fn clipboard_dib_keeps_pixels_that_match_the_color_masks() {
        let masks = [0x00ff0000u32, 0x0000ff00, 0x000000ff].map(u32::to_le_bytes);
        for (header_size, height, repeat_masks) in
            [(108usize, 1i32, false), (124, -2, false), (124, 1, true)]
        {
            let mut dib = vec![0u8; header_size];
            dib[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
            dib[4..8].copy_from_slice(&4u32.to_le_bytes());
            dib[8..12].copy_from_slice(&height.to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&32u16.to_le_bytes());
            dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
            dib[40..52].copy_from_slice(masks.as_flattened());
            if repeat_masks {
                dib.extend_from_slice(masks.as_flattened());
            }
            // Red, green and blue pixels have exactly the same bytes as the masks.
            for _ in 0..height.unsigned_abs() {
                dib.extend_from_slice(masks.as_flattened());
                dib.extend_from_slice(&[255, 255, 255, 0]);
            }

            let bmp = convert_dib_to_bmp(&dib).unwrap();
            let image = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).unwrap();
            let row = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
            assert_eq!(
                image.into_rgb8().into_raw(),
                row.repeat(height.unsigned_abs() as usize)
            );
        }
    }

    #[test]
    fn clipboard_dib_pixels_start_after_the_masks_that_are_there() {
        // A 2x1, 32-bit `BI_BITFIELDS` DIB. A 40-byte header is followed by the masks,
        // larger headers hold them, and some producers repeat them after those too.
        let dib = |header_size: usize, masks_after_header: bool| {
            let masks = [0x00ff0000u32, 0x0000ff00, 0x000000ff].map(u32::to_le_bytes);
            let mut dib = vec![0u8; header_size];
            dib[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
            dib[4..8].copy_from_slice(&2u32.to_le_bytes());
            dib[8..12].copy_from_slice(&1u32.to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&32u16.to_le_bytes());
            dib[16..20].copy_from_slice(&3u32.to_le_bytes());
            if header_size > 40 {
                dib[40..52].copy_from_slice(masks.as_flattened());
            }
            if masks_after_header {
                dib.extend_from_slice(masks.as_flattened());
            }
            dib.extend_from_slice(&[30, 20, 10, 0, 60, 50, 40, 0]);
            dib
        };
        for (header_size, masks_after_header) in
            [(40, true), (108, false), (124, false), (124, true)]
        {
            let bmp = convert_dib_to_bmp(&dib(header_size, masks_after_header)).unwrap();
            let pixels = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
                .map(|image| image.into_rgb8().into_raw())
                .map_err(|error| error.to_string());
            assert_eq!(
                pixels,
                Ok(vec![10, 20, 30, 40, 50, 60]),
                "{header_size}-byte header, masks after header: {masks_after_header}"
            );
        }
    }

    #[test]
    fn clipboard_png_preserves_gif_canvas_and_offset() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let item = ClipboardItem::from(Image::from_bytes(ImageFormat::GIF, GIF.to_vec()));
        let png = png_fallback(&item).expect("expected a PNG representation");
        let pixels = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(pixels.dimensions(), (2, 2));
        assert_eq!(pixels.get_pixel(0, 0).0, [0, 0, 0, 0]);
        assert_eq!(pixels.get_pixel(1, 1).0, [255, 0, 0, 255]);
    }

    /// Many programs, such as those made with Windows Forms, only paste standard formats.
    #[test]
    fn copied_images_can_be_pasted_as_bitmaps() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let png = |colors: [[u8; 4]; 4]| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_raw(2, 2, colors.concat())
                .unwrap()
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            Image::from_bytes(ImageFormat::PNG, png.into_inner())
        };
        let picture = png([
            [10, 20, 30, 255],
            [40, 50, 60, 255],
            [0, 0, 0, 0],
            [255, 0, 0, 51],
        ]);
        let gif = Image::from_bytes(ImageFormat::GIF, GIF.to_vec());
        for (format, images) in [
            (ImageFormat::PNG, vec![picture.clone()]),
            // The clipboard keeps the last image of a format.
            (ImageFormat::PNG, vec![png([[9; 4]; 4]), picture]),
            (ImageFormat::GIF, vec![gif]),
        ] {
            let item = ClipboardItem {
                entries: images.into_iter().map(Into::into).collect(),
            };
            let formats = prepare_formats(&item).unwrap();
            // Programs take the first format they know, so the image itself comes first.
            assert_eq!(formats[0].0, image_format_id(&format).unwrap());
            let (id, dib) = formats.last().unwrap();
            assert_eq!(*id, CF_DIB.0 as u32, "{format:?}");
            let bmp = convert_dib_to_bmp(LockedGlobal::lock(**dib).unwrap().as_bytes()).unwrap();
            let pixels = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
                .unwrap()
                .into_rgb8();
            assert_eq!(pixels.dimensions(), (2, 2));
            let expected = if format == ImageFormat::PNG {
                [[10, 20, 30], [40, 50, 60], [255; 3], [255, 204, 204]]
            } else {
                [[255; 3], [255; 3], [255; 3], [255, 0, 0]]
            };
            assert_eq!(pixels.into_raw(), expected.concat(), "{format:?}");
        }
    }

    #[test]
    fn copied_photos_are_pasted_the_way_they_are_shown() {
        use image::ImageDecoder as _;

        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let photo = include_bytes!("../../gpui/examples/image/exif-orientation-rotate-180.jpg");
        // The entry with the tag, its type and its count, before the value.
        let entry = [0x01, 0x12, 0, 3, 0, 0, 0, 1, 0];
        let value = photo.windows(entry.len()).position(|bytes| bytes == entry);
        let value = value.unwrap() + entry.len();
        for orientation in 1..=8 {
            let mut photo = photo.to_vec();
            photo[value] = orientation;
            let mut decoder =
                image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&photo)).unwrap();
            let shown = decoder.orientation().unwrap();
            assert_eq!(shown.to_exif(), orientation);
            let mut expected = image::DynamicImage::from_decoder(decoder).unwrap();
            expected.apply_orientation(shown);
            let expected = expected.into_rgb8();

            let item = ClipboardItem::new_image(&Image::from_bytes(ImageFormat::JPEG, photo));
            let formats = image_fallbacks(&item);
            let [(_, png), (_, dib)] = formats.as_slice() else {
                panic!("expected a PNG and a bitmap");
            };
            let bmp = convert_dib_to_bmp(dib).unwrap();
            for (format, bytes) in [
                (image::ImageFormat::Png, png),
                (image::ImageFormat::Bmp, &bmp),
            ] {
                let pasted = image::load_from_memory_with_format(bytes, format).unwrap();
                let pasted = pasted.into_rgb8();
                assert_eq!(pasted.dimensions(), expected.dimensions());
                // The two JPEG decoders round differently.
                let difference = pasted.iter().zip(expected.iter());
                let difference = difference.map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(
                    difference <= 8,
                    "{format:?} with orientation {orientation} is off by {difference}"
                );
            }
        }
    }

    #[test]
    fn clipboard_png_never_replaces_an_explicit_png() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let item = ClipboardItem {
            entries: vec![
                Image::from_bytes(ImageFormat::PNG, vec![1, 2, 3]).into(),
                Image::from_bytes(ImageFormat::GIF, GIF.to_vec()).into(),
            ],
        };
        assert!(png_fallback(&item).is_none());
    }

    #[test]
    fn clipboard_rejects_truncated_uncompressed_dibs() {
        for height in [2i32, -2] {
            let mut dib = [0u8; 56];
            dib[0..4].copy_from_slice(&40u32.to_le_bytes());
            dib[4..8].copy_from_slice(&2i32.to_le_bytes());
            dib[8..12].copy_from_slice(&height.to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&24u16.to_le_bytes());

            // Two 24-bit pixels occupy eight bytes including row padding.
            assert!(convert_dib_to_bmp(&dib[..48]).is_none());
            assert!(convert_dib_to_bmp(&dib[..55]).is_none());
            assert!(convert_dib_to_bmp(&dib).is_some());

            // A palette of one color can precede the pixels.
            dib[32..36].copy_from_slice(&1u32.to_le_bytes());
            assert!(convert_dib_to_bmp(&dib).is_none());
        }

        let mut core = [0u8; 48];
        core[0..4].copy_from_slice(&12u32.to_le_bytes());
        core[4..6].copy_from_slice(&4u16.to_le_bytes());
        core[6..8].copy_from_slice(&3u16.to_le_bytes());
        core[10..12].copy_from_slice(&24u16.to_le_bytes());
        assert!(dib_holds_every_row(&core).unwrap());
    }

    #[test]
    fn custom_images_yield_to_native_order_unless_preferred() {
        let jxl = ImageFormat::from_mime_type("image/jxl").unwrap();
        let mut images = [
            (1, jxl.clone()),
            (2, ImageFormat::JPEG),
            (3, ImageFormat::PNG),
        ];
        order_images(&mut images, None);
        assert_eq!(images.each_ref().map(|(id, _)| *id), [2, 3, 1]);
        let preferences = ClipboardImagePreferences::new(&[jxl]);
        order_images(&mut images, Some(&preferences));
        assert_eq!(images[0].0, 1);
    }

    #[test]
    fn image_format_registration_round_trips_native_and_custom_types() {
        let custom = ImageFormat::from_mime_type("image/x-gpui-test").unwrap();
        for format in [
            ImageFormat::PNG,
            ImageFormat::JPEG,
            ImageFormat::GIF,
            custom,
        ] {
            let id = image_format_id(&format).unwrap();
            assert_eq!(image_format(id), Some(format));
        }
        assert_eq!(image_format(CF_DIB.0 as u32), Some(ImageFormat::BMP));
        assert_eq!(image_format(CF_DIBV5.0 as u32), Some(ImageFormat::BMP));
        assert_eq!(image_format(*CLIPBOARD_METADATA_FORMAT), None);
    }

    #[test]
    fn order_images_prefers_dibv5_over_dib_without_overriding_png_or_preferences() {
        let dib = CF_DIB.0 as u32;
        let dibv5 = CF_DIBV5.0 as u32;
        let png = *CLIPBOARD_PNG_FORMAT;
        let jpeg = *CLIPBOARD_JPEG_FORMAT;
        let jxl = ImageFormat::from_mime_type("image/jxl").unwrap();

        // CF_DIBV5 beats CF_DIB even when CF_DIB appears earlier, and PNG still beats CF_DIBV5.
        let mut images = [
            (dib, ImageFormat::BMP),
            (dibv5, ImageFormat::BMP),
            (png, ImageFormat::PNG),
        ];
        order_images(&mut images, None);
        assert_eq!(images.each_ref().map(|(id, _)| *id), [png, dibv5, dib]);

        // Existing relative order of distinct non-BMP built-in formats is preserved when
        // preferences is None, and custom formats stay last.
        let mut images = [
            (999, jxl.clone()),
            (dib, ImageFormat::BMP),
            (jpeg, ImageFormat::JPEG),
            (png, ImageFormat::PNG),
            (dibv5, ImageFormat::BMP),
        ];
        order_images(&mut images, None);
        assert_eq!(
            images.each_ref().map(|(id, _)| *id),
            [jpeg, png, dibv5, dib, 999]
        );

        // Explicit preferences rank PNG above BMP, while still ordering CF_DIBV5 ahead of CF_DIB.
        let default_prefs = ClipboardImagePreferences::default();
        let mut images = [
            (dib, ImageFormat::BMP),
            (png, ImageFormat::PNG),
            (dibv5, ImageFormat::BMP),
        ];
        order_images(&mut images, Some(&default_prefs));
        assert_eq!(images.each_ref().map(|(id, _)| *id), [png, dibv5, dib]);

        // Explicit preference for BMP puts CF_DIBV5 before CF_DIB and both before PNG.
        let bmp_prefs = ClipboardImagePreferences::new(&[ImageFormat::BMP]);
        let mut images = [
            (png, ImageFormat::PNG),
            (dib, ImageFormat::BMP),
            (dibv5, ImageFormat::BMP),
        ];
        order_images(&mut images, Some(&bmp_prefs));
        assert_eq!(images.each_ref().map(|(id, _)| *id), [dibv5, dib, png]);

        // Custom preference still wins over CF_DIBV5 and CF_DIB.
        let jxl_prefs = ClipboardImagePreferences::new(std::slice::from_ref(&jxl));
        let mut images = [
            (dib, ImageFormat::BMP),
            (dibv5, ImageFormat::BMP),
            (999, jxl),
        ];
        order_images(&mut images, Some(&jxl_prefs));
        assert_eq!(images.each_ref().map(|(id, _)| *id), [999, dibv5, dib]);
    }

    #[test]
    fn transparent_dibv5_round_trips_alpha_and_opaque_omits_dibv5() {
        let _com = ComApartment::new(COINIT_APARTMENTTHREADED).unwrap();
        let make_png = |colors: [[u8; 4]; 4]| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_raw(2, 2, colors.concat())
                .unwrap()
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            Image::from_bytes(ImageFormat::PNG, png.into_inner())
        };

        let transparent_pixels = [
            [10, 20, 30, 255],
            [40, 50, 60, 128],
            [0, 0, 0, 0],
            [255, 0, 0, 51],
        ];
        let transparent_item = ClipboardItem::new_image(&make_png(transparent_pixels));
        let fallbacks = image_fallbacks(&transparent_item);
        assert_eq!(
            fallbacks.iter().map(|(id, _)| *id).collect_vec(),
            [CF_DIBV5.0 as u32, CF_DIB.0 as u32]
        );

        let dibv5 = &fallbacks[0].1;
        assert_eq!(u32::from_le_bytes(dibv5[0..4].try_into().unwrap()), 124);
        assert_eq!(
            u32::from_le_bytes(dibv5[16..20].try_into().unwrap()),
            3 // BI_BITFIELDS
        );
        assert_eq!(
            u32::from_le_bytes(dibv5[52..56].try_into().unwrap()),
            0xFF00_0000
        );
        assert_eq!(
            u32::from_le_bytes(dibv5[56..60].try_into().unwrap()),
            0x7352_4742 // LCS_sRGB
        );
        assert_eq!(
            u32::from_le_bytes(dibv5[108..112].try_into().unwrap()),
            4 // LCS_GM_IMAGES
        );

        let bmp_v5 = convert_dib_to_bmp(dibv5).unwrap();
        let decoded_v5 = image::load_from_memory_with_format(&bmp_v5, image::ImageFormat::Bmp)
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded_v5.dimensions(), (2, 2));
        assert_eq!(decoded_v5.into_raw(), transparent_pixels.concat());

        // Legacy CF_DIB still composites transparent pixels onto white.
        let bmp_v3 = convert_dib_to_bmp(&fallbacks[1].1).unwrap();
        let decoded_v3 = image::load_from_memory_with_format(&bmp_v3, image::ImageFormat::Bmp)
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded_v3.get_pixel(0, 1).0, [255, 255, 255, 255]);
        assert_eq!(decoded_v3.get_pixel(1, 1).0, [255, 204, 204, 255]);

        // Fully opaque images omit the redundant CF_DIBV5 fallback.
        let opaque_pixels = [
            [10, 20, 30, 255],
            [40, 50, 60, 255],
            [70, 80, 90, 255],
            [100, 110, 120, 255],
        ];
        let opaque_item = ClipboardItem::new_image(&make_png(opaque_pixels));
        let opaque_fallbacks = image_fallbacks(&opaque_item);
        assert_eq!(
            opaque_fallbacks.iter().map(|(id, _)| *id).collect_vec(),
            [CF_DIB.0 as u32]
        );
    }

    #[test]
    fn convert_dib_to_bmp_preserves_dibv5_alpha_variants_and_icc_profile() {
        let pixels: [[u8; 4]; 2] = [
            [12, 34, 56, 78],  // RGBA
            [200, 100, 50, 0], // fully transparent RGBA
        ];
        let opaque_pixels: [[u8; 4]; 2] = [[12, 34, 56, 255], [200, 100, 50, 255]];
        let bgra_bytes = |row: [[u8; 4]; 2]| row.into_iter().flat_map(|[r, g, b, a]| [b, g, r, a]);
        let icc_profile = b"FAKE_ICC_PROFILE_DATA_FOR_TEST";

        for (compression, height, repeat_masks, with_icc) in [
            (3u32, 1i32, false, false),
            (3, -1, false, false),
            (3, 1, true, false),
            (3, 1, false, true),
            (3, -1, true, true),
            (0, 1, false, false),
            (0, -1, false, true),
        ] {
            let mut dib = vec![0u8; 124];
            dib[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
            dib[4..8].copy_from_slice(&2u32.to_le_bytes()); // bV5Width
            dib[8..12].copy_from_slice(&height.to_le_bytes()); // bV5Height
            dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
            dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
            dib[16..20].copy_from_slice(&compression.to_le_bytes());
            dib[20..24].copy_from_slice(&8u32.to_le_bytes()); // bV5SizeImage
            if compression == 3 {
                let masks = [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000];
                dib[40..56]
                    .copy_from_slice(&masks.into_iter().flat_map(u32::to_le_bytes).collect_vec());
            }
            if with_icc {
                const PROFILE_EMBEDDED: u32 = 0x4D42_4544;
                let profile_offset = 124u32 + if repeat_masks { 12 } else { 0 } + 8;
                dib[56..60].copy_from_slice(&PROFILE_EMBEDDED.to_le_bytes());
                dib[112..116].copy_from_slice(&profile_offset.to_le_bytes());
                dib[116..120].copy_from_slice(&(icc_profile.len() as u32).to_le_bytes());
            } else {
                dib[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // LCS_sRGB
            }
            if repeat_masks {
                let repeated = [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF];
                dib.extend(repeated.into_iter().flat_map(u32::to_le_bytes));
            }
            dib.extend(bgra_bytes(pixels));
            if with_icc {
                dib.extend_from_slice(icc_profile);
            }

            let bmp = convert_dib_to_bmp(&dib).unwrap_or_else(|| {
                panic!("failed to convert compression={compression} height={height} repeat_masks={repeat_masks} with_icc={with_icc}")
            });
            let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp)
                .unwrap()
                .into_rgba8();
            assert_eq!(decoded.dimensions(), (2, 1));
            let expected = if compression == 3 {
                pixels
            } else {
                // BI_RGB ignores the 4th byte per the BMP spec, so decoders treat it as opaque.
                opaque_pixels
            };
            assert_eq!(
                decoded.into_raw(),
                expected.concat(),
                "compression={compression} height={height} repeat_masks={repeat_masks} with_icc={with_icc}"
            );

            // Truncated header or pixel payload is rejected so read_from_clipboard falls back to CF_DIB.
            if !repeat_masks && !with_icc {
                assert!(convert_dib_to_bmp(&dib[..123]).is_none());
                assert!(convert_dib_to_bmp(&dib[..dib.len() - 1]).is_none());
            }
        }
    }

    #[test]
    fn convert_dib_to_bmp_handles_bitmapcoreheader() {
        let make_core_header = |width: u16, height: u16, bit_count: u16| {
            let mut dib = Vec::new();
            dib.extend_from_slice(&12u32.to_le_bytes()); // bcSize = BITMAPCOREHEADER
            dib.extend_from_slice(&width.to_le_bytes());
            dib.extend_from_slice(&height.to_le_bytes());
            dib.extend_from_slice(&1u16.to_le_bytes()); // bcPlanes
            dib.extend_from_slice(&bit_count.to_le_bytes());
            dib
        };

        // 2x2 24-bit BITMAPCOREHEADER (12 + 2 * 8 = 28 bytes < 40).
        let mut small_24bpp = make_core_header(2, 2, 24);
        small_24bpp.extend_from_slice(&[0x40u8; 16]);
        let bmp = convert_dib_to_bmp(&small_24bpp).expect("2x2 BITMAPCOREHEADER should convert");
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 14 + 12);

        // 4x4 24-bit BITMAPCOREHEADER (12 + 4 * 12 = 60 bytes >= 40) with non-zero pixels
        // that previously got misread as BITMAPINFOHEADER bit_count/compression/colors_used.
        let mut larger_24bpp = make_core_header(4, 4, 24);
        larger_24bpp.extend_from_slice(&[0x20u8; 48]);
        let bmp = convert_dib_to_bmp(&larger_24bpp).expect("4x4 BITMAPCOREHEADER should convert");
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 14 + 12);

        // 1x1 8-bit BITMAPCOREHEADER uses 256 * 3-byte RGBTRIPLE palette entries (not 4-byte RGBQUAD).
        let mut paletted_8bpp = make_core_header(1, 1, 8);
        paletted_8bpp.extend_from_slice(&[0x11u8; 256 * 3]); // RGBTRIPLE palette
        paletted_8bpp.extend_from_slice(&[0u8; 4]); // 1 DWORD-aligned row
        let bmp =
            convert_dib_to_bmp(&paletted_8bpp).expect("8-bit BITMAPCOREHEADER should convert");
        assert_eq!(
            u32::from_le_bytes(bmp[10..14].try_into().unwrap()),
            14 + 12 + 256 * 3
        );

        // Truncated BITMAPCOREHEADER must be rejected.
        let truncated = &larger_24bpp[..40];
        assert!(convert_dib_to_bmp(truncated).is_none());
    }

    #[test]
    fn convert_dib_to_bmp_zero_bit_count_has_no_implicit_palette() {
        for (compression, payload) in [
            (4u32, &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, b'J', b'F'][..]), // BI_JPEG
            (5u32, &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..]), // BI_PNG
        ] {
            let mut dib = vec![0u8; 40];
            dib[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
            dib[4..8].copy_from_slice(&1i32.to_le_bytes()); // biWidth
            dib[8..12].copy_from_slice(&1i32.to_le_bytes()); // biHeight
            dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
            dib[14..16].copy_from_slice(&0u16.to_le_bytes()); // biBitCount = 0 (spec-required)
            dib[16..20].copy_from_slice(&compression.to_le_bytes());
            dib[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes()); // biSizeImage
            dib.extend_from_slice(payload);

            let bmp = convert_dib_to_bmp(&dib).expect("BI_JPEG/BI_PNG DIB should convert");
            let pixel_offset = u32::from_le_bytes(bmp[10..14].try_into().unwrap());
            assert_eq!(pixel_offset, 14 + 40);
            assert_eq!(&bmp[pixel_offset as usize..], payload);
        }
    }
}
