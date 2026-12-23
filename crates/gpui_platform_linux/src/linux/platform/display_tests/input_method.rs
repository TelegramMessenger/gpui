//! A small X11 input method that starts, ends and fails while the app runs.
use super::{
    compose::{Edit, TextField, field},
    press_keys,
};
use futures::{StreamExt, channel::mpsc};
use gpui::{AsyncApp, WindowHandle};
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
use xim::{CommitData, ErrorCode, ErrorFlag, PreeditDrawStatus, Request, attrs};

struct InputMethod {
    steps: mpsc::UnboundedReceiver<&'static str>,
    open: std::sync::mpsc::Sender<()>,
}

impl InputMethod {
    /// Starts an input method that answers each key with one of `answers` and ends when the last
    /// key is up.
    fn start(answers: Vec<Request>) -> Self {
        let (sender, steps) = mpsc::unbounded();
        let (open, opened) = std::sync::mpsc::channel();
        std::thread::spawn(move || serve(answers, sender, opened).unwrap());
        Self { steps, open }
    }

    async fn wait_for(&mut self, step: &str) {
        assert_eq!(self.steps.next().await, Some(step));
    }

    async fn accept(&mut self) {
        self.open.send(()).unwrap();
        self.wait_for("ready").await;
    }
}

fn serve(
    answers: Vec<Request>,
    steps: mpsc::UnboundedSender<&'static str>,
    opened: std::sync::mpsc::Receiver<()>,
) -> anyhow::Result<()> {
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
    connection.flush()?;

    let mut client = x11rb::NONE;
    let mut knows_caret = false;
    let mut answers = answers.into_iter();
    // Like fcitx 5 before 5.1.13, overlook the first event until the next one arrives.
    let mut overlooked = Some(connection.wait_for_event()?);
    connection.wait_for_event()?;
    for index in 0.. {
        let event = overlooked
            .take()
            .map_or_else(|| connection.wait_for_event(), Ok)?;
        let request = match event {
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
                // The app has removed the window of its last connection.
                assert!(connection.get_geometry(client)?.reply().is_err());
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
            Request::Open { .. } => {
                steps.unbounded_send("open")?;
                opened.recv()?;
                Request::OpenReply {
                    input_method_id: 1,
                    im_attrs: vec![],
                    ic_attrs: vec![
                        attrs::CLIENTWIN,
                        attrs::PREEDIT_ATTRIBUTES,
                        attrs::SPOT_LOCATION,
                    ],
                }
            }
            Request::EncodingNegotiation { .. } => Request::EncodingNegotiationReply {
                input_method_id: 1,
                category: 0,
                index: 0,
            },
            Request::GetImValues { .. } => Request::GetImValuesReply {
                input_method_id: 1,
                im_attributes: vec![],
            },
            Request::CreateIc {
                input_method_id: 0, ..
            }
            | Request::SetIcValues {
                input_method_id: 0, ..
            }
            | Request::ResetIc {
                input_method_id: 0, ..
            } => {
                panic!("the app sent a request before the connection was open")
            }
            Request::CreateIc { ic_attributes, .. } => {
                assert_ne!(ic_attributes[0].value, [0; 4], "the context has no window");
                knows_caret = ic_attributes.len() > 1;
                Request::CreateIcReply {
                    input_method_id: 1,
                    input_context_id: 1,
                }
            }
            Request::ForwardEvent { xev, .. } if xev.response_type == KEY_PRESS_EVENT => {
                answers.next().unwrap()
            }
            Request::ForwardEvent { .. } if answers.len() == 0 => break,
            _ => continue,
        };
        let (property, kind) = (atom(&format!("_server{index}"))?, AtomEnum::STRING);
        let data = xim::write_to_vec(&reply);
        connection.change_property8(PropMode::REPLACE, client, property, kind, &data)?;
        send(client, protocol, [data.len() as u32, property, 0, 0, 0])?;
        // The answer reaches the app before the next key, and before this connection ends.
        connection.sync()?;
        match reply {
            // The app has a context that knows where the caret is.
            Request::CreateIcReply { .. } if knows_caret => steps.unbounded_send("ready")?,
            Request::Error { .. } => steps.unbounded_send("failed")?,
            _ => {}
        }
    }
    Ok(())
}

