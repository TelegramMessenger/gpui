//! Where an X11 input method opens its window.
use super::{
    LinuxPlatform,
    compose::{Edit, field},
    press_keys, run_app,
};
use futures::{FutureExt, StreamExt};
use gpui::{AsyncApp, WindowingModes};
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
use xim::{CommitData, Request, attrs};

const WINDOWS: usize = 2;
const LETTERS: usize = 2;

#[test]
#[ignore = "requires a private display and input devices"]
fn isolated_display_candidate_window_opens_at_the_caret() {
    let (started, ready) = std::sync::mpsc::channel();
    let input_method = std::thread::spawn(move || serve(started).unwrap());
    ready.recv().unwrap();
    run_app(Rc::new(LinuxPlatform::new(WindowingModes::all())), |cx| {
        Box::pin(async move {
            let timeout = cx.background_executor().timer(Duration::from_secs(15));
            futures::select! {
                _ = type_letters(cx).fuse() => {},
                _ = timeout.fuse() => panic!("timed out waiting for the input method"),
            }
        })
    });
    input_method.join().unwrap();
}

async fn type_letters(cx: &mut AsyncApp) {
    for _ in 0..WINDOWS {
        let (window, mut edits) = field(cx).await;
        let mut answers = 0;
        // Each letter moves the caret by 10 px.
        for letters in 0.. {
            press_keys(window, &["a"], cx).await;
            let answer = edits.next().await.unwrap();
            // The window gets the keys itself until the input method is connected.
            if answer != Edit::Commit(None, "a".into()) {
                let place = Some([10 * letters, 20]);
                assert_eq!(answer, Edit::Commit(None, format!("{place:?}")));
                answers += 1;
            }
            if answers == LETTERS {
                break;
            }
        }
    }
}

/// An input method that writes for each key where it would open its window.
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
    // Whether each input context has the focus, and the place of its caret.
    let mut contexts = vec![(false, None)];
    let mut answers = 0;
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
                ic_attrs: vec![attrs::PREEDIT_ATTRIBUTES, attrs::SPOT_LOCATION],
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
            Request::CreateIc { .. } => {
                contexts.push((false, None));
                Request::CreateIcReply {
                    input_method_id: 1,
                    input_context_id: contexts.len() as u16 - 1,
                }
            }
            Request::SetIcFocus {
                input_context_id, ..
            } => {
                contexts[usize::from(input_context_id)].0 = true;
                continue;
            }
            Request::SetIcValues {
                input_context_id,
                ic_attributes,
                ..
            } => {
                let (focused, place) = &mut contexts[usize::from(input_context_id)];
                for attribute in ic_attributes {
                    // Like IBus, ignore the place in a context without the focus. The name and the
                    // length of the spot location come before its value.
                    if *focused
                        && attribute.id == attrs::PREEDIT_ATTRIBUTES.id
                        && let [_, _, _, _, x0, x1, y0, y1] = attribute.value[..]
                    {
                        *place = Some([[x0, x1], [y0, y1]].map(i16::from_ne_bytes));
                    }
                }
                continue;
            }
            Request::ForwardEvent {
                input_context_id,
                xev,
                ..
            } if xev.response_type == KEY_PRESS_EVENT => {
                answers += 1;
                let (_, place) = contexts[usize::from(input_context_id)];
                Request::Commit {
                    input_method_id: 1,
                    input_context_id,
                    data: CommitData::Chars {
                        commited: format!("{place:?}").into(),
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
        if answers == WINDOWS * LETTERS {
            connection.sync()?;
            break;
        }
    }
    Ok(())
}
