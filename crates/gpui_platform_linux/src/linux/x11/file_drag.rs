//! The files or the text that the user drags out of a window, for the program that it is dropped on.
//!
//! This is the source side of XDND. The button that started the drag stays down, so the server sends
//! its moves and its release to the window of the press, wherever the pointer is.
//! <https://www.freedesktop.org/wiki/Specifications/XDND/>

use smallvec::{SmallVec, smallvec};
use std::time::Duration;
use x11rb::{
    protocol::xproto::{self, AtomEnum, ConnectionExt as _},
    xcb_ffi::XCBConnection,
};

use super::{XcbAtoms, get_reply};

const VERSION: u32 = 5;
/// Earlier versions don't tell when the target is done with the files.
const OLDEST_VERSION: u32 = 3;
/// How long a target can take to answer once the user has let go of the files.
pub(super) const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// A window that takes drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) window: xproto::Window,
    /// The window that gets the messages, which is another one if `window` has a proxy.
    pub(super) receiver: xproto::Window,
    pub(super) version: u32,
}

/// Where the pointer is on the root window, and since when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Spot {
    pub(super) x: i16,
    pub(super) y: i16,
    pub(super) time: xproto::Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Message {
    Enter,
    Position(Spot),
    Leave,
    Drop(xproto::Timestamp),
}

pub(super) type Messages = SmallVec<[(Target, Message); 3]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The button is down.
    Held,
    /// The button is up, and the target still has to say whether it takes the files.
    Released(xproto::Timestamp),
    /// The target reads the files.
    Dropped,
    /// The drag is over, but its button is still down.
    Cancelled,
    Over,
}

struct Visit {
    target: Target,
    accepts: bool,
    awaits_answer: bool,
    /// The last move that the target has not heard of. It gets the next one after its answer.
    unsent: Option<Spot>,
}

/// What the source and the target of a drag tell each other.
pub(super) struct FileDrag {
    pub(super) source: xproto::Window,
    /// The formats that the target can choose from.
    pub(super) types: Vec<xproto::Atom>,
    visit: Option<Visit>,
    phase: Phase,
}

impl FileDrag {
    pub(super) fn new(source: xproto::Window, types: Vec<xproto::Atom>) -> Self {
        Self {
            source,
            types,
            visit: None,
            phase: Phase::Held,
        }
    }

    /// Whether the moves and the release of the button belong to this drag.
    pub(super) fn has_button(&self) -> bool {
        matches!(self.phase, Phase::Held | Phase::Cancelled)
    }

    pub(super) fn is_held(&self) -> bool {
        self.phase == Phase::Held
    }

    /// Whether nothing more comes from the target. GPUI hears that the drag has ended then.
    pub(super) fn is_over(&self) -> bool {
        matches!(self.phase, Phase::Cancelled | Phase::Over)
    }

    /// The pointer moved, over `target` or over no window that takes drops.
    pub(super) fn moved(&mut self, target: Option<Target>, spot: Spot) -> Messages {
        let mut messages = Messages::new();
        if self.phase != Phase::Held {
            return messages;
        }
        if let Some(visit) = &mut self.visit
            && Some(visit.target) == target
        {
            if visit.awaits_answer {
                visit.unsent = Some(spot);
            } else {
                visit.awaits_answer = true;
                messages.push((visit.target, Message::Position(spot)));
            }
            return messages;
        }
        messages.extend(self.leave());
        if let Some(target) = target {
            messages.push((target, Message::Enter));
            messages.push((target, Message::Position(spot)));
            self.visit = Some(Visit {
                target,
                accepts: false,
                awaits_answer: true,
                unsent: None,
            });
        }
        messages
    }

    /// The target `window` said whether it takes the files at the last position.
    pub(super) fn answered(&mut self, window: xproto::Window, accepts: bool) -> Messages {
        let Some(visit) = self
            .visit
            .as_mut()
            .filter(|visit| visit.target.window == window)
        else {
            return Messages::new();
        };
        visit.accepts = accepts;
        visit.awaits_answer = false;
        if let Some(spot) = visit.unsent.take() {
            visit.awaits_answer = true;
            return smallvec![(visit.target, Message::Position(spot))];
        }
        self.settle()
    }

