use super::{device_point, file_drop, open_window, x11_window};
use async_process::Command;
use futures::{StreamExt, channel::mpsc};
use gpui::{
    AsyncApp, ExternalDragPayload, ExternalPaths, FileDragPaths, Window, WindowHandle, div, point,
    prelude::*, px,
};
use std::{path::PathBuf, sync::Arc};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xfixes::ConnectionExt as _,
        xproto::{
            AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

struct Item;

#[derive(Debug, PartialEq)]
enum Dropped {
    Item,
    Files(Vec<PathBuf>),
}

struct Files {
    drops: mpsc::UnboundedSender<Dropped>,
}

impl Render for Files {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_drop(cx.listener(|this, _: &Item, _, _| {
                let _ = this.drops.unbounded_send(Dropped::Item);
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                let files = Dropped::Files(paths.paths().to_vec());
                let _ = this.drops.unbounded_send(files);
            }))
            .child(
                div()
                    .id("item")
                    .size(px(96.))
                    .on_drag(Item, |_, _, _, cx| cx.new(|_| gpui::Empty))
                    .external_drag_payload(|_: &Item, _, _| {
                        let files = dragged_paths().into_iter().map(|path| (path, false));
                        Some(ExternalDragPayload::Files(FileDragPaths::new(files)))
                    }),
            )
    }
}

fn dragged_paths() -> Vec<PathBuf> {
    vec!["/tmp/dragged/ё file".into(), "/tmp/dragged/other".into()]
}

const URI_LIST: &str = "file:///tmp/dragged/%D1%91%20file\r\nfile:///tmp/dragged/other\r\n";