fn commit(text: &str) -> Request {
    Request::Commit {
        input_method_id: 1,
        input_context_id: 1,
        data: CommitData::Chars {
            commited: text.into(),
            syncronous: false,
        },
    }
}

async fn type_key(
    window: WindowHandle<TextField>,
    edits: &mut mpsc::UnboundedReceiver<Edit>,
    expected: &str,
    cx: &mut AsyncApp,
) {
    press_keys(window, &["a"], cx).await;
    let expected = Edit::Commit(None, expected.into());
    assert_eq!(edits.next().await, Some(expected));
}

/// A connection that fails, or ends before the input method answers, leaves no window behind.
async fn check_unfinished_connections(
    window: WindowHandle<TextField>,
    edits: &mut mpsc::UnboundedReceiver<Edit>,
    cx: &mut AsyncApp,
) {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let root = connection.setup().roots[screen].root;
    let atom = |name: &[u8]| {
        let cookie = connection.intern_atom(false, name).unwrap();
        cookie.reply().unwrap().atom
    };
    let (names, name) = (atom(b"XIM_SERVERS"), atom(b"@server=gpui-test"));
    let windows = || {
        connection
            .query_tree(root)
            .unwrap()
            .reply()
            .unwrap()
            .children
    };
    let before = windows();
    // The first input method is not in the list yet, the second one is and doesn't answer.
    let lists: [&[u32]; 2] = [&[], &[name]];
    for list in lists {
        connection
            .change_property32(PropMode::REPLACE, root, names, AtomEnum::ATOM, list)
            .unwrap();
        for owner in [root, x11rb::NONE] {
            connection
                .set_selection_owner(owner, name, x11rb::CURRENT_TIME)
                .unwrap();
            connection.sync().unwrap();
            type_key(window, edits, "a", cx).await;
        }
    }
    assert_eq!(windows(), before);
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let composing = Request::PreeditDraw {
        input_method_id: 1,
        input_context_id: 1,
        caret: 1,
        chg_first: 0,
        chg_length: 0,
        status: PreeditDrawStatus::NO_FEEDBACK,
        preedit_string: b"x".into(),
        feedbacks: vec![],
    };
    let error = Request::Error {
        input_method_id: 1,
        input_context_id: 1,
        flag: ErrorFlag::empty(),
        code: ErrorCode::BadSomething,
        detail: String::new(),
    };
    let (first, mut first_edits) = field(cx).await;
    type_key(first, &mut first_edits, "a", cx).await;
    check_unfinished_connections(first, &mut first_edits, cx).await;

    // The input method starts after the app, and the focus moves while they connect.
    let mut input_method = InputMethod::start(vec![commit("ime"), composing]);
    input_method.wait_for("open").await;
    let (second, mut edits) = field(cx).await;
    type_key(second, &mut edits, "a", cx).await;
    input_method.accept().await;
    type_key(second, &mut edits, "ime", cx).await;

    // It ends during a composition. The text stays, and the next key arrives.
    press_keys(second, &["a"], cx).await;
    assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
    assert_eq!(edits.next().await, Some(Edit::Unmark));
    type_key(second, &mut edits, "a", cx).await;

    // It starts again.
    let mut input_method = InputMethod::start(vec![commit("ime"), error, commit("ime")]);
    input_method.wait_for("open").await;
    input_method.accept().await;
    type_key(second, &mut edits, "ime", cx).await;

    // After an error, the keys go to the window. The next focus connects again.
    press_keys(second, &["a"], cx).await;
    input_method.wait_for("failed").await;
    type_key(second, &mut edits, "a", cx).await;
    type_key(first, &mut first_edits, "a", cx).await;
    input_method.wait_for("open").await;
    input_method.accept().await;
    type_key(first, &mut first_edits, "ime", cx).await;
    for window in [first, second] {
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}
