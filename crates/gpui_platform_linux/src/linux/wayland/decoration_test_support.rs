use super::WaylandClientStatePtr;
use futures::channel::{mpsc, oneshot};
use std::{cell::RefCell, sync::Mutex};
use wayland_backend::client::ObjectId;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, protocol::wl_callback};
use wayland_protocols::xdg::{
    decoration::zv1::client::zxdg_toplevel_decoration_v1, shell::client::xdg_surface::XdgSurface,
};

pub(crate) use zxdg_toplevel_decoration_v1::Mode as DecorationMode;
type ConfiguredDecoration = wayland_backend::protocol::WEnum<DecorationMode>;

pub(crate) struct SurfaceAcknowledgement {
    pub(crate) serial: u32,
    pub(crate) decoration: Option<ConfiguredDecoration>,
}

struct Observer {
    target: ObjectId,
    decoration: Option<ConfiguredDecoration>,
    acknowledgements: mpsc::UnboundedSender<SurfaceAcknowledgement>,
}

thread_local! {
    static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
}

pub(crate) struct SurfaceProbe {
    surface: XdgSurface,
    queue: QueueHandle<WaylandClientStatePtr>,
}

impl SurfaceProbe {
    pub(crate) fn new(surface: XdgSurface, queue: QueueHandle<WaylandClientStatePtr>) -> Self {
        Self { surface, queue }
    }

    pub(crate) fn surface_id(&self) -> u32 {
        self.surface.id().protocol_id()
    }

    pub(crate) fn sync(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        let connection = Connection::from_backend(self.surface.backend().upgrade().unwrap());
        connection
            .display()
            .sync(&self.queue, SyncDone(Mutex::new(Some(sender))));
        receiver
    }

    pub(crate) fn observe(&self) -> mpsc::UnboundedReceiver<SurfaceAcknowledgement> {
        let (acknowledgements, receiver) = mpsc::unbounded();
        let target = self.surface.id();
        let previous = OBSERVER.replace(Some(Observer {
            target: target.clone(),
            decoration: None,
            acknowledgements,
        }));
        assert!(previous.is_none_or(|observer| observer.target == target));
        receiver
    }
}

impl Drop for SurfaceProbe {
    fn drop(&mut self) {
        OBSERVER.with_borrow_mut(|observer| {
            if observer
                .as_ref()
                .is_some_and(|o| o.target == self.surface.id())
            {
                observer.take();
            }
        });
    }
}

struct SyncDone(Mutex<Option<oneshot::Sender<()>>>);

impl Dispatch<wl_callback::WlCallback, SyncDone> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        data: &SyncDone,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(sender) = data.0.lock().unwrap().take()
        {
            let _ = sender.send(());
        }
    }
}

pub(crate) fn record_decoration(surface: &XdgSurface, mode: ConfiguredDecoration) {
    OBSERVER.with_borrow_mut(|observer| {
        if let Some(observer) = observer
            && observer.target == surface.id()
        {
            observer.decoration = Some(mode);
        }
    });
}

pub(crate) fn record_ack(surface: &XdgSurface, serial: u32) {
    OBSERVER.with_borrow_mut(|observer| {
        if let Some(observer) = observer
            && observer.target == surface.id()
        {
            let _ = observer
                .acknowledgements
                .unbounded_send(SurfaceAcknowledgement {
                    serial,
                    decoration: observer.decoration.take(),
                });
        }
    });
}
