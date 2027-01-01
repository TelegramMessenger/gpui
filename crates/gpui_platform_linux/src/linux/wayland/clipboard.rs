use std::{
    cell::Cell,
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{InsertError, LoopHandle, PostAction};
use filedescriptor::{FileDescriptor, Pipe};
use uuid::Uuid;
use wayland_client::{Connection, Proxy as _, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::copied_files::{copied_files, paths_from_uri_list};
use crate::linux::platform::{
    CLIPBOARD_MAX_BYTES, DragOffer, PIPE_READ_TIMEOUT, TRANSFER_TIME, clipboard_files,
    is_utf8_plain_text, read_fd_with_limit,
};
use gpui::{
    BackgroundExecutor, ClipboardEntry, ClipboardImagePreferences, ClipboardItem,
    ClipboardReadError, ClipboardString, Image, ImageFormat, Task, clipboard_text_or_image,
    first_clipboard_image, normalize_clipboard_line_endings, read_preferred_clipboard_image,
};
use gpui_util::ResultExt as _;

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

const PREFERRED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

const MAX_TEXT_READ_ATTEMPTS: usize = 4;
const MAX_IMAGE_READ_ATTEMPTS: usize = 9;

/// How many types of an offer count, as many as on X11.
const MAX_OFFERED_TYPES: usize = 256;

type ReadTask = Task<Result<Option<ClipboardItem>, ClipboardReadError>>;

type SourceId = wayland_client::backend::ObjectId;

pub(super) struct RetiredSource(pub(super) SourceId);

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    background_executor: BackgroundExecutor,
    self_mime: String,

    // Internal clipboard
    contents: Option<Contents>,
    source: Option<SourceId>,
    generation: u64,
    confirmed_source: Option<SourceId>,
    superseded_sources: gpui_util::collections::FxHashMap<u32, (SourceId, u64, Contents)>,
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
mod encoded_text;

/// What the app copied.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Contents {
    Item(ClipboardItem),
    /// See [`gpui::ClipboardFormats`].
    Formats(DragOffer),
}

impl Contents {
    /// The MIME types to offer, for files before those of their text.
    pub(super) fn mime_types(&self) -> Vec<String> {
        match self {
            Self::Item(item) => {
                let files = clipboard_files(item).into_iter().flatten();
                let files = files.map(|(mime_type, _)| mime_type.to_owned());
                files.chain(Clipboard::mime_types(item)).collect()
            }
            Self::Formats(formats) => formats.iter().map(|(name, _)| name.clone()).collect(),
        }
    }

    fn data(&self, mime_type: &str) -> Option<Vec<u8>> {
        let item = match self {
            Self::Item(item) => item,
            Self::Formats(formats) => {
                let (_, data) = formats.iter().find(|(name, _)| name == mime_type)?;
                return Some(data.to_vec());
            }
        };
        if let Some(image) = first_clipboard_image(item)
            && image.format.mime_type() == mime_type
        {
            return Some(image.bytes.clone());
        }
        if TEXT_MIME_TYPES.contains(&mime_type)
            && let Some(text) = item.text()
        {
            return Some(text.into_bytes());
        }
        let mut files = clipboard_files(item).into_iter().flatten();
        let (_, files) = files.find(|&(files_type, _)| files_type == mime_type)?;
        Some(files.into_bytes())
    }

    /// The item that the app pastes, as if another program had copied the contents.
    fn item(&self, preferences: &ClipboardImagePreferences) -> Option<ClipboardItem> {
        let formats = match self {
            Self::Item(item) => return Some(item.clone()),
            Self::Formats(formats) => formats,
        };
        let text = TEXT_MIME_TYPES.iter().find_map(|name| self.data(name));
        let text = text.and_then(|text| Some(text_entry(String::from_utf8(text).ok()?)));
        let files = self.data(FILE_LIST_MIME_TYPE);
        if let Some(paths) = files.and_then(|files| paths_from_uri_list(&files)) {
            return Some(copied_files(paths, text.map(ClipboardItem::from)));
        }
        let images = formats
            .iter()
            .filter_map(|(name, _)| Some((ImageFormat::from_mime_type(name)?, name.as_str())));
        clipboard_text_or_image(text, || {
            read_preferred_clipboard_image(images, preferences, |name| self.data(name))
        })
    }
}

pub(crate) trait ReceiveData {
    /// Asks for the data to be written to `fd`. Returns whether the offer was still valid.
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool;
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
        self.receive(mime_type, fd);
        self.is_alive()
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
        self.receive(mime_type, fd);
        self.is_alive()
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub(super) inner: T,
    mime_types: Vec<String>,
    stalled: Cell<bool>,
    /// When the paste has to end, however many types it asks for.
    deadline: Cell<Option<Instant>>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub(super) fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
            stalled: Cell::new(false),
            deadline: Cell::new(None),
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

    /// Asks the source for a type, and returns the pipe that it arrives in.
    fn request(&self, connection: &Connection, mime_type: &str) -> Option<FileDescriptor> {
        let pipe = Pipe::new().ok()?;
        let requested = self.inner.receive_data(mime_type.to_string(), unsafe {
            // SAFETY: The write end stays open through the receive request.
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        // A newer offer can replace this one during a background read. Nothing
        // is written then, which would look like empty contents.
        if !requested {
            return None;
        }
        connection.flush().ok()?;
        Some(pipe.read)
    }

    /// Starts a paste that may take `time` for all the types it asks for together.
    fn start_paste(&self, time: Duration) {
        self.stalled.set(false);
        self.deadline.set(Some(Instant::now() + time));
    }

    fn read_standard(
        &self,
        connection: &Connection,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        self.read_copied_files(connection)
            .or_else(|| self.read_text_or_image(connection, preferences))
            .or_else(|| self.read_encoded_text(connection))
    }

    fn read_primary(
        &self,
        connection: &Connection,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        self.read_text_or_image(connection, preferences)
            .or_else(|| self.read_encoded_text(connection))
    }

    fn read_bytes(&self, connection: &Connection, mime_type: &str) -> Option<Vec<u8>> {
        if self.stalled.get() {
            return None;
        }
        let fd = self.request(connection, mime_type)?;

        let deadline = self.deadline.get();
        let deadline = deadline.unwrap_or_else(|| Instant::now() + TRANSFER_TIME);
        match read_fd_with_limit(fd, PIPE_READ_TIMEOUT, CLIPBOARD_MAX_BYTES, deadline) {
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
        let mut seen = gpui_util::collections::FxHashSet::default();
        seen.insert(mime_type.as_str());
        let candidates = PREFERRED_TEXT_MIME_TYPES
            .into_iter()
            .filter(|other| self.has_mime_type(other))
            .chain(
                self.mime_types
                    .iter()
                    .map(String::as_str)
                    .filter(|other| is_utf8_plain_text(other)),
            )
            .filter(|other| seen.insert(*other))
            .take(MAX_TEXT_READ_ATTEMPTS - 1);
        for other in candidates {
            let Some(other_bytes) = self.read_bytes(connection, other) else {
                break;
            };
            if std::str::from_utf8(&other_bytes).is_ok() {
                return Some(other_bytes);
            }
        }
        Some(bytes)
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
                let damaged_text = damaged_text.filter(|_| !self.stalled.get())?;
                self.read_encoded_text_matching(connection, |text| !text.is_empty())
                    .or_else(|| (!self.stalled.get()).then(|| ClipboardItem::from(damaged_text)))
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
    pub(super) fn new(
        connection: Connection,
        loop_handle: LoopHandle<'static, ()>,
        background_executor: BackgroundExecutor,
    ) -> Self {
        Self {
            connection,
            loop_handle,
            background_executor,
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

    pub(super) fn set(&mut self, contents: Contents) {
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
        self.contents = Some(contents);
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
    pub(super) fn own_item(&self, kind: gpui::ClipboardKind) -> Option<ClipboardItem> {
        match kind {
            gpui::ClipboardKind::Standard => {
                let preferences = ClipboardImagePreferences::new(&[]);
                self.contents.as_ref()?.item(&preferences)
            }
            gpui::ClipboardKind::Primary => self.primary_contents.clone(),
        }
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

    fn source_contents(&self, source: &SourceId) -> Option<&Contents> {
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
        let contents = self.source_contents(source);
        if let Some(data) = contents.and_then(|contents| contents.data(&mime_type)) {
            self.send_bytes(fd, data);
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

    pub(super) fn invalidate_reads(&mut self) {
        self.cached_read = None;
        self.cached_primary_read = None;
    }

    pub(super) fn read(
        &mut self,
        preferences: &ClipboardImagePreferences,
    ) -> Option<ClipboardItem> {
        if let Some(contents) = self.own_contents() {
            return contents.item(preferences);
        }
        let offer = self.current_offer.as_ref()?;
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }
        // This blocks the UI.
        offer.start_paste(PIPE_READ_TIMEOUT);
        let item = offer.read_standard(&self.connection, preferences)?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    /// What the app copied itself, if that is what can be pasted now.
    fn own_contents(&self) -> Option<&Contents> {
        if self.contents_unannounced {
            return self.contents.as_ref();
        }
        self.source_contents(self.offered_source(self.current_offer.as_ref()?)?)
    }

    /// Whether other programs paste what the app copied, as far as the compositor has told.
    pub(super) fn owns_selection(&self) -> bool {
        self.source.is_some()
    }

    pub(super) fn offered(&self) -> Vec<String> {
        let offer = || Some(self.current_offer.as_ref()?.mime_types.clone());
        let own = self.own_contents().map(Contents::mime_types);
        own.or_else(offer).unwrap_or_default()
    }

    pub(super) fn read_format(
        &self,
        mime_type: &str,
        limit: usize,
        patience: Duration,
        executor: &BackgroundExecutor,
    ) -> Task<Option<Vec<u8>>> {
        if let Some(contents) = self.own_contents() {
            let data = contents.data(mime_type);
            return Task::ready(data.filter(|data| data.len() <= limit));
        }
        let offer = self.current_offer.as_ref();
        let offer = offer.filter(|offer| offer.has_mime_type(mime_type));
        let Some(pipe) = offer.and_then(|offer| offer.request(&self.connection, mime_type)) else {
            return Task::ready(None);
        };
        let deadline = Instant::now() + TRANSFER_TIME;
        executor
            .spawn_blocking(move || read_fd_with_limit(pipe, patience, limit, deadline).log_err())
    }

    pub(super) fn read_primary(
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

        // A clipboard manager can repeat the marker after the contents are gone.
        if let Some(contents) = &self.primary_contents
            && offer.has_mime_type(&self.self_mime)
        {
            return Some(contents.clone());
        }

        offer.start_paste(PIPE_READ_TIMEOUT);
        let item = offer.read_primary(&self.connection, preferences)?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub(super) fn read_async(&self, preferences: &ClipboardImagePreferences) -> ReadTask {
        if let Some(contents) = self.own_contents() {
            return Task::ready(Ok(contents.item(preferences)));
        }
        if self.cached_read.is_some() {
            return Task::ready(Ok(self.cached_read.clone()));
        }
        self.read_offer_async(&self.current_offer, preferences, DataOffer::read_standard)
    }

    pub(super) fn read_primary_async(&self, preferences: &ClipboardImagePreferences) -> ReadTask {
        if self.primary_contents_unannounced {
            return Task::ready(Ok(self.primary_contents.clone()));
        }
        let Some(offer) = &self.current_primary_offer else {
            return Task::ready(Ok(None));
        };
        if self.cached_primary_read.is_some() {
            return Task::ready(Ok(self.cached_primary_read.clone()));
        }
        if self.primary_contents.is_some() && offer.has_mime_type(&self.self_mime) {
            return Task::ready(Ok(self.primary_contents.clone()));
        }
        self.read_offer_async(
            &self.current_primary_offer,
            preferences,
            DataOffer::read_primary,
        )
    }

    fn read_offer_async<T: ReceiveData + Clone + Send + 'static>(
        &self,
        offer: &Option<DataOffer<T>>,
        preferences: &ClipboardImagePreferences,
        read: fn(&DataOffer<T>, &Connection, &ClipboardImagePreferences) -> Option<ClipboardItem>,
    ) -> ReadTask {
        let Some(offer) = offer.clone() else {
            return Task::ready(Ok(None));
        };
        let connection = self.connection.clone();
        let preferences = preferences.clone();
        self.background_executor.spawn_blocking(move || {
            offer.start_paste(TRANSFER_TIME);
            Ok(read(&offer, &connection, &preferences))
        })
    }

    pub(super) fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        // The receiver may have supplied a blocking descriptor. Writing more than a pipe
        // holds would then stop the event loop until the receiver reads. The duplicate
        // shares its mode.
        let Some(mut mode) = FileDescriptor::dup(&fd)
            .and_then(|mut fd| fd.set_non_blocking(true).map(|()| fd))
            .log_err()
        else {
            return;
        };
        let bytes = Arc::new(bytes);
        let mut written = 0;
        let inserted = self.loop_handle.insert_source(
            calloop::generic::Generic::new(
                File::from(fd),
                calloop::Interest::WRITE,
                calloop::Mode::Level,
            ),
            {
                let bytes = bytes.clone();
                move |_, file, _| Ok(write_available(&mut &**file, &bytes, &mut written))
            },
        );
        let Err(InsertError { inserted, error }) = inserted else {
            return;
        };
        // epoll rejects regular files and `/dev/null`, which a receiver can pass
        // instead of a pipe.
        log::debug!("writing clipboard contents in the background: {error}");
        let mut file = inserted.unwrap();
        self.background_executor
            .spawn_blocking(move || {
                let result = mode
                    .set_non_blocking(false)
                    .map_err(anyhow::Error::from)
                    .and_then(|()| Ok(file.write_all(&bytes)?));
                if let Err(err) = result {
                    log::error!("error writing clipboard contents: {err:?}");
                }
            })
            .detach();
    }
}

/// Writes `bytes` from `written` on until `fd` is full, and returns whether to wait for more room.
fn write_available(fd: &mut impl Write, bytes: &[u8], written: &mut usize) -> PostAction {
    while *written < bytes.len() {
        match fd.write(&bytes[*written..]) {
            Ok(0) => return PostAction::Remove,
            Ok(n) => *written += n,
            Err(err) if err.kind() == ErrorKind::WouldBlock => return PostAction::Continue,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(_) => return PostAction::Remove,
        }
    }
    PostAction::Remove
}

#[cfg(test)]
mod stalled_source_tests {
    use super::*;
    use std::{fs::File, os::unix::net::UnixStream};

    #[derive(Default)]
    struct Source {
        text: &'static [u8],
        sends_text: bool,
        thawed: Cell<bool>,
        requests: std::cell::RefCell<Vec<(String, File)>>,
    }

    impl ReceiveData for Source {
        fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
            let mut file = File::from(fd.try_clone_to_owned().unwrap());
            let is_text = mime_type == TEXT_MIME_TYPES[0];
            file.write_all(if is_text { self.text } else { b"image" })
                .unwrap();
            if !self.thawed.get() && !(is_text && self.sends_text) {
                self.requests.borrow_mut().push((mime_type, file));
            }
            true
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
    use gpui::TestAppContext;
    use std::{
        io::{Read as _, Seek as _},
        os::unix::net::UnixStream,
        sync::{Mutex, mpsc},
        thread,
        time::Duration,
    };

    #[gpui::test]
    fn primary_selection_sends_only_offered_text_formats(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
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

    #[gpui::test]
    fn written_items_can_be_read_before_the_compositor_answers(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = calloop::EventLoop::try_new().unwrap();
        let mut clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
        let preferences = ClipboardImagePreferences::new(&[]);
        let item = ClipboardItem::new_string("new".into());

        clipboard.set(Contents::Item(item.clone()));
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

    #[gpui::test]
    fn clipboards_with_the_same_process_id_do_not_claim_each_others_offers(
        cx: &mut TestAppContext,
    ) {
        let clipboard = || {
            let (client, _server) = UnixStream::pair().unwrap();
            let connection = Connection::from_socket(client).unwrap();
            let event_loop = calloop::EventLoop::try_new().unwrap();
            Clipboard::new(connection, event_loop.handle(), cx.executor())
        };
        // Sandboxed apps have their own process IDs, so two of them can have the same one.
        assert_ne!(clipboard().self_mime(), clipboard().self_mime());
    }

    #[test]
    fn drags_do_not_push_out_the_clipboard_offer() {
        #[derive(Debug, PartialEq)]
        struct Offer(u32);

        impl ReceiveData for Offer {
            fn receive_data(&self, _mime_type: String, _fd: BorrowedFd<'_>) -> bool {
                true
            }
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

    /// Writes its text when asked, unless a newer offer replaced it.
    #[derive(Clone)]
    struct TextSource {
        requests: Arc<Mutex<usize>>,
        alive: bool,
    }

    impl ReceiveData for TextSource {
        fn receive_data(&self, _: String, fd: BorrowedFd<'_>) -> bool {
            *self.requests.lock().unwrap() += 1;
            if self.alive {
                File::from(fd.try_clone_to_owned().unwrap())
                    .write_all(b"text")
                    .unwrap();
            }
            self.alive
        }
    }

    #[gpui::test]
    async fn an_async_read_does_not_wait_on_the_calling_thread(cx: &mut TestAppContext) {
        let text = ClipboardItem::new_string("text".into());
        for (alive, expected) in [(true, Some(text)), (false, None)] {
            let (client, _server) = UnixStream::pair().unwrap();
            let connection = Connection::from_socket(client).unwrap();
            let event_loop = EventLoop::try_new().unwrap();
            let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
            let requests = Arc::new(Mutex::new(0));
            let mut offer = DataOffer::new(TextSource {
                requests: requests.clone(),
                alive,
            });
            offer.add_mime_type("UTF8_STRING".into());

            let preferences = ClipboardImagePreferences::default();
            let read =
                clipboard.read_offer_async(&Some(offer), &preferences, DataOffer::read_primary);
            assert_eq!(*requests.lock().unwrap(), 0);
            assert_eq!(read.await, Ok(expected));
            assert_eq!(*requests.lock().unwrap(), 1);
        }
    }

    #[gpui::test]
    fn sending_to_a_file_writes_it_in_the_background(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());

        let path = std::env::temp_dir().join(format!("gpui-clipboard-{}", std::process::id()));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let null = File::options().write(true).open("/dev/null").unwrap();

        clipboard.send_bytes(file.try_clone().unwrap().into(), b"text".to_vec());
        clipboard.send_bytes(null.into(), b"text".to_vec());
        // kqueue accepts files, so they are written here on FreeBSD.
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        cx.run_until_parked();

        let mut written = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut written).unwrap();
        assert_eq!(written, "text");
    }

    #[test]
    fn writing_retries_interruptions_and_stops_when_nothing_is_accepted() {
        struct Receiver(Vec<std::io::Result<usize>>);

        impl Write for Receiver {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.0.remove(0)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut written = 0;
        let mut receiver = Receiver(vec![
            Ok(1),
            Err(ErrorKind::Interrupted.into()),
            Ok(1),
            Err(ErrorKind::WouldBlock.into()),
            Ok(0),
        ]);
        assert!(matches!(
            write_available(&mut receiver, b"text", &mut written),
            PostAction::Continue
        ));
        assert_eq!(written, 2);
        assert!(matches!(
            write_available(&mut receiver, b"text", &mut written),
            PostAction::Remove
        ));
        assert_eq!(written, 2);
    }

    #[test]
    fn a_source_that_sends_steadily_cannot_outlast_the_paste() {
        struct Source;

        impl ReceiveData for Source {
            fn receive_data(&self, _: String, fd: BorrowedFd<'_>) -> bool {
                let mut file = File::from(fd.try_clone_to_owned().unwrap());
                // Ends with the reader, or after the time that a failing test may take.
                thread::spawn(move || {
                    (0..400).all(|_| {
                        thread::sleep(Duration::from_millis(5));
                        file.write_all(b"x").is_ok()
                    })
                });
                true
            }
        }

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut offer = DataOffer::new(Source);
        offer.add_mime_type("UTF8_STRING".into());
        offer.add_mime_type("image/png".into());
        offer.start_paste(Duration::from_millis(50));
        let preferences = ClipboardImagePreferences::new(&[]);
        assert_eq!(offer.read_standard(&connection, &preferences), None);
        assert!(offer.stalled.get());
    }

    #[gpui::test]
    fn paste_to_dev_null_does_not_panic(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
        let sink = File::create("/dev/null").unwrap();

        clipboard.send_bytes(sink.into(), b"sample".to_vec());
    }

    #[gpui::test]
    fn paste_to_a_regular_file_writes_all_bytes(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
        let path = std::env::temp_dir().join(format!("gpui-paste-{}", Uuid::new_v4()));
        let writer = File::create_new(&path).unwrap();
        let mut reader = File::open(&path).unwrap();
        std::fs::remove_file(path).unwrap();

        clipboard.send_bytes(writer.into(), b"sample".to_vec());
        cx.run_until_parked();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"sample");
    }

    #[gpui::test]
    fn a_slow_paste_does_not_block_the_event_loop(cx: &mut TestAppContext) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());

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
            fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
                assert_eq!(mime_type, self.0);
                File::from(fd.try_clone_to_owned().unwrap())
                    .write_all(self.1)
                    .unwrap();
                true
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
            fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
                if mime_type == "image/png" {
                    File::from(fd.try_clone_to_owned().unwrap())
                        .write_all(b"png")
                        .unwrap();
                }
                true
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

    #[gpui::test]
    fn clipboard_contents_follow_the_source_that_offered_them(cx: &mut TestAppContext) {
        use wayland_client::Proxy as _;

        let (client, _server) = UnixStream::pair().expect("Wayland sockets");
        let connection = Connection::from_socket(client).expect("Wayland connection");
        let queue = connection.new_event_queue::<super::super::WaylandClientStatePtr>();
        let first_source = connection.display().id();
        let second_source = SourceId::null();
        let offer = WlDataOffer::inert(connection.backend().downgrade());
        let mut event_loop = calloop::EventLoop::try_new().expect("event loop");
        let mut clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());
        let files = |path: &str| {
            let paths = gpui::ExternalPaths([path.into()].into_iter().collect());
            Contents::Item(gpui::ClipboardEntry::ExternalPaths(paths).into())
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
        clipboard.set(Contents::Item(ClipboardItem::new_string("three".into())));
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
            fn receive_data(&self, _mime_type: String, _fd: BorrowedFd<'_>) -> bool {
                true
            }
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

    #[test]
    fn damaged_utf8_falls_back_to_encoded_text_before_replacement() {
        struct Source {
            payloads: &'static [(&'static str, &'static [u8])],
            stall_mime: Option<&'static str>,
            held: std::cell::RefCell<Vec<File>>,
        }

        impl ReceiveData for Source {
            fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) -> bool {
                let mut file = File::from(fd.try_clone_to_owned().unwrap());
                if let Some((_, bytes)) = self
                    .payloads
                    .iter()
                    .find(|(offered, _)| *offered == mime_type)
                {
                    file.write_all(bytes).unwrap();
                }
                if self.stall_mime == Some(mime_type.as_str()) {
                    self.held.borrow_mut().push(file);
                }
                true
            }
        }

        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let preferences = ClipboardImagePreferences::new(&[]);
        let text = |value: &str| Some(ClipboardItem::new_string(value.into()));
        let image: ClipboardItem = Image::from_bytes(ImageFormat::PNG, b"png".to_vec()).into();

        let mut latin1_offer = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                ("text/plain;charset=iso-8859-1", b"caf\xe9"),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        latin1_offer.add_mime_type("text/plain".into());
        latin1_offer.add_mime_type("text/plain;charset=iso-8859-1".into());
        assert_eq!(
            latin1_offer.read_text_or_image(&connection, &preferences),
            text("café")
        );

        let mut utf16_offer = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                (
                    "text/plain;charset=utf-16le",
                    &[b'c', 0, b'a', 0, b'f', 0, 0xe9, 0],
                ),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        utf16_offer.add_mime_type("text/plain".into());
        utf16_offer.add_mime_type("text/plain;charset=utf-16le".into());
        assert_eq!(
            utf16_offer.read_text_or_image(&connection, &preferences),
            text("café")
        );

        let mut damaged_only = DataOffer::new(Source {
            payloads: &[("text/plain", b"na\xefve")],
            stall_mime: None,
            held: Default::default(),
        });
        damaged_only.add_mime_type("text/plain".into());
        assert_eq!(
            damaged_only.read_text_or_image(&connection, &preferences),
            text("na\u{fffd}ve")
        );

        let mut bad_encoded = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"na\xefve"),
                ("text/plain;charset=utf-16le", &[0]),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        bad_encoded.add_mime_type("text/plain".into());
        bad_encoded.add_mime_type("text/plain;charset=utf-16le".into());
        assert_eq!(
            bad_encoded.read_text_or_image(&connection, &preferences),
            text("na\u{fffd}ve")
        );

        let mut empty_encoded = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                ("text/plain;charset=utf-16le", b""),
                ("text/plain;charset=iso-8859-1", b"caf\xe9"),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        empty_encoded.add_mime_type("text/plain".into());
        empty_encoded.add_mime_type("text/plain;charset=utf-16le".into());
        assert_eq!(
            empty_encoded.read_text_or_image(&connection, &preferences),
            text("caf\u{fffd}")
        );
        empty_encoded.add_mime_type("text/plain;charset=iso-8859-1".into());
        assert_eq!(
            empty_encoded.read_text_or_image(&connection, &preferences),
            text("café")
        );

        let mut image_offer = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                ("text/plain;charset=iso-8859-1", b"caf\xe9"),
                ("image/png", b"png"),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        image_offer.add_mime_type("text/plain".into());
        image_offer.add_mime_type("text/plain;charset=iso-8859-1".into());
        image_offer.add_mime_type("image/png".into());
        assert_eq!(
            image_offer.read_text_or_image(&connection, &preferences),
            Some(image)
        );

        let mut valid_replacement = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"a\xef\xbf\xbdb"),
                ("text/plain;charset=iso-8859-1", b"other"),
            ],
            stall_mime: None,
            held: Default::default(),
        });
        valid_replacement.add_mime_type("text/plain".into());
        valid_replacement.add_mime_type("text/plain;charset=iso-8859-1".into());
        assert_eq!(
            valid_replacement.read_text_or_image(&connection, &preferences),
            text("a\u{fffd}b")
        );

        let mut stalled_encoded = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                ("text/plain;charset=iso-8859-1", b"caf\xe9"),
            ],
            stall_mime: Some("text/plain;charset=iso-8859-1"),
            held: Default::default(),
        });
        stalled_encoded.add_mime_type("text/plain".into());
        stalled_encoded.add_mime_type("text/plain;charset=iso-8859-1".into());
        assert_eq!(
            stalled_encoded.read_text_or_image(&connection, &preferences),
            None
        );

        let mut stalled_image = DataOffer::new(Source {
            payloads: &[
                ("text/plain", b"caf\xe9"),
                ("text/plain;charset=iso-8859-1", b"caf\xe9"),
                ("image/png", b"png"),
            ],
            stall_mime: Some("image/png"),
            held: Default::default(),
        });
        stalled_image.add_mime_type("text/plain".into());
        stalled_image.add_mime_type("text/plain;charset=iso-8859-1".into());
        stalled_image.add_mime_type("image/png".into());
        assert_eq!(
            stalled_image.read_text_or_image(&connection, &preferences),
            None
        );
    }

    #[gpui::test]
    fn sending_to_a_receiver_that_is_not_reading_does_not_block_the_event_loop(
        cx: &mut TestAppContext,
    ) {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let mut event_loop = EventLoop::<()>::try_new().unwrap();
        let clipboard = Clipboard::new(connection, event_loop.handle(), cx.executor());

        // More than a pipe holds.
        let bytes = (0..1u32 << 18)
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let (mut read, write) = std::io::pipe().unwrap();
        let (dispatched, wait_for_dispatch) = mpsc::channel();
        let receiver = thread::spawn(move || {
            // The timeout only ends a failing test, by unblocking the event loop.
            let event_loop_returned = wait_for_dispatch
                .recv_timeout(Duration::from_secs(10))
                .is_ok();
            let mut received = Vec::new();
            read.read_to_end(&mut received).unwrap();
            (event_loop_returned, received)
        });

        clipboard.send_bytes(write.into(), bytes.clone());
        event_loop.dispatch(Duration::ZERO, &mut ()).unwrap();
        dispatched.send(()).ok();
        while !receiver.is_finished() {
            event_loop
                .dispatch(Duration::from_millis(10), &mut ())
                .unwrap();
        }

        let (event_loop_returned, received) = receiver.join().unwrap();
        assert!(event_loop_returned, "the write blocked the event loop");
        assert!(received == bytes, "received {} bytes", received.len());
    }
}
