//! Files on the clipboard that aren't on disk, such as an attachment that was copied in Outlook or a
//! file from the other side of a Remote Desktop session.
use anyhow::Context as _;
use futures::{
    FutureExt as _,
    channel::oneshot,
    future::{LocalBoxFuture, Shared},
};
use gpui::{ExternalPaths, PromisedFiles};
use gpui_util::ResultExt as _;
use std::cell::RefCell;
use windows::Win32::System::{
    DataExchange::GetClipboardSequenceNumber,
    Ole::{OleGetClipboard, OleInitialize, OleUninitialize},
};

use crate::dropped_content::OfferedFiles;

type Copy = Shared<LocalBoxFuture<'static, Option<ExternalPaths>>>;

/// What the clipboard has since the last copy in any program.
#[derive(Default)]
struct Content {
    number: u32,
    id: u64,
    /// Its files, which all reads for one paste share.
    files: Option<Copy>,
}

thread_local! {
    static CONTENT: RefCell<Content> = RefCell::default();
}

/// Tells apart what programs have copied one after another.
pub(crate) fn current_content() -> u64 {
    CONTENT.with_borrow_mut(|content| {
        let number = sequence_number();
        if content.number != number {
            *content = Content {
                number,
                id: content.id + 1,
                files: None,
            };
        }
        content.id
    })
}

/// Has to be called before the clipboard is closed, after `content` was read from it. Its number
/// also goes up when a program hands over what it has only offered so far. While the clipboard is
/// open, no program can copy something else.
pub(crate) fn has_rendered(content: u64) {
    CONTENT.with_borrow_mut(|current| {
        if current.id == content {
            current.number = sequence_number();
        }
    });
}

/// The files that [`copy`] has already copied.
pub(crate) fn copied() -> Option<ExternalPaths> {
    current_content();
    let files = CONTENT.with_borrow(|content| content.files.as_ref()?.peek().cloned())?;
    files.filter(are_on_disk)
}

/// Copies the files of `content` into a temporary folder, unless that is done or under way. A new
/// paste tries again what has failed before.
pub(crate) fn copy(content: u64, timeout: impl Future<Output = ()> + 'static) -> Copy {
    CONTENT.with_borrow_mut(|current| {
        let earlier = current.files.take().filter(|files| {
            let files = files.peek();
            files.is_none_or(|files| files.as_ref().is_some_and(are_on_disk))
        });
        let files = earlier.unwrap_or_else(|| start_copy(content, timeout));
        if current.id == content {
            current.files = Some(files.clone());
        }
        files
    })
}

fn are_on_disk(files: &ExternalPaths) -> bool {
    files.paths().iter().all(|path| path.exists())
}

/// Copies the files on a thread of their own, which a source that hangs can keep.
fn start_copy(content: u64, timeout: impl Future<Output = ()> + 'static) -> Copy {
    let (send, receive) = oneshot::channel();
    let thread = std::thread::Builder::new().name("ClipboardFiles".into());
    let thread = thread.spawn(move || {
        // The files are removed if nobody waits for them any more.
        let _ = send.send(copy_on_this_thread());
    });
    async move {
        thread.log_err()?;
        let mut timeout = std::pin::pin!(timeout.fuse());
        let files = futures::select_biased! {
            files = receive.fuse() => files.log_err()?,
            _ = timeout => Err(anyhow::anyhow!("the source of the copied files takes too long")),
        };
        let files = files.log_err()?;
        (current_content() == content)
            .then(|| files.keep())
            .flatten()
    }
    .boxed_local()
    .shared()
}

fn copy_on_this_thread() -> anyhow::Result<PromisedFiles> {
    // The apartment is dropped last, after the data object is released.
    let _apartment = OleApartment::new()?;
    // SAFETY: OLE is initialized on this thread.
    let data = unsafe { OleGetClipboard() }.context("no data object")?;
    OfferedFiles::paste(&data)
}

fn sequence_number() -> u32 {
    // SAFETY: This only asks for a number.
    let number = unsafe { GetClipboardSequenceNumber() };
    #[cfg(test)]
    let number = number + tests::RENDERED.load(std::sync::atomic::Ordering::SeqCst);
    number
}

