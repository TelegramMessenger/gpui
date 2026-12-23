use x11rb::{
    protocol::xproto::{Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, PropMode},
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};
use xim::AHashMap;

use super::get_reply;

/// Hands `xim` the messages of the input method one at a time.
///
/// fcitx 4 goes through 21 properties in turn and writes to the first one twice in a row. If the
/// first message is still there, `xim` would remove both and read only one.
#[derive(Default)]
pub(super) struct XimMessages {
    /// Messages that were taken out of a property, but whose events are still to come.
    unread: AHashMap<Atom, Vec<u8>>,
}

impl XimMessages {
    pub(super) fn separate(
        &mut self,
        event: &mut ClientMessageEvent,
        xcb_connection: &XCBConnection,
    ) -> anyhow::Result<()> {
        let (window, [length, property, ..]) = (event.window, event.data.as_data32());
        let mut message = match self.unread.remove(&property) {
            Some(messages) => messages,
            None => {
                let any = AtomEnum::ANY;
                get_reply(
                    || "Failed to read a message of the X11 input method",
                    xcb_connection.get_property(true, window, property, any, 0, u32::MAX),
                )?
                .value
            }
        };
        let unread = message.split_off(message.len().min(length as usize));
        if !unread.is_empty() {
            self.unread.insert(property, unread);
        }
        // The input method doesn't write to a property with this name.
        let (property, kind) = (event.type_, AtomEnum::STRING);
        xcb_connection.change_property8(PropMode::REPLACE, window, property, kind, &message)?;
        event.data = [length, property, 0, 0, 0].into();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{CreateWindowAux, WindowClass},
    };

    // An input method puts a message into a property that still holds an earlier one.
    #[test]
    #[ignore = "requires a private display"]
    fn isolated_display_separates_input_method_messages() {
        let (connection, screen) = XCBConnection::connect(None).unwrap();
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id().unwrap();
        let (class, aux) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
        connection
            .create_window(0, window, root, 0, 0, 1, 1, 0, class, 0, &aux)
            .unwrap();
        let atom = |name: &[u8]| {
            let cookie = connection.intern_atom(false, name).unwrap();
            cookie.reply().unwrap().atom
        };
        let protocol = atom(b"_XIM_PROTOCOL");
        let properties = [atom(b"GPUI_TEST_0"), atom(b"GPUI_TEST_1")];
        let send = |property, message: &[u8]| {
            let (mode, kind) = (PropMode::APPEND, AtomEnum::STRING);
            connection
                .change_property8(mode, window, property, kind, message)
                .unwrap();
            let length = message.len() as u32;
            ClientMessageEvent::new(32, window, protocol, [length, property, 0, 0, 0])
        };
        let mut messages = XimMessages::default();
        let mut receive = |mut event| {
            messages.separate(&mut event, &connection).unwrap();
            // `xim` reads a message like this.
            let [length, property, ..] = event.data.as_data32();
            let cookie = connection.get_property(true, window, property, AtomEnum::ANY, 0, length);
            cookie.unwrap().reply().unwrap().value
        };

        let sent = [b"first", b"twice", b"other", b"again"];
        for order in [[0, 0, 1, 0], [0, 1, 0, 1]] {
            let events: [_; 4] = std::array::from_fn(|i| send(properties[order[i]], sent[i]));
            for (event, message) in events.into_iter().zip(sent) {
                assert_eq!(receive(event), message);
            }
        }
        assert_eq!(receive(send(properties[0], b"alone")), b"alone");
    }
}