    pub(super) fn released(&mut self, time: xproto::Timestamp) -> Messages {
        if self.phase == Phase::Cancelled {
            self.phase = Phase::Over;
            return Messages::new();
        }
        self.phase = Phase::Released(time);
        self.settle()
    }

    /// Drops the files if the button is up and the target has answered.
    fn settle(&mut self) -> Messages {
        let Phase::Released(time) = self.phase else {
            return Messages::new();
        };
        match &self.visit {
            Some(visit) if visit.awaits_answer => Messages::new(),
            Some(visit) if visit.accepts => {
                self.phase = Phase::Dropped;
                smallvec![(visit.target, Message::Drop(time))]
            }
            _ => self.give_up(),
        }
    }

    /// The target `window` is done with the files.
    pub(super) fn finished(&mut self, window: xproto::Window) {
        if self.phase == Phase::Dropped
            && self
                .visit
                .as_ref()
                .is_some_and(|visit| visit.target.window == window)
        {
            self.visit = None;
            self.phase = Phase::Over;
        }
    }

    /// Ends the drag without a drop. The files can't be taken back once they are dropped.
    pub(super) fn cancel(&mut self) -> Messages {
        let messages = self.leave().into_iter().collect();
        self.phase = Phase::Cancelled;
        messages
    }

    /// Stops waiting, because the button is up and the target doesn't answer.
    pub(super) fn give_up(&mut self) -> Messages {
        let messages = self.leave().into_iter().collect();
        self.phase = Phase::Over;
        messages
    }

    fn leave(&mut self) -> Option<(Target, Message)> {
        let visit = self.visit.take()?;
        (self.phase != Phase::Dropped).then_some((visit.target, Message::Leave))
    }
}

/// Finds the window under the pointer that takes drops. Most of them are inside of a frame that the
/// window manager made.
pub(super) fn target_at(
    connection: &XCBConnection,
    atoms: &XcbAtoms,
    root: xproto::Window,
    (x, y): (i16, i16),
) -> Option<Target> {
    let mut window = root;
    loop {
        let translated = get_reply(
            || "Failed to find the window under a file drag",
            connection.translate_coordinates(root, window, x, y),
        )
        .ok()?;
        // Only the desktop itself, without a window under the pointer, can stand in for the root.
        if window != root || translated.child == x11rb::NONE {
            if let Some(target) = target_of(connection, atoms, window) {
                return Some(target);
            }
        }
        if translated.child == x11rb::NONE {
            return None;
        }
        window = translated.child;
    }
}

fn target_of(
    connection: &XCBConnection,
    atoms: &XcbAtoms,
    window: xproto::Window,
) -> Option<Target> {
    let read = |window, property, kind: AtomEnum| {
        let property = connection.get_property(false, window, property, kind, 0, 1);
        get_reply(|| "Failed to read what a window says about drops", property)
            .ok()?
            .value32()?
            .next()
    };
    let proxy = |window| read(window, atoms.XdndProxy, AtomEnum::WINDOW);
    // A proxy names itself as well. One that is left over from a program that crashed doesn't.
    let receiver = proxy(window)
        .filter(|receiver| proxy(*receiver) == Some(*receiver))
        .unwrap_or(window);
    let version = read(receiver, atoms.XdndAware, AtomEnum::ATOM)?;
    (version >= OLDEST_VERSION).then_some(Target {
        window,
        receiver,
        version: version.min(VERSION),
    })
}

