use std::{
    cell::Cell,
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::{FileDescriptor, Pipe};
use uuid::Uuid;
use wayland_client::{Connection, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::platform::{PIPE_READ_TIMEOUT, is_utf8_plain_text, read_fd_with_timeout};
use gpui::{
    ClipboardEntry, ClipboardImagePreferences, ClipboardItem, ClipboardString, Image, ImageFormat,
    clipboard_text_or_image, first_clipboard_image, normalize_clipboard_line_endings,
    read_preferred_clipboard_image,
};
use gpui_util::ResultExt as _;

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

const PREFERRED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

const MAX_IMAGE_READ_ATTEMPTS: usize = 9;

/// How many types of an offer count, as many as on X11.
const MAX_OFFERED_TYPES: usize = 256;

type SourceId = wayland_client::backend::ObjectId;

pub(super) struct RetiredSource(pub(super) SourceId);

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    self_mime: String,

    // Internal clipboard
    contents: Option<ClipboardItem>,
    source: Option<SourceId>,
    generation: u64,
    confirmed_source: Option<SourceId>,
    superseded_sources: gpui_util::collections::FxHashMap<u32, (SourceId, u64, ClipboardItem)>,
    primary_contents: Option<ClipboardItem>,
    primary_source: Option<SourceId>,
    /// Whether `contents` is newer than `current_offer`: the compositor has not yet
    /// announced a selection since it was written.
    contents_unannounced: bool,
    primary_contents_unannounced: bool,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
    cached_primary_read: Option<ClipboardItem>,
    current_primary_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
}

mod copied_files;

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

mod encoded_text;

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub(super) inner: T,
    mime_types: Vec<String>,
    stalled: Cell<bool>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub(super) fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
            stalled: Cell::new(false),
        }
    }

    pub(super) fn add_mime_type(&mut self, mime_type: String) {
        if self.mime_types.len() < MAX_OFFERED_TYPES {
            self.mime_types.push(mime_type);
        }
    }

    pub(super) fn offers_files(offers: &[Self], drag: &T) -> bool
    where
        T: PartialEq,
    {
        offers
            .iter()
            .any(|offer| offer.inner == *drag && offer.has_mime_type(FILE_LIST_MIME_TYPE))
    }

    /// The mime types of a drag, whose offer is tracked until it enters a window.
    pub(super) fn drag_types<'a>(offers: &'a [Self], drag: &T) -> &'a [String]
    where
        T: PartialEq,
    {
        let offer = offers.iter().find(|offer| offer.inner == *drag);
        offer.map_or(&[], |offer| &offer.mime_types)
    }

    fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }

    fn read_bytes(&self, connection: &Connection, mime_type: &str) -> Option<Vec<u8>> {
        if self.stalled.get() {
            return None;
        }
        let pipe = Pipe::new().ok()?;
        self.inner.receive_data(mime_type.to_string(), unsafe {
            // SAFETY: The write end stays open through the receive request.
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        let fd = pipe.read;
        drop(pipe.write);

        connection.flush().ok()?;

        match read_fd_with_timeout(fd, PIPE_READ_TIMEOUT) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                log::error!("error reading clipboard pipe: {err:?}");
                self.stalled.set(true);
                None
            }
        }
    }

    fn read_text(&self, connection: &Connection) -> Option<ClipboardItem> {
        let bytes = self.read_text_bytes(connection)?;
        Some(text_entry(String::from_utf8(bytes).ok()?).into())
    }

    /// The bytes of the offered text. They are only damaged if no UTF-8 type has better ones.
    fn read_text_bytes(&self, connection: &Connection) -> Option<Vec<u8>> {
        // Сохраняем прежний выбор, если источник предлагает несколько форматов.
        let mime_type = self
            .mime_types
            .iter()
            .find(|mime_type| PREFERRED_TEXT_MIME_TYPES.contains(&mime_type.as_str()))
            .or_else(|| {
                self.mime_types
                    .iter()
                    .find(|mime_type| is_utf8_plain_text(mime_type))
            })
            .or_else(|| {
                self.mime_types
                    .iter()
                    .find(|mime_type| mime_type.trim().eq_ignore_ascii_case("text/plain"))
            })?;
        let bytes = self.read_bytes(connection, mime_type)?;
        if std::str::from_utf8(&bytes).is_ok() {
            return Some(bytes);
        }
        // Retry a bad encoding, never a stalled transfer. The source may
        // advertise the same type repeatedly, so probe each at most once.
        let better = ["text/plain;charset=utf-8", "UTF8_STRING"]
            .into_iter()
            .find(|other| *other != mime_type && self.has_mime_type(other))
            .and_then(|other| self.read_bytes(connection, other))
            .filter(|other| std::str::from_utf8(other).is_ok());
        Some(better.unwrap_or(bytes))
    }

    fn read_image(
        &self,
        connection: &Connection,
        preferences: &ClipboardImagePreferences,
    ) -> Option<Image> {
        let mut seen = gpui_util::collections::FxHashSet::default();
        let mut attempts = 0;
        read_preferred_clipboard_image(
            self.mime_types
                .iter()
                .filter(|mime| seen.insert(mime.as_str()))
                .filter_map(|mime| Some((ImageFormat::from_mime_type(mime)?, mime.as_str()))),
            preferences,
            |mime| {
                if attempts >= MAX_IMAGE_READ_ATTEMPTS {
                    return None;
                }
                attempts += 1;
                self.read_bytes(connection, mime)
            },
        )
    }

    /// Reads the text, or an image if there is no text or an empty one. A source that can't
    /// deliver a type it offers has no other way to say so than to send nothing.
    fn read_text_or_image(
        &self,
        connection: &Connection,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        let (text, damaged_text) = match self.read_text_bytes(connection).map(String::from_utf8) {
            Some(Ok(text)) => (Some(text_entry(text)), None),
            // A terminal can copy bytes of another encoding. They don't spoil the rest.
            Some(Err(error)) => (
                None,
                Some(text_entry(
                    String::from_utf8_lossy(error.as_bytes()).into_owned(),
                )),
            ),
            None => (None, None),
        };
        // The caller keeps the result for the next paste, which has to ask a stalled source again.
        // Reading the image can stall too, so an empty or damaged text is judged after it.
        clipboard_text_or_image(text, || self.read_image(connection, preferences))
            .filter(|item| match item.entries() {
                [ClipboardEntry::String(text)] if text.text.is_empty() => !self.stalled.get(),
                _ => true,
            })
            .or_else(|| {
                damaged_text
                    .filter(|_| !self.stalled.get())
                    .map(ClipboardItem::from)
            })
    }
}

