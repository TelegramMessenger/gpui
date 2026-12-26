//! Drops files from a source that doesn't have them on disk, such as Outlook or a ZIP folder.
use super::{super::file_drop_target, inspect_window_on};
use crate::{
    WindowsPlatform,
    clipboard::{
        FILE_CONTENTS_FORMAT, FILE_DESCRIPTORS_FORMAT, global_bytes,
        promised_files::tests::RENDERED,
    },
};
use futures::{FutureExt, StreamExt, channel::mpsc};
use gpui::{DispatchEventResult, FileDropEvent, PlatformInput, WindowBounds};
use std::{
    mem::ManuallyDrop,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{
            DV_E_FORMATETC, E_NOTIMPL, OLE_E_ADVISENOTSUPPORTED, POINTL, S_OK, STG_E_READFAULT,
        },
        System::{
            Com::{
                DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0,
                TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            Ole::{CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_NONE},
            SystemServices::MK_LBUTTON,
        },
        UI::Shell::{
            IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateMemStream,
            SHCreateStdEnumFmtEtc,
        },
        UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW},
    },
    core::{BOOL, HRESULT, Ref, Result, implement},
};

/// The files that the source offers, their attributes and sizes.
const FILES: [(&str, u8, u8); 4] = [
    ("a report.pdf", 0, 6),
    ("photos", 0x10, 0),
    (r"photos\a cat.png", 0, 3),
    (r"..\..\con.txt", 0, 3),
];

#[implement(IDataObject, IDataObjectAsyncCapability)]
#[derive(Default)]
pub(crate) struct Source {
    /// Whether it lets the window copy the files after the drop.
    pub(crate) waits: bool,
    /// Whether it can't read its last file any more.
    pub(crate) is_lost: bool,
    /// Whether it doesn't hand over a file yet.
    pub(crate) is_slow: Arc<AtomicBool>,
    /// How often it was asked for its first file.
    pub(crate) copies: Arc<AtomicU32>,
    /// What it offers besides the files, and makes only when it is asked.
    pub(crate) text: Option<&'static str>,
    /// Whether it has handed over the names of the files.
    pub(crate) has_named: AtomicBool,
    /// The result and the effect of a copy after the drop, once it has begun and once it is over.
    pub(crate) operation: Arc<Mutex<Option<Option<(HRESULT, u32)>>>>,
}

fn format(id: u32, lindex: i32, tymed: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: id as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex,
        tymed: tymed as u32,
    }
}

fn descriptors() -> Vec<u8> {
    let mut descriptors = (FILES.len() as u32).to_le_bytes().to_vec();
    for (name, attributes, size) in FILES {
        let mut file = vec![0; 592];
        // `FD_ATTRIBUTES` and `FD_FILESIZE`.
        file[0] = 0x44;
        file[36] = attributes;
        file[68] = size;
        for (at, byte) in name.encode_utf16().flat_map(u16::to_le_bytes).enumerate() {
            file[72 + at] = byte;
        }
        descriptors.extend(file);
    }
    descriptors
}