/// The type and the data of a message from `source`.
pub(super) fn client_message(
    message: Message,
    source: xproto::Window,
    target: Target,
    types: &[xproto::Atom],
    atoms: &XcbAtoms,
) -> (xproto::Atom, [u32; 5]) {
    match message {
        Message::Enter => {
            let [first, second, third] =
                [0, 1, 2].map(|index| types.get(index).copied().unwrap_or(x11rb::NONE));
            // The target reads `XdndTypeList` of the source if there are more than three.
            let flags = target.version << 24 | u32::from(types.len() > 3);
            (atoms.XdndEnter, [source, flags, first, second, third])
        }
        Message::Position(Spot { x, y, time }) => {
            let place = u32::from(x as u16) << 16 | u32::from(y as u16);
            (
                atoms.XdndPosition,
                // File managers can choose a move, which takes the file away from the app.
                [source, 0, place, time, atoms.XdndActionCopy],
            )
        }
        Message::Leave => (atoms.XdndLeave, [source, 0, 0, 0, 0]),
        Message::Drop(time) => (atoms.XdndDrop, [source, 0, time, 0, 0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: Spot = Spot {
        x: 1,
        y: 2,
        time: 10,
    };
    const THERE: Spot = Spot {
        x: 3,
        y: 4,
        time: 20,
    };

    fn target(window: xproto::Window) -> Target {
        Target {
            window,
            receiver: window,
            version: VERSION,
        }
    }

    fn over(window: xproto::Window) -> FileDrag {
        let mut drag = FileDrag::new(1, vec![5]);
        let entered = drag.moved(Some(target(window)), HERE);
        assert_eq!(
            entered[..],
            [
                (target(window), Message::Enter),
                (target(window), Message::Position(HERE))
            ]
        );
        drag
    }

    #[test]
    fn files_are_dropped_once_the_target_takes_them() {
        for released_first in [false, true] {
            let mut drag = over(7);
            let dropped = if released_first {
                assert!(drag.released(30).is_empty());
                drag.answered(7, true)
            } else {
                assert!(drag.answered(7, true).is_empty());
                drag.released(30)
            };
            assert_eq!(dropped[..], [(target(7), Message::Drop(30))]);
            assert!(!drag.is_over());
            // Another window can't end the drag.
            drag.finished(8);
            assert!(!drag.is_over());
            drag.finished(7);
            assert!(drag.is_over() && !drag.has_button());
        }
    }

    #[test]
    fn a_target_that_refuses_gets_no_drop() {
        let mut drag = over(7);
        assert!(drag.answered(7, true).is_empty());
        assert_eq!(
            drag.moved(Some(target(7)), THERE)[..],
            [(target(7), Message::Position(THERE))]
        );
        assert!(drag.released(30).is_empty());
        // The answer to the last position counts.
        assert_eq!(drag.answered(7, false)[..], [(target(7), Message::Leave)]);
        assert!(drag.is_over());
    }

    #[test]
    fn a_target_gets_one_position_at_a_time_and_the_last_one() {
        let mut drag = over(7);
        let between = Spot { x: 9, ..HERE };
        assert!(drag.moved(Some(target(7)), between).is_empty());
        assert!(drag.moved(Some(target(7)), THERE).is_empty());
        assert!(drag.released(30).is_empty());
        assert_eq!(
            drag.answered(7, true)[..],
            [(target(7), Message::Position(THERE))]
        );
        assert_eq!(drag.answered(7, true)[..], [(target(7), Message::Drop(30))]);
    }

    #[test]
    fn each_window_on_the_way_hears_that_the_files_leave_it() {
        let mut drag = over(7);
        assert_eq!(
            drag.moved(Some(target(8)), THERE)[..],
            [
                (target(7), Message::Leave),
                (target(8), Message::Enter),
                (target(8), Message::Position(THERE))
            ]
        );
        // This answer is late, and says nothing about the window that the files are over now.
        assert!(drag.answered(7, true).is_empty());
        assert_eq!(drag.moved(None, HERE)[..], [(target(8), Message::Leave)]);
        assert!(drag.released(30).is_empty());
        assert!(drag.is_over());
    }

    #[test]
    fn a_cancelled_drag_keeps_its_button_until_the_release() {
        let mut drag = over(7);
        assert_eq!(drag.cancel()[..], [(target(7), Message::Leave)]);
        assert!(drag.is_over() && drag.has_button() && !drag.is_held());
        assert!(drag.moved(Some(target(8)), THERE).is_empty());
        assert!(drag.answered(7, true).is_empty());
        assert!(drag.released(30).is_empty());
        assert!(!drag.has_button());
    }

    #[test]
    fn a_silent_target_is_given_up() {
        let mut drag = over(7);
        assert!(drag.released(30).is_empty());
        assert_eq!(drag.give_up()[..], [(target(7), Message::Leave)]);
        assert!(drag.is_over());

        // It may still read files that were dropped, so it isn't told that they left.
        let mut drag = over(7);
        drag.answered(7, true);
        drag.released(30);
        assert!(drag.give_up().is_empty());
        assert!(drag.is_over());
    }
}