pub(super) async fn check(cx: &mut AsyncApp) {
    let (drops, mut dropped) = mpsc::unbounded();
    let source = open_window(cx, point(px(40.), px(40.)), move |_| Files { drops }).await;
    let (drops, mut dropped_on_other) = mpsc::unbounded();
    let other = open_window(cx, point(px(440.), px(40.)), move |_| Files { drops }).await;
    let source_id: u32 = x11_window(source, cx).parse().unwrap();
    let target = Target::new();

    press_on_item(source, cx).await;
    xdotool(&["mousemove", "700", "500"]).await;
    target.expect_enter(source_id, cx).await;
    target.expect_position(source_id, (700, 500), cx).await;
    let drag_cursor = target.cursor();
    assert!(!cx.update(|cx| cx.has_active_drag()));
    target.answer(source_id, true);
    xdotool(&["mousemove", "710", "510"]).await;
    target.expect_position(source_id, (710, 510), cx).await;
    target.answer(source_id, true);
    xdotool(&["mouseup", "1"]).await;
    let time = target.expect_drop(source_id, cx).await;
    assert_eq!(target.read(time, cx).await, URI_LIST.as_bytes());
    target.finish(source_id);

    let file_drag = cx.background_executor().spawn(async move {
        file_drop::drag_offer(source_id, "text/uri-list", b"file:///tmp/file")
    });
    assert_eq!(file_drag.await.last(), Some(&1));
    let files = Dropped::Files(vec!["/tmp/file".into()]);
    assert_eq!(dropped.next().await, Some(files));

    press_on_item(source, cx).await;
    xdotool(&["mousemove", "700", "500"]).await;
    target.expect_enter(source_id, cx).await;
    target.expect_position(source_id, (700, 500), cx).await;
    target.answer(source_id, false);
    xdotool(&["mouseup", "1"]).await;
    target.expect_leave(source_id, cx).await;

    press_on_item(source, cx).await;
    xdotool(&["mousemove", "700", "500"]).await;
    target.expect_enter(source_id, cx).await;
    target.expect_position(source_id, (700, 500), cx).await;
    xdotool(&["mouseup", "1"]).await;
    target.answer(source_id, true);
    let time = target.expect_drop(source_id, cx).await;
    assert_eq!(target.read(time, cx).await, URI_LIST.as_bytes());
    target.finish(source_id);

    press_on_item(source, cx).await;
    xdotool(&["windowfocus", &source_id.to_string()]).await;
    xdotool(&["mousemove", "700", "500"]).await;
    target.expect_enter(source_id, cx).await;
    target.expect_position(source_id, (700, 500), cx).await;
    target.answer(source_id, true);
    xdotool(&["key", "Escape"]).await;
    target.expect_leave(source_id, cx).await;
    assert_ne!(target.cursor(), drag_cursor, "the drag still shows");
    xdotool(&["mouseup", "1"]).await;

    press_on_item(source, cx).await;
    xdotool(&["mousemove", "700", "500"]).await;
    target.expect_enter(source_id, cx).await;
    target.expect_position(source_id, (700, 500), cx).await;
    target.answer(source_id, false);
    move_within(source, (200., 150.), cx).await;
    target.expect_leave(source_id, cx).await;
    xdotool(&["mouseup", "1"]).await;
    assert_eq!(dropped.next().await, Some(Dropped::Item));

    press_on_item(source, cx).await;
    move_within(other, (200., 150.), cx).await;
    xdotool(&["mouseup", "1"]).await;
    let files = Dropped::Files(dragged_paths());
    assert_eq!(dropped_on_other.next().await, Some(files));

    assert!(matches!(dropped.try_recv(), Err(error) if error.is_empty()));
    assert!(!cx.update(|cx| cx.has_active_drag()));
    for window in [source, other] {
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}

async fn xdotool(args: &[&str]) {
    let status = Command::new("xdotool").args(args).status().await.unwrap();
    assert!(status.success());
}

async fn move_within(window: WindowHandle<Files>, position: (f32, f32), cx: &mut AsyncApp) {
    let id = x11_window(window, cx);
    let position = window
        .update(cx, |_, window, _| {
            device_point(point(px(position.0), px(position.1)), window.scale_factor())
        })
        .unwrap();
    let (x, y) = (position.x.to_string(), position.y.to_string());
    xdotool(&["mousemove", "--window", &id, &x, &y]).await;
}

async fn press_on_item(window: WindowHandle<Files>, cx: &mut AsyncApp) {
    move_within(window, (20., 20.), cx).await;
    xdotool(&["mousedown", "1"]).await;
    move_within(window, (60., 60.), cx).await;
}

struct Target {
    connection: Arc<RustConnection>,
    window: u32,
}

impl Target {
    fn new() -> Self {
        let (connection, screen) = x11rb::connect(None).unwrap();
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                connection.setup().roots[screen].root,
                600,
                400,
                200,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
        connection
            .xfixes_query_version(5, 0)
            .unwrap()
            .reply()
            .unwrap();
        let target = Self {
            connection: Arc::new(connection),
            window,
        };
        let aware = target.atom("XdndAware");
        target
            .connection
            .change_property32(PropMode::REPLACE, window, aware, AtomEnum::ATOM, &[5])
            .unwrap();
        target
            .connection
            .map_window(window)
            .unwrap()
            .check()
            .unwrap();
        target
    }

    fn atom(&self, name: &str) -> u32 {
        let cookie = self.connection.intern_atom(false, name.as_bytes()).unwrap();
        cookie.reply().unwrap().atom
    }

    fn cursor(&self) -> Vec<u32> {
        let reply = self.connection.xfixes_get_cursor_image().unwrap().reply();
        reply.unwrap().cursor_image
    }

    async fn event(&self, cx: &mut AsyncApp) -> Event {
        let connection = self.connection.clone();
        cx.background_executor()
            .spawn(async move { connection.wait_for_event().unwrap() })
            .await
    }

    async fn expect(&self, name: &str, source: u32, cx: &mut AsyncApp) -> [u32; 5] {
        loop {
            if let Event::ClientMessage(message) = self.event(cx).await {
                assert_eq!(message.type_, self.atom(name), "expected {name}");
                let data = message.data.as_data32();
                assert_eq!(data[0], source, "{name}");
                return data;
            }
        }
    }

    async fn expect_enter(&self, source: u32, cx: &mut AsyncApp) {
        let data = self.expect("XdndEnter", source, cx).await;
        let uri_list = self.atom("text/uri-list");
        assert_eq!(data[1..], [5 << 24, uri_list, 0, 0]);
    }

    async fn expect_position(&self, source: u32, (x, y): (u32, u32), cx: &mut AsyncApp) {
        let data = self.expect("XdndPosition", source, cx).await;
        assert_eq!(data[2], x << 16 | y);
        assert_eq!(data[4], self.atom("XdndActionCopy"));
    }

    async fn expect_leave(&self, source: u32, cx: &mut AsyncApp) {
        self.expect("XdndLeave", source, cx).await;
    }

    async fn expect_drop(&self, source: u32, cx: &mut AsyncApp) -> u32 {
        self.expect("XdndDrop", source, cx).await[2]
    }

    fn send(&self, source: u32, name: &str, data: [u32; 5]) {
        let message = ClientMessageEvent::new(32, source, self.atom(name), data);
        self.connection
            .send_event(false, source, EventMask::NO_EVENT, message)
            .unwrap()
            .check()
            .unwrap();
    }

    fn answer(&self, source: u32, accepts: bool) {
        let action = if accepts {
            self.atom("XdndActionCopy")
        } else {
            x11rb::NONE
        };
        let data = [self.window, u32::from(accepts), 0, 0, action];
        self.send(source, "XdndStatus", data);
    }

    fn finish(&self, source: u32) {
        let action = self.atom("XdndActionCopy");
        self.send(source, "XdndFinished", [self.window, 1, action, 0, 0]);
    }

    async fn read(&self, time: u32, cx: &mut AsyncApp) -> Vec<u8> {
        let selection = self.atom("XdndSelection");
        let uri_list = self.atom("text/uri-list");
        let property = self.atom("GPUI_TEST_DRAG");
        self.connection
            .convert_selection(self.window, selection, uri_list, property, time)
            .unwrap()
            .check()
            .unwrap();
        loop {
            if let Event::SelectionNotify(event) = self.event(cx).await {
                assert_eq!(event.property, property);
                break;
            }
        }
        let reply = self
            .connection
            .get_property(true, self.window, property, AtomEnum::ANY, 0, 4096)
            .unwrap()
            .reply()
            .unwrap();
        reply.value
    }
}