/// Initializes OLE on the current thread for as long as the guard lives.
struct OleApartment(std::marker::PhantomData<*const ()>);

impl OleApartment {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: The matching `OleUninitialize` runs on drop, on this thread, because the guard is
        // `!Send`.
        unsafe { OleInitialize(None)? };
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for OleApartment {
    fn drop(&mut self) {
        // SAFETY: `new` initialized OLE on this thread.
        unsafe { OleUninitialize() };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        clipboard::{read_from_clipboard, read_from_clipboard_async},
        window::tests::promised_files::{Source, dispatch_messages},
    };
    use futures::{executor::block_on, future};
    use gpui::{ClipboardEntry, ClipboardItem};
    use std::{
        collections::BTreeSet,
        ffi::OsString,
        sync::{
            LazyLock,
            atomic::{AtomicU32, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };
    use windows::Win32::{
        Foundation::HWND,
        System::{Com::IDataObject, Ole::OleSetClipboard},
    };

    /// How often a source has handed over what it had only offered. Windows counts that, Wine
    /// doesn't.
    pub(crate) static RENDERED: AtomicU32 = AtomicU32::new(0);

    type Request = (Option<Source>, mpsc::Sender<()>);

    /// Another program. It hands over what it has copied while it runs its message loop.
    static PROGRAM: LazyLock<mpsc::Sender<Request>> = LazyLock::new(|| {
        let (send, requests) = mpsc::channel::<Request>();
        std::thread::spawn(move || {
            let _apartment = OleApartment::new().unwrap();
            loop {
                dispatch_messages();
                let Ok((source, done)) = requests.try_recv() else {
                    continue;
                };
                let source = source.map(IDataObject::from);
                wait_until(|| {
                    // A reader that waits for this program can have the clipboard open.
                    dispatch_messages();
                    // SAFETY: OLE is initialized on this thread.
                    unsafe { OleSetClipboard(source.as_ref()) }.is_ok()
                });
                done.send(()).unwrap();
            }
        });
        send
    });

    /// Lets the other program copy something, or empty the clipboard.
    fn copy_in_program(source: Option<Source>) {
        let (done, is_done) = mpsc::channel();
        PROGRAM.send((source, done)).unwrap();
        is_done.recv().unwrap();
    }

    fn assert_disposable_clipboard() {
        assert_eq!(
            std::env::var("GPUI_TEST_RUNNER").as_deref(),
            Ok("github-hosted")
        );
    }

    fn read() -> Option<ClipboardItem> {
        read_from_clipboard(None, HWND::default())
    }

    fn paste() -> impl Future<Output = Option<ClipboardItem>> {
        read_from_clipboard_async(None, HWND::default(), future::pending())
    }

    fn files(item: Option<ClipboardItem>) -> ExternalPaths {
        let entries = item.as_ref().map(|item| item.entries());
        let Some([ClipboardEntry::ExternalPaths(paths), ..]) = entries else {
            panic!("no files: {item:?}");
        };
        paths.clone()
    }

    fn remove(files: &ExternalPaths) {
        std::fs::remove_dir_all(files.paths()[0].parent().unwrap()).unwrap();
    }

    fn folders() -> BTreeSet<OsString> {
        let entries = std::fs::read_dir(std::env::temp_dir()).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name());
        let names = names.filter(|name| name.to_string_lossy().starts_with("gpui-drop-"));
        names.collect()
    }

    /// Waits for another thread. One that reads the clipboard keeps it open for a moment.
    fn wait_until(is_done: impl Fn() -> bool) {
        let started_at = Instant::now();
        while !is_done() {
            assert!(started_at.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "writes to the disposable GitHub-hosted desktop clipboard"]
    fn isolated_clipboard_pastes_files_without_a_path() {
        assert_disposable_clipboard();
        let _desktop = crate::WindowsPlatform::lock_desktop_for_test();
        let source = Source::default();
        let (is_slow, copies) = (source.is_slow.clone(), source.copies.clone());
        is_slow.store(true, Ordering::SeqCst);
        copy_in_program(Some(source));
        // A synchronous read neither waits for the source nor asks it for the files.
        assert_eq!(read(), None);
        assert_eq!(copies.load(Ordering::SeqCst), 0);
        let rendered = RENDERED.load(Ordering::SeqCst);
        let first = paste();
        assert!(RENDERED.load(Ordering::SeqCst) > rendered);
        let second = copy(current_content(), future::pending());
        assert_eq!(read(), None);
        is_slow.store(false, Ordering::SeqCst);
        let paths = files(block_on(first));
        let folder = paths.paths()[0].parent().unwrap().to_owned();
        let expected = ["a report.pdf", "photos", "_con.txt"].map(|it| folder.join(it));
        assert_eq!(paths.paths(), expected);
        assert_eq!(std::fs::read(&expected[0]).unwrap(), b"report");
        assert_eq!(
            std::fs::read(expected[1].join("a cat.png")).unwrap(),
            b"cat"
        );
        assert_eq!(block_on(second).as_ref(), Some(&paths));
        for item in [read(), block_on(paste())] {
            assert_eq!(files(item), paths);
        }
        assert_eq!(copies.load(Ordering::SeqCst), 1);
        remove(&paths);
        assert_eq!(read(), None);
        let again = files(block_on(paste()));
        assert_ne!(again, paths);
        assert_eq!(copies.load(Ordering::SeqCst), 2);
        remove(&again);
        copy_in_program(None);
        assert_eq!(read(), None);
    }

    #[test]
    #[ignore = "writes to the disposable GitHub-hosted desktop clipboard"]
    fn isolated_clipboard_pastes_text_without_waiting_for_files() {
        assert_disposable_clipboard();
        let _desktop = crate::WindowsPlatform::lock_desktop_for_test();
        let source = Source {
            text: Some("a mail"),
            ..Source::default()
        };
        let copies = source.copies.clone();
        source.is_slow.store(true, Ordering::SeqCst);
        copy_in_program(Some(source));
        let expected = Some(ClipboardItem::new_string("a mail".into()));
        assert_eq!(paste().now_or_never(), Some(expected.clone()));
        assert_eq!(read(), expected);
        assert_eq!(copies.load(Ordering::SeqCst), 0);
        copy_in_program(None);
    }

    #[test]
    #[ignore = "writes to the disposable GitHub-hosted desktop clipboard"]
    fn isolated_clipboard_pastes_nothing_that_was_copied_after_the_paste() {
        assert_disposable_clipboard();
        let _desktop = crate::WindowsPlatform::lock_desktop_for_test();
        for text in [None, Some("")] {
            let before = folders();
            let source = Source {
                text,
                ..Source::default()
            };
            copy_in_program(Some(source));
            let item = paste();
            wait_until(|| {
                let folders = folders();
                let mut new = folders.difference(&before);
                new.any(|it| std::env::temp_dir().join(it).join("_con.txt").exists())
            });
            copy_in_program(Some(Source {
                text: Some("copied later"),
                ..Source::default()
            }));
            assert_eq!(block_on(item), None);
            let text = read().and_then(|item| item.text());
            assert_eq!(text.as_deref(), Some("copied later"));
            wait_until(|| folders() == before);
            copy_in_program(None);
        }
    }

    #[test]
    #[ignore = "writes to the disposable GitHub-hosted desktop clipboard"]
    fn isolated_clipboard_leaves_nothing_of_files_that_the_source_lost() {
        assert_disposable_clipboard();
        let _desktop = crate::WindowsPlatform::lock_desktop_for_test();
        let before = folders();
        let source = Source {
            is_lost: true,
            ..Source::default()
        };
        let (is_slow, copies) = (source.is_slow.clone(), source.copies.clone());
        copy_in_program(Some(source));
        for copied in 1..=2 {
            assert_eq!(block_on(paste()), None);
            assert_eq!(read(), None);
            assert_eq!(copies.load(Ordering::SeqCst), copied);
        }
        // One that hangs is given up after a while.
        is_slow.store(true, Ordering::SeqCst);
        let item = read_from_clipboard_async(None, HWND::default(), future::ready(()));
        assert_eq!(block_on(item), None);
        wait_until(|| copies.load(Ordering::SeqCst) == 3);
        is_slow.store(false, Ordering::SeqCst);
        wait_until(|| folders() == before);
        copy_in_program(None);
    }
}
