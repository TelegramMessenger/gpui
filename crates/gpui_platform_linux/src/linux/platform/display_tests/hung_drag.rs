//! A program that hangs while it drags a file sends neither `XdndLeave` nor `XdndDrop`, and its
//! window stays open.
use super::{open_window, x11_window};
use crate::linux::XcbAtoms;
use async_process::Command;
use futures::{StreamExt, channel::mpsc};
use gpui::{AsyncApp, ExternalPaths, Window, div, point, prelude::*, px};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

#[derive(Debug, PartialEq)]
enum Input {
    Click,
    Drop,
}

struct Target(mpsc::UnboundedSender<Input>);

impl Render for Target {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("target")
            .size_full()
            .on_click(cx.listener(|this, _, _, _| {
                let _ = this.0.unbounded_send(Input::Click);
            }))
            .on_drop(cx.listener(|this, _: &ExternalPaths, _, _| {
                let _ = this.0.unbounded_send(Input::Drop);
            }))
    }
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let (inputs, mut received) = mpsc::unbounded();
    let handle = open_window(cx, point(px(40.), px(40.)), move |_| Target(inputs)).await;
    let id = x11_window(handle, cx);

    let hung = drag_over(&id, cx).await;
    // The button is up, but nothing tells yet whether the program hangs or is slow.
    xdotool(&["mouseup", "1", "mousemove_relative", "8", "8"]).await;
    assert!(cx.update(|cx| cx.has_active_drag()));
    xdotool(&["click", "1"]).await;
    assert_eq!(received.next().await, Some(Input::Click));
    assert!(!cx.update(|cx| cx.has_active_drag()));
    // The program is back, too late for its drop.
    hung.drop_file();
    xdotool(&["click", "1"]).await;
    assert_eq!(received.next().await, Some(Input::Click));

    // The next drag comes from a slow program. Neither the pointer nor the wheel ends it.
    let slow = drag_over(&id, cx).await;
    xdotool(&["mouseup", "1", "mousemove_relative", "8", "8", "click", "4"]).await;
    slow.drop_file();
    assert_eq!(received.next().await, Some(Input::Drop));
    xdotool(&["click", "1"]).await;
    assert_eq!(received.next().await, Some(Input::Click));
    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

async fn xdotool(args: &[&str]) {
    let status = Command::new("xdotool").args(args).status().await.unwrap();
    assert!(status.success());
}

/// Presses the button in the window of a new program and drags its file into the target.
async fn drag_over(target: &str, cx: &mut AsyncApp) -> Source {
    let source = Source::new(target.parse().unwrap());
    xdotool(&["mousemove", "520", "420", "mousedown", "1"]).await;
    xdotool(&["mousemove", "--window", target, "32", "32"]).await;
    let drag = async move {
        source.enter();
        source
    };
    let source = cx.background_executor().spawn(drag).await;
    assert!(cx.update(|cx| cx.has_active_drag()));
    source
}

struct Source {
    connection: RustConnection,
    atoms: XcbAtoms,
    window: u32,
    target: u32,
}

impl Source {
    fn new(target: u32) -> Self {
        let (connection, screen) = x11rb::connect(None).unwrap();
        let atoms = XcbAtoms::new(&connection).unwrap().reply().unwrap();
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        // The press grabs the pointer for this window until the button is up.
        let press = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::BUTTON_PRESS);
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                500,
                400,
                40,
                40,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &press,
            )
            .unwrap();
        connection.map_window(window).unwrap().check().unwrap();
        Self {
            connection,
            atoms,
            window,
            target,
        }
    }

    fn send(&self, kind: u32, [a, b, c, d]: [u32; 4]) {
        let message = ClientMessageEvent::new(32, self.target, kind, [self.window, a, b, c, d]);
        self.connection
            .send_event(false, self.target, EventMask::NO_EVENT, message)
            .unwrap();
        self.connection.flush().unwrap();
    }

    /// Returns when the window has read the file, and answers nothing after that.
    fn enter(&self) {
        let Self {
            connection, atoms, ..
        } = self;
        connection
            .set_selection_owner(self.window, atoms.XdndSelection, x11rb::CURRENT_TIME)
            .unwrap();
        let pointer = connection
            .query_pointer(self.target)
            .unwrap()
            .reply()
            .unwrap();
        let place = (pointer.root_x as u32) << 16 | pointer.root_y as u32;
        let move_inside = || self.send(atoms.XdndPosition, [0, place, 0, atoms.XdndActionCopy]);
        self.send(atoms.XdndEnter, [5 << 24, atoms.TextUriList, 0, 0]);
        move_inside();
        // The window has the file once it answers a move that came after it. The first answer
        // after the file can be to an earlier move.
        let (mut has_file, mut moved_with_file) = (false, false);
        loop {
            match connection.wait_for_event().unwrap() {
                Event::SelectionRequest(request) => {
                    connection
                        .change_property8(
                            PropMode::REPLACE,
                            request.requestor,
                            request.property,
                            request.target,
                            b"file:///tmp/file",
                        )
                        .unwrap();
                    let answer = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: request.time,
                        requestor: request.requestor,
                        selection: request.selection,
                        target: request.target,
                        property: request.property,
                    };
                    connection
                        .send_event(false, request.requestor, EventMask::NO_EVENT, answer)
                        .unwrap();
                    connection.flush().unwrap();
                    has_file = true;
                }
                Event::ClientMessage(message) if message.type_ == atoms.XdndStatus => {
                    if moved_with_file {
                        return;
                    }
                    move_inside();
                    moved_with_file = has_file;
                }
                _ => {}
            }
        }
    }

    fn drop_file(&self) {
        self.send(self.atoms.XdndDrop, [0; 4]);
    }
}