/// Normalizes the text to unix line endings, otherwise copying from eg: firefox inserts a lot of
/// blank lines, and that is super annoying.
fn text_entry(text: String) -> ClipboardEntry {
    ClipboardEntry::String(ClipboardString::new(normalize_clipboard_line_endings(text)))
}

/// Tracks a newly announced offer. Returns the oldest one when there are more than two,
/// for the caller to destroy.
pub(super) fn push_offer<T: ReceiveData>(offers: &mut Vec<DataOffer<T>>, offer: T) -> Option<T> {
    offers.push(DataOffer::new(offer));
    (offers.len() > 2).then(|| offers.remove(0).inner)
}

/// Stops tracking an offer that belongs to a drag, so that it cannot push out the clipboard's.
pub(super) fn remove_offer<T: ReceiveData + PartialEq>(offers: &mut Vec<DataOffer<T>>, offer: &T) {
    offers.retain(|tracked| tracked.inner != *offer);
}

impl Clipboard {
    pub(super) fn new(connection: Connection, loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            connection,
            loop_handle,
            // Not the process ID, which two sandboxed apps can share.
            self_mime: format!("application/x-gpui-clipboard-{}", Uuid::new_v4()),

            contents: None,
            source: None,
            generation: 0,
            confirmed_source: None,
            superseded_sources: Default::default(),
            primary_contents: None,
            primary_source: None,
            contents_unannounced: false,
            primary_contents_unannounced: false,

            cached_read: None,
            current_offer: None,
            cached_primary_read: None,
            current_primary_offer: None,
        }
    }

    pub(super) fn set(&mut self, item: ClipboardItem) {
        // A request to the previous source can arrive before the compositor cancels it.
        if let Some(source) = self.source.as_ref()
            && let Some(previous) = self.contents.take()
        {
            self.superseded_sources
                .entry(source.protocol_id())
                .or_insert_with(|| (source.clone(), self.generation, previous));
        }
        // Wayland can reuse an object ID before a clipboard manager forgets the
        // MIME marker that it saved.
        self.generation = self.generation.wrapping_add(1);
        self.contents = Some(item);
        self.contents_unannounced = true;
    }

    pub(super) fn set_primary(&mut self, item: ClipboardItem) {
        self.primary_contents = Some(item);
        self.primary_contents_unannounced = true;
    }

    pub(super) fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        // The offer goes away with the focus, but the source still serves pastes.
        if let Some(id) = data_offer
            .as_ref()
            .and_then(|offer| self.offered_source(offer))
        {
            self.confirmed_source = Some(id.clone());
        }
        self.cached_read = None;
        self.contents_unannounced = false;
        self.drop_replaced_contents();
        self.current_offer = data_offer;
    }

    pub(super) fn set_primary_offer(
        &mut self,
        data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
    ) {
        self.cached_primary_read = None;
        self.primary_contents_unannounced = false;
        self.drop_replaced_contents();
        self.current_primary_offer = data_offer;
    }

    /// Frees what another program replaced. The app can still paste an item that the compositor
    /// has not announced, even if it cancelled the source of it.
    fn drop_replaced_contents(&mut self) {
        if self.source.is_none() && !self.contents_unannounced {
            self.contents = None;
        }
        if self.primary_source.is_none() && !self.primary_contents_unannounced {
            self.primary_contents = None;
        }
    }

    /// The app's own item, for as long as it is kept in memory.
    #[cfg(test)]
    pub(super) fn own_item(&self, kind: gpui::ClipboardKind) -> Option<&ClipboardItem> {
        match kind {
            gpui::ClipboardKind::Standard => self.contents.as_ref(),
            gpui::ClipboardKind::Primary => self.primary_contents.as_ref(),
        }
    }

    /// The files of the contents: the mime types to offer for them, each with its text.
    pub(super) fn files(&self) -> Option<[(&'static str, String); 2]> {
        crate::linux::platform::clipboard_files(self.contents.as_ref()?)
    }

    pub(super) fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    /// The mime types to offer for `item`: its image's, then text.
    pub(super) fn mime_types(item: &ClipboardItem) -> impl Iterator<Item = String> + use<> {
        let image = first_clipboard_image(item).map(|image| image.format.mime_type().to_owned());
        // ClipboardItem::text joins all strings and paths. Until a client asks
        // for the data, it is enough to know that some text is not empty.
        let has_text = item.entries().iter().any(|entry| match entry {
            gpui::ClipboardEntry::String(text) => !text.text().is_empty(),
            gpui::ClipboardEntry::ExternalPaths(paths) => paths
                .paths()
                .iter()
                .any(|path| !path.as_os_str().is_empty()),
            gpui::ClipboardEntry::Image(_) => false,
        });
        let text = has_text.then_some(TEXT_MIME_TYPES).into_iter().flatten();
        image.into_iter().chain(text.map(str::to_owned))
    }

    pub(super) fn source_mime(&self, source: &SourceId) -> String {
        format!(
            "{}-{}-{}",
            self.self_mime,
            source.protocol_id(),
            self.generation
        )
    }

    fn offered_source(&self, offer: &DataOffer<WlDataOffer>) -> Option<&SourceId> {
        // A clipboard manager can repeat an old marker. Without a live source,
        // the text and images have to come from the manager itself.
        offer.mime_types.iter().find_map(|mime| {
            let (id, generation) = mime
                .strip_prefix(&self.self_mime)?
                .strip_prefix('-')?
                .split_once('-')?;
            let id = id.parse::<u32>().ok()?;
            let generation = generation.parse::<u64>().ok()?;
            self.source
                .as_ref()
                .filter(|source| source.protocol_id() == id && self.generation == generation)
                .or_else(|| {
                    let (source, saved, _) = self.superseded_sources.get(&id)?;
                    (*saved == generation).then_some(source)
                })
        })
    }

    pub(super) fn bind_source(
        &mut self,
        source: SourceId,
        queue: &wayland_client::QueueHandle<super::WaylandClientStatePtr>,
    ) {
        if let Some(previous) = self.source.replace(source) {
            // The compositor can reject set_selection without sending cancelled. By the time
            // it answers the sync, all requests from before the change have been handled.
            self.connection
                .display()
                .sync(queue, RetiredSource(previous));
        }
    }

    pub(super) fn retire_source(&mut self, source: &SourceId) {
        // The sync does not confirm a new owner. Keep a confirmed source until it is
        // cancelled, even if the next request was rejected.
        if self.confirmed_source.as_ref() != Some(source) {
            self.remove_snapshot(source);
        }
    }

    pub(super) fn cancel_source(&mut self, source: &SourceId) {
        if self.confirmed_source.as_ref() == Some(source) {
            self.confirmed_source = None;
        }
        self.remove_snapshot(source);
        if self.source.as_ref() == Some(source) {
            self.source = None;
            self.drop_replaced_contents();
        }
    }

    pub(super) fn bind_primary_source(&mut self, source: SourceId) {
        self.primary_source = Some(source);
    }

    pub(super) fn cancel_primary_source(&mut self, source: &SourceId) {
        // Our own next selection cancels the source of the previous one too.
        if self.primary_source.as_ref() == Some(source) {
            self.primary_source = None;
            self.drop_replaced_contents();
        }
    }

    fn remove_snapshot(&mut self, source: &SourceId) {
        let id = source.protocol_id();
        if self
            .superseded_sources
            .get(&id)
            .is_some_and(|(key, _, _)| key == source)
        {
            self.superseded_sources.remove(&id);
        }
    }

    fn source_contents(&self, source: &SourceId) -> Option<&ClipboardItem> {
        if let Some((id, _, item)) = self.superseded_sources.get(&source.protocol_id())
            && id == source
        {
            return Some(item);
        }
        self.contents
            .as_ref()
            .filter(|_| self.source.as_ref() == Some(source))
    }

    pub(super) fn send(&self, source: &SourceId, mime_type: String, fd: OwnedFd) {
        let Some(contents) = self.source_contents(source) else {
            return;
        };
        if let Some(image) = first_clipboard_image(contents)
            && image.format.mime_type() == mime_type
        {
            self.send_bytes(fd, image.bytes.clone());
        } else if TEXT_MIME_TYPES.contains(&mime_type.as_str())
            && let Some(text) = contents.text()
        {
            self.send_bytes(fd, text.into_bytes());
        } else if let Some((_, files)) = crate::linux::platform::clipboard_files(contents)
            .into_iter()
            .flatten()
            .find(|&(files_type, _)| files_type == mime_type)
        {
            self.send_bytes(fd, files.into_bytes());
        }
    }

    pub(super) fn send_primary(&self, mime_type: String, fd: OwnedFd) {
        if TEXT_MIME_TYPES.contains(&mime_type.as_str())
            && let Some(contents) = &self.primary_contents
            && let Some(text) = contents.text()
        {
            self.send_bytes(fd, text.into_bytes());
        }
    }

    pub(super) fn read(
        &mut self,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        self.read_preferred_formats(preferences).or_else(|| {
            let offer = self.current_offer.as_ref()?;
            let item = offer.read_encoded_text(&self.connection)?;
            self.cached_read = Some(item.clone());
            Some(item)
        })
    }

    pub(super) fn read_primary(
        &mut self,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        self.read_primary_preferred_formats(preferences)
            .or_else(|| {
                let offer = self.current_primary_offer.as_ref()?;
                let item = offer.read_encoded_text(&self.connection)?;
                self.cached_primary_read = Some(item.clone());
                Some(item)
            })
    }

    pub(super) fn invalidate_reads(&mut self) {
        self.cached_read = None;
        self.cached_primary_read = None;
    }

    fn read_preferred_formats(
        &mut self,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        if self.contents_unannounced {
            return self.contents.clone();
        }
        let offer = self.current_offer.as_ref()?;
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }
        offer.stalled.set(false);

        if let Some(source) = self.offered_source(offer)
            && let Some(item) = self.source_contents(source)
        {
            return Some(item.clone());
        }

        let item = offer
            .read_copied_files(&self.connection)
            .or_else(|| offer.read_text_or_image(&self.connection, preferences))?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    fn read_primary_preferred_formats(
        &mut self,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        if self.primary_contents_unannounced {
            return self.primary_contents.clone();
        }
        let offer = self.current_primary_offer.as_ref()?;
        if let Some(cached) = self.cached_primary_read.clone() {
            return Some(cached);
        }
        offer.stalled.set(false);

        // A clipboard manager can repeat the marker after the contents are gone.
        if let Some(contents) = &self.primary_contents
            && offer.has_mime_type(&self.self_mime)
        {
            return Some(contents.clone());
        }

        let item = offer.read_text_or_image(&self.connection, preferences)?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        // The receiver may have supplied a blocking descriptor. The duplicate shares its mode.
        if FileDescriptor::dup(&fd)
            .and_then(|mut fd| fd.set_non_blocking(true))
            .log_err()
            .is_none()
        {
            return;
        }
        let file = File::from(fd);
        let mut written = 0;
        let mut write_pending = move |mut file: &File| {
            while written < bytes.len() {
                match file.write(&bytes[written..]) {
                    Ok(0) => break,
                    Ok(n) => written += n,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => return PostAction::Continue,
                    Err(err) => {
                        log::error!("Failed to write clipboard data: {err}");
                        break;
                    }
                }
            }
            PostAction::Remove
        };

        // Regular files and /dev/null accept writes but cannot be watched by epoll.
        if matches!(write_pending(&file), PostAction::Continue) {
            self.loop_handle
                .insert_source(
                    calloop::generic::Generic::new(
                        file,
                        calloop::Interest::WRITE,
                        calloop::Mode::Level,
                    ),
                    move |_, file, _| Ok(write_pending(file)),
                )
                .log_err();
        }
    }
}

