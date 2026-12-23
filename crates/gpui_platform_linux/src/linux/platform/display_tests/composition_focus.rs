//! Which keys an X11 input method gets while the focus moves, and what becomes of its composition.
use super::{
    LinuxPlatform,
    compose::{Edit, TextField, field},
    press_keys, run_app,
};
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use gpui::{AsyncApp, WindowHandle, WindowingModes};
use std::{rc::Rc, time::Duration};
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask,
            KEY_PRESS_EVENT, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
        },
    },
    wrapper::ConnectionExt as _,
};
use xim::{CommitData, Request};

pub(super) fn check() {
    let platform = Rc::new(LinuxPlatform::new(WindowingModes::all()));
    let (started, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || serve(started).unwrap());
    ready.recv().unwrap();
    run_app(platform, |cx| {
        Box::pin(async move {
            let timeout = cx.background_executor().timer(Duration::from_secs(30));
            futures::select! {
                _ = move_focus_while_composing(cx).fuse() => {},
                _ = timeout.fuse() => panic!("timed out waiting for the input method"),
            }
        })
    });
}

async fn move_focus_while_composing(cx: &mut AsyncApp) {
    let (window, mut edits) = field(cx).await;
    assert_eq!(type_key(window, &mut edits, cx).await, "1");
    assert_eq!(type_key(window, &mut edits, cx).await, "2");

    // The next field starts a composition of its own.
    window
        .update(cx, |field, window, cx| field.become_next_field(window, cx))
        .unwrap();
    assert_eq!(edits.next().await, Some(Edit::Unmark));
    assert_eq!(type_key(window, &mut edits, cx).await, "1");

    let (keys, mut received) = mpsc::unbounded();
    let _observer = cx.update(|cx| {
        cx.observe_keystrokes(move |event, _, _| {
            let _ = keys.unbounded_send(event.keystroke.key.clone());
        })
    });
    window.update(cx, |_, window, cx| window.blur(cx)).unwrap();
    press_keys(window, &["b"], cx).await;
    assert_eq!(received.next().await.as_deref(), Some("b"));
    assert_eq!(edits.next().await, Some(Edit::Unmark));

    // That key ended the composition, so the field starts a new one.
    window
        .update(cx, |field, window, cx| field.take_focus(window, cx))
        .unwrap();
    assert_eq!(type_key(window, &mut edits, cx).await, "1");

    while received.try_recv().is_ok() {}
    window
        .update(cx, |field, _, _| field.set_accepts_input(false))
        .unwrap();
    press_keys(window, &["c"], cx).await;
    assert_eq!(received.next().await.as_deref(), Some("c"));
}

/// Types until the input method answers, because the window gets the keys before it is connected.
async fn type_key(
    window: WindowHandle<TextField>,
    edits: &mut mpsc::UnboundedReceiver<Edit>,
    cx: &mut AsyncApp,
) -> String {
    // The focused field takes text once it is drawn.
    let (send, drawn) = oneshot::channel();
    window
        .update(cx, |_, window, _| {
            window.on_next_frame(|window, _| {
                window.on_next_frame(|_, _| {
                    let _ = send.send(());
                });
            });
        })
        .unwrap();
    drawn.await.unwrap();
    loop {
        press_keys(window, &["a"], cx).await;
        match edits.next().await.unwrap() {
            Edit::Commit(None, text) if text != "a" => return text,
            edit => assert_eq!(edit, Edit::Commit(None, "a".into())),
        }
    }
}

/// An input method that doesn't report its composition, like fcitx 5 by default. For every key, it
/// commits the number of keys in the composition.
fn serve(started: std::sync::mpsc::Sender<()>) -> anyhow::Result<()> {
    let (connection, screen) = x11rb::connect(None)?;
    let atom = |name: &str| {
        let cookie = connection.intern_atom(false, name.as_bytes())?;
        anyhow::Ok(cookie.reply()?.atom)
    };
    let send = |window, kind, data: [u32; 5]| {
        let event = ClientMessageEvent::new(32, window, kind, data);
        connection.send_event(false, window, EventMask::NO_EVENT, event)?;
        connection.flush()
    };
    let connect = atom("_XIM_XCONNECT")?;
    let protocol = atom("_XIM_PROTOCOL")?;
    let root = connection.setup().roots[screen].root;
    let window = connection.generate_id()?;
    let (class, aux) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
    connection.create_window(0, window, root, 0, 0, 1, 1, 0, class, 0, &aux)?;
    let (names, name) = (atom("XIM_SERVERS")?, atom("@server=gpui-test")?);
    connection.change_property32(PropMode::REPLACE, root, names, AtomEnum::ATOM, &[name])?;
    connection.set_selection_owner(window, name, x11rb::CURRENT_TIME)?;
    connection.sync()?;
    started.send(())?;

    let mut client = x11rb::NONE;
    let mut keys = 0;
    for index in 0.. {
        let request = match connection.wait_for_event()? {
            Event::SelectionRequest(request) => {
                let (window, property) = (request.requestor, request.property);
                // The app doesn't read the answer to its second question, the locales.
                let (kind, value) = (request.target, b"@transport=X/");
                connection.change_property8(PropMode::REPLACE, window, property, kind, value)?;
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: window,
                    selection: request.selection,
                    target: request.target,
                    property,
                };
                connection.send_event(false, window, EventMask::NO_EVENT, notify)?;
                connection.flush()?;
                continue;
            }
            Event::ClientMessage(message) if message.type_ == connect => {
                client = message.data.as_data32()[0];
                send(client, connect, [window, 0, 0, 0, 0])?;
                continue;
            }
            Event::ClientMessage(message) if message.type_ == protocol => {
                let [length, property, ..] = message.data.as_data32();
                let kind = AtomEnum::ANY;
                let data = connection.get_property(true, window, property, kind, 0, length)?;
                xim::read(&data.reply()?.value)?
            }
            _ => continue,
        };
        let reply = match request {
            Request::Connect { .. } => Request::ConnectReply {
                server_major_protocol_version: 1,
                server_minor_protocol_version: 0,
            },
            Request::Open { .. } => Request::OpenReply {
                input_method_id: 1,
                im_attrs: vec![],
                ic_attrs: vec![],
            },
            Request::EncodingNegotiation { .. } => Request::EncodingNegotiationReply {
                input_method_id: 1,
                category: 0,
                index: 0,
            },
            Request::GetImValues { .. } => Request::GetImValuesReply {
                input_method_id: 1,
                im_attributes: vec![],
            },
            Request::CreateIc { .. } => Request::CreateIcReply {
                input_method_id: 1,
                input_context_id: 1,
            },
            Request::ResetIc { .. } => {
                keys = 0;
                continue;
            }
            Request::ForwardEvent { xev, .. } if xev.response_type == KEY_PRESS_EVENT => {
                keys += 1;
                Request::Commit {
                    input_method_id: 1,
                    input_context_id: 1,
                    data: CommitData::Chars {
                        commited: keys.to_string().into(),
                        syncronous: false,
                    },
                }
            }
            _ => continue,
        };
        let (property, kind) = (atom(&format!("_server{index}"))?, AtomEnum::STRING);
        let data = xim::write_to_vec(&reply);
        connection.change_property8(PropMode::REPLACE, client, property, kind, &data)?;
        send(client, protocol, [data.len() as u32, property, 0, 0, 0])?;
    }
    Ok(())
}