fn memory(bytes: &[u8]) -> Result<STGMEDIUM> {
    let global = global_bytes(bytes).map_err(|_| STG_E_READFAULT)?;
    // The caller frees it.
    let global = ManuallyDrop::new(global);
    Ok(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: **global },
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

fn stream(bytes: &[u8]) -> STGMEDIUM {
    // SAFETY: The stream copies the bytes.
    let stream = unsafe { SHCreateMemStream(Some(bytes)) };
    STGMEDIUM {
        tymed: TYMED_ISTREAM.0 as u32,
        u: STGMEDIUM_0 {
            pstm: ManuallyDrop::new(stream),
        },
        pUnkForRelease: ManuallyDrop::new(None),
    }
}

impl IDataObject_Impl for Source_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> Result<STGMEDIUM> {
        // SAFETY: The caller lends a format.
        let wanted = unsafe { &*wanted };
        let id = u32::from(wanted.cfFormat);
        if id == *FILE_CONTENTS_FORMAT {
            let is_first = wanted.lindex == 0;
            self.copies.fetch_add(is_first.into(), Ordering::SeqCst);
            while self.is_slow.load(Ordering::SeqCst) {
                dispatch_messages();
            }
        }
        match (id, wanted.lindex) {
            (id, -1) if id == u32::from(CF_UNICODETEXT.0) => {
                let text = self.text.ok_or(DV_E_FORMATETC)?;
                RENDERED.fetch_add(1, Ordering::SeqCst);
                let units = text.encode_utf16().chain([0]);
                memory(&units.flat_map(u16::to_le_bytes).collect::<Vec<_>>())
            }
            (id, -1) if id == *FILE_DESCRIPTORS_FORMAT => {
                let is_first = !self.has_named.swap(true, Ordering::SeqCst);
                RENDERED.fetch_add(is_first.into(), Ordering::SeqCst);
                memory(&descriptors())
            }
            // Windows rounds the size of an allocation up.
            (id, 0) if id == *FILE_CONTENTS_FORMAT => memory(b"reportpadding"),
            (id, 2) if id == *FILE_CONTENTS_FORMAT => Ok(stream(b"cat")),
            (id, 3) if id == *FILE_CONTENTS_FORMAT && !self.is_lost => Ok(stream(b"con")),
            (id, 3) if id == *FILE_CONTENTS_FORMAT => Err(STG_E_READFAULT.into()),
            _ => Err(DV_E_FORMATETC.into()),
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        // SAFETY: The caller lends a format.
        let id = u32::from(unsafe { (*wanted).cfFormat });
        if [*FILE_DESCRIPTORS_FORMAT, *FILE_CONTENTS_FORMAT].contains(&id)
            || self.text.is_some() && id == u32::from(CF_UNICODETEXT.0)
        {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let mut formats = vec![
            format(*FILE_DESCRIPTORS_FORMAT, -1, TYMED_HGLOBAL.0),
            format(*FILE_CONTENTS_FORMAT, -1, TYMED_ISTREAM.0),
        ];
        let text = self.text.map(|_| CF_UNICODETEXT.0.into());
        formats.extend(text.map(|id| format(id, -1, TYMED_HGLOBAL.0)));
        // SAFETY: The formats are copied.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

impl IDataObjectAsyncCapability_Impl for Source_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.waits.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        *self.operation.lock().unwrap() = Some(None);
        Ok(())
    }

    fn InOperation(&self) -> Result<BOOL> {
        Ok((*self.operation.lock().unwrap() == Some(None)).into())
    }

    fn EndOperation(&self, result: HRESULT, _: Ref<IBindCtx>, effect: u32) -> Result<()> {
        *self.operation.lock().unwrap() = Some(Some((result, effect)));
        Ok(())
    }
}

/// Lets the program of this thread answer others for a moment.
pub(crate) fn dispatch_messages() {
    let mut message = MSG::default();
    // SAFETY: The messages belong to this thread.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&message);
        }
    }
    std::thread::sleep(Duration::from_millis(1));
}

#[test]
fn files_without_a_path_are_copied_after_the_drop() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| -> anyhow::Result<()> {
            let inner = platform.window_for_test(hwnd).unwrap();
            let (_, target) = file_drop_target(&inner);
            let (send, mut events) = mpsc::unbounded();
            inner.state.callbacks.input.set(Box::new(move |input| {
                if let PlatformInput::FileDrop(event) = input {
                    let _ = send.unbounded_send(event);
                }
                DispatchEventResult::default()
            }));
            let position = POINTL { x: 64, y: 80 };
            for (waits, is_lost) in [(false, false), (true, false), (false, true), (true, true)] {
                let operation = Arc::new(Mutex::new(None));
                let data: IDataObject = Source {
                    waits,
                    is_lost,
                    operation: operation.clone(),
                    ..Source::default()
                }
                .into();
                let mut effects = [DROPEFFECT_COPY; 2];
                // SAFETY: The data object and the effects outlive the synchronous COM calls.
                unsafe {
                    target.DragEnter(&data, MK_LBUTTON, position, &mut effects[0])?;
                    target.Drop(&data, MK_LBUTTON, position, &mut effects[1])?;
                }
                let refused = is_lost && !waits;
                let dropped = if refused {
                    DROPEFFECT_NONE
                } else {
                    DROPEFFECT_COPY
                };
                assert_eq!(effects, [DROPEFFECT_COPY, dropped]);

                let Some(FileDropEvent::PromiseEntered { paths, .. }) = events.next().await else {
                    panic!("no files entered");
                };
                let timeout = cx.background_executor().timer(Duration::from_secs(10));
                let event = futures::select! {
                    event = events.next().fuse() => event.unwrap(),
                    _ = timeout.fuse() => panic!("the drop didn't end"),
                };
                let result = operation.lock().unwrap().flatten();
                assert_eq!(result.is_some(), waits);
                if let Some((result, effect)) = result {
                    assert_eq!(result.is_ok(), !is_lost);
                    assert_eq!(effect == DROPEFFECT_COPY.0, !is_lost);
                }
                let folder = paths.paths()[0].parent().unwrap().to_owned();
                if is_lost {
                    assert!(matches!(event, FileDropEvent::Exited), "{event:?}");
                    assert!(!folder.exists());
                    continue;
                }
                let FileDropEvent::PromiseSubmit { paths: written, .. } = event else {
                    panic!("unexpected event: {event:?}");
                };
                assert_eq!(written, paths);
                let expected = ["a report.pdf", "photos", "_con.txt"].map(|it| folder.join(it));
                assert_eq!(written.paths(), expected);
                assert_eq!(std::fs::read(&expected[0])?, b"report");
                assert_eq!(std::fs::read(expected[1].join("a cat.png"))?, b"cat");
                assert_eq!(std::fs::read(&expected[2])?, b"con");
                std::fs::remove_dir_all(folder)?;
            }
            Ok(())
        },
    )?
}