#[cfg(test)]
mod stalled_source_tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[derive(Default)]
    struct Source {
        text: &'static [u8],
        sends_text: bool,
        thawed: Cell<bool>,
        requests: std::cell::RefCell<Vec<(String, File)>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
            let mut file = File::from(fd.try_clone_to_owned().unwrap());
            let is_text = mime_type == TEXT_MIME_TYPES[0];
            file.write_all(if is_text { self.text } else { b"image" })
                .unwrap();
            if !self.thawed.get() && !(is_text && self.sends_text) {
                self.requests.borrow_mut().push((mime_type, file));
            }
        }
    }

    #[test]
    fn a_stalled_source_ends_the_paste_but_not_the_next_one() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(Source {
            text: b"text",
            ..Default::default()
        });
        for mime_type in [TEXT_MIME_TYPES[0], "image/png", "image/jpeg", "image/webp"] {
            offer.add_mime_type(mime_type.into());
        }
        let preferences = ClipboardImagePreferences::new(&[]);
        let paste = |offer: &DataOffer<Source>| {
            offer.stalled.set(false);
            offer.read_text_or_image(&connection, &preferences)
        };

        assert_eq!(paste(&offer), None);
        let mut requests = offer.inner.requests.take();
        assert_eq!(requests.len(), 1);
        let (mime_type, file) = &mut requests[0];
        assert_eq!(mime_type, TEXT_MIME_TYPES[0]);
        let error = file.write_all(b"late").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);

        offer.inner.thawed.set(true);
        assert_eq!(
            paste(&offer),
            Some(ClipboardItem::new_string("text".into()))
        );
    }

    #[test]
    fn an_empty_text_next_to_a_stalled_image_is_not_the_answer() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(Source {
            sends_text: true,
            ..Default::default()
        });
        for mime_type in [TEXT_MIME_TYPES[0], "image/png"] {
            offer.add_mime_type(mime_type.into());
        }
        let preferences = ClipboardImagePreferences::new(&[]);
        assert_eq!(offer.read_text_or_image(&connection, &preferences), None);

        offer.inner.thawed.set(true);
        offer.stalled.set(false);
        assert_eq!(
            offer.read_text_or_image(&connection, &preferences),
            Some(Image::from_bytes(ImageFormat::PNG, b"image".to_vec()).into())
        );
    }
}

#[cfg(test)]
mod offer_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;
    use std::{io::Read as _, os::unix::net::UnixStream, sync::mpsc, time::Duration};

    #[test]
    fn primary_selection_sends_only_offered_text_formats() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection, event_loop.handle());
        clipboard.set_primary(ClipboardItem::new_string("sample".into()));

        let mut receive = |mime: &str| {
            let (mut reader, writer) = UnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            clipboard.send_primary(mime.into(), writer.into());
            event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            bytes
        };
        for mime in TEXT_MIME_TYPES {
            assert_eq!(receive(mime), b"sample");
        }
        assert!(receive(&clipboard.self_mime()).is_empty());
        assert!(receive("image/png").is_empty());
    }

    #[test]
    fn written_items_can_be_read_before_the_compositor_answers() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = calloop::EventLoop::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection, event_loop.handle());
        let preferences = ClipboardImagePreferences::new(&[]);
        let item = ClipboardItem::new_string("new".into());

        clipboard.set(item.clone());
        assert_eq!(clipboard.read(&preferences), Some(item.clone()));
        clipboard.set_primary(item.clone());
        assert_eq!(clipboard.read_primary(&preferences), Some(item));

        // Another program took the selections, then cleared them.
        clipboard.set_offer(None);
        assert_eq!(clipboard.read(&preferences), None);
        clipboard.set_primary_offer(None);
        assert_eq!(clipboard.read_primary(&preferences), None);
    }

    #[test]
    fn an_image_is_offered_in_its_own_format_and_text_as_text() {
        let png = Image::from_bytes(ImageFormat::PNG, vec![1, 2, 3]);
        let image = ClipboardItem::new_image(&png);
        assert!(Clipboard::mime_types(&image).eq([png.format.mime_type()]));
        let text = ClipboardItem::new_string("hello".into());
        assert!(Clipboard::mime_types(&text).eq(TEXT_MIME_TYPES));
    }

    #[test]
    fn text_offers_match_the_text_that_can_be_sent() {
        use gpui::{ClipboardEntry, ExternalPaths};

        let paths = |values: &[&str]| {
            ClipboardEntry::ExternalPaths(ExternalPaths(
                values.iter().copied().map(Into::into).collect(),
            ))
        };
        let empty = || ClipboardEntry::from(String::new());
        let image = || ClipboardEntry::Image(Image::empty());
        for entries in [
            vec![],
            vec![empty(), empty()],
            vec![paths(&[])],
            vec![paths(&["", ""]), empty(), image()],
            vec![empty(), String::from(" ").into()],
            vec![image(), paths(&["", "/file"])],
            vec![paths(&[""]), paths(&["/file"]), empty()],
        ] {
            let item = ClipboardItem { entries };
            let offered = Clipboard::mime_types(&item).collect::<Vec<_>>();
            for mime in TEXT_MIME_TYPES {
                assert_eq!(
                    offered.iter().any(|ty| ty == mime),
                    item.text().is_some(),
                    "{item:?}",
                );
            }
        }
    }

    #[test]
    fn clipboards_with_the_same_process_id_do_not_claim_each_others_offers() {
        let clipboard = || {
            let (client, _server) = UnixStream::pair().unwrap();
            let connection = Connection::from_socket(client).unwrap();
            let event_loop = calloop::EventLoop::try_new().unwrap();
            Clipboard::new(connection, event_loop.handle())
        };
        // Sandboxed apps have their own process IDs, so two of them can have the same one.
        assert_ne!(clipboard().self_mime(), clipboard().self_mime());
    }

    #[test]
    fn drags_do_not_push_out_the_clipboard_offer() {
        #[derive(Debug, PartialEq)]
        struct Offer(u32);

        impl ReceiveData for Offer {
            fn receive_data(&self, _mime_type: String, _fd: BorrowedFd<'_>) {}
        }

        let mut offers = Vec::new();
        assert_eq!(push_offer(&mut offers, Offer(1)), None);
        for drag in [2, 3, 4] {
            assert_eq!(push_offer(&mut offers, Offer(drag)), None);
            remove_offer(&mut offers, &Offer(drag));
        }
        assert_eq!(push_offer(&mut offers, Offer(5)), None);
        assert_eq!(push_offer(&mut offers, Offer(6)), Some(Offer(1)));
    }

    #[test]
    fn paste_to_dev_null_does_not_panic() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle());
        let sink = File::create("/dev/null").unwrap();

        clipboard.send_bytes(sink.into(), b"sample".to_vec());
    }

    #[test]
    fn paste_to_a_regular_file_writes_all_bytes() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle());
        let path = std::env::temp_dir().join(format!("gpui-paste-{}", Uuid::new_v4()));
        let writer = File::create_new(&path).unwrap();
        let mut reader = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();

        clipboard.send_bytes(writer.into(), b"sample".to_vec());
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"sample");
    }

    #[test]
    fn a_slow_paste_does_not_block_the_event_loop() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle());

        // More than a pipe holds, so the transfer has to wait for the reader.
        let bytes = vec![7; 1 << 20];
        let (mut pipe, writer) = std::io::pipe().unwrap();
        let (returned, event_loop_returned) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            // Start to read only when the event loop is free again.
            let was_free = event_loop_returned
                .recv_timeout(Duration::from_secs(10))
                .is_ok();
            let mut received = Vec::new();
            pipe.read_to_end(&mut received).unwrap();
            (was_free, received)
        });

        clipboard.send_bytes(writer.into(), bytes.clone());
        event_loop.dispatch(Some(Duration::ZERO), &mut ()).unwrap();
        // Fails when the reader gave up waiting, which `was_free` reports.
        let _ = returned.send(());
        while !reader.is_finished() {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .unwrap();
        }

        let (was_free, received) = reader.join().unwrap();
        assert!(was_free, "the event loop waited for the reader");
        assert!(received == bytes);
    }

    #[test]
    fn request_utf8_text_with_the_offered_mime_type() {
        struct Source(&'static str, &'static [u8]);

        impl ReceiveData for Source {
            fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
                assert_eq!(mime_type, self.0);
                File::from(fd.try_clone_to_owned().unwrap())
                    .write_all(self.1)
                    .unwrap();
            }
        }

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let uppercase = "text/plain;charset=UTF-8";
        let quoted = "Text/Plain; Charset=\"utf-8\"";
        let lowercase = "text/plain;charset=utf-8";
        let bare = "text/plain";
        let bytes = "Привет\r\nмир".as_bytes();
        for (offered, expected) in [
            (&[bare][..], bare),
            (&["TEXT/PLAIN"][..], "TEXT/PLAIN"),
            (&[bare, lowercase][..], lowercase),
            (&[bare, quoted][..], quoted),
            (&[uppercase][..], uppercase),
            (&[quoted][..], quoted),
            (&[uppercase, "UTF8_STRING", lowercase][..], "UTF8_STRING"),
            (&[quoted, lowercase, "UTF8_STRING"][..], lowercase),
        ] {
            let mut offer = DataOffer::new(Source(expected, bytes));
            for &mime_type in offered {
                offer.add_mime_type(mime_type.into());
            }
            assert_eq!(
                offer.read_text(&connection),
                Some(ClipboardItem::new_string("Привет\nмир".into())),
                "{offered:?}"
            );
        }

        let mut unsupported = DataOffer::new(Source("", bytes));
        unsupported.add_mime_type("text/plain;charset=iso-8859-1".into());
        unsupported.add_mime_type("text/html;charset=utf-8".into());
        assert_eq!(unsupported.read_text(&connection), None);

        let mut invalid = DataOffer::new(Source(bare, b"\xff"));
        invalid.add_mime_type(bare.into());
        assert_eq!(invalid.read_text(&connection), None);
    }

    #[test]
    fn empty_image_transfer_falls_back_to_next_offer() {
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

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(Source);
        offer.add_mime_type("image/png".into());
        for _ in 0..MAX_IMAGE_READ_ATTEMPTS {
            offer.add_mime_type("image/jxl".into());
        }
        let jxl = ImageFormat::from_mime_type("image/jxl").unwrap();
        let preferences = ClipboardImagePreferences::new(&[jxl]);
        assert_eq!(
            offer.read_image(&connection, &preferences),
            Some(Image::from_bytes(ImageFormat::PNG, b"png".to_vec()))
        );
    }

    #[test]
    fn clipboard_contents_follow_the_source_that_offered_them() {
        use wayland_client::Proxy as _;

        let (client, _server) = UnixStream::pair().expect("Wayland sockets");
        let connection = Connection::from_socket(client).expect("Wayland connection");
        let queue = connection.new_event_queue::<super::super::WaylandClientStatePtr>();
        let first_source = connection.display().id();
        let second_source = SourceId::null();
        let offer = WlDataOffer::inert(connection.backend().downgrade());
        let mut event_loop = calloop::EventLoop::try_new().expect("event loop");
        let mut clipboard = Clipboard::new(connection, event_loop.handle());
        let files = |path: &str| {
            let paths = gpui::ExternalPaths([path.into()].into_iter().collect());
            ClipboardItem::from(gpui::ClipboardEntry::ExternalPaths(paths))
        };
        clipboard.set(files("/one"));
        clipboard.bind_source(first_source.clone(), &queue.handle());
        let mut accepted = DataOffer::new(offer);
        accepted.add_mime_type(clipboard.source_mime(&first_source));
        clipboard.set_offer(Some(accepted.clone()));
        clipboard.set_offer(None);
        let second_item = files("/two");
        clipboard.set(second_item.clone());
        clipboard.bind_source(second_source.clone(), &queue.handle());
        clipboard.retire_source(&first_source);

        let mut receive = |id, mime_type: &str| {
            let (writer, mut reader) = UnixStream::pair().expect("paste pipe");
            reader.set_nonblocking(true).expect("nonblocking reads");
            clipboard.send(id, mime_type.into(), writer.into());
            event_loop
                .dispatch(std::time::Duration::ZERO, &mut ())
                .expect("write");
            let mut text = String::new();
            std::io::Read::read_to_string(&mut reader, &mut text).expect("text");
            text
        };
        for (source, path) in [(&first_source, "/one"), (&second_source, "/two")] {
            assert_eq!(receive(source, "UTF8_STRING"), path);
            let uri_list = format!("file://{path}\r\n");
            assert_eq!(receive(source, "text/uri-list"), uri_list);
        }
        clipboard.cancel_source(&first_source);
        assert_eq!(clipboard.source_contents(&first_source), None);
        accepted.add_mime_type("text/plain".into());
        assert_eq!(clipboard.offered_source(&accepted), None);
        clipboard.set_offer(Some(accepted.clone()));
        assert_eq!(clipboard.confirmed_source, None);
        assert_eq!(
            clipboard.source_contents(&second_source),
            Some(&second_item)
        );

        clipboard.cancel_source(&second_source);
        assert_eq!(clipboard.source_contents(&second_source), None);
        assert_eq!(clipboard.contents, None);

        // Wayland can hand out the same object ID again after delete_id.
        // The clipboard manager saved the marker of the first message with its text.
        clipboard.set(ClipboardItem::new_string("three".into()));
        clipboard.bind_source(first_source.clone(), &queue.handle());
        assert_eq!(clipboard.offered_source(&accepted), None);
        clipboard.set_offer(Some(accepted));
        assert_eq!(clipboard.confirmed_source, None);
    }

    #[test]
    fn an_offer_keeps_the_first_types_it_names_only() {
        #[derive(Debug, PartialEq)]
        struct Offer;

        impl ReceiveData for Offer {
            fn receive_data(&self, _mime_type: String, _fd: BorrowedFd<'_>) {}
        }

        let mut offer = DataOffer::new(Offer);
        for index in 0..100_000 {
            offer.add_mime_type(format!("x/{index}"));
        }
        let offers = [offer];
        let types = DataOffer::drag_types(&offers, &Offer);
        assert_eq!(types.len(), MAX_OFFERED_TYPES);
        assert_eq!(types[0], "x/0");
        assert_eq!(
            types[MAX_OFFERED_TYPES - 1],
            format!("x/{}", MAX_OFFERED_TYPES - 1)
        );
    }
}
