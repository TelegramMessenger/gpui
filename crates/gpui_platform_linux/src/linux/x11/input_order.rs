use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use x11rb::protocol::{Event, xproto};

/// How long input waits for an input method that answers nothing. IBus and Fcitx 5 answer a key
/// in 2 to 15 ms, and the first one after their start in up to 110 ms.
pub(crate) const ANSWER_LIMIT: Duration = Duration::from_millis(200);

/// What an event does while keys are with the input method.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Turn {
    /// Acts where the typed text goes, so it waits for the text.
    Waits,
    /// Doesn't pass an event that waits.
    Follows,
    Passes,
}

struct SentKey {
    is_press: bool,
    code: u8,
    time: xproto::Timestamp,
    window: xproto::Window,
}

impl SentKey {
    fn new(key: &xproto::KeyPressEvent) -> Self {
        Self {
            is_press: key.response_type & 0x7f == xproto::KEY_PRESS_EVENT,
            code: key.detail,
            time: key.time,
            window: key.event,
        }
    }
}

/// The input method answers a key with a new message, behind the events that are queued already.
/// It sends nothing back for some keys that it consumes, so every wait ends.
#[derive(Default)]
pub(super) struct InputOrder {
    unanswered: VecDeque<SentKey>,
    held: VecDeque<(Turn, Event)>,
    /// When the last answer came, or the last key that nothing waited for yet.
    heard: Option<Instant>,
    /// Whether the first held event waits for an answer.
    is_blocked: bool,
}

impl InputOrder {
    pub(super) fn sent(&mut self, key: &xproto::KeyPressEvent, now: Instant) {
        self.unanswered.push_back(SentKey::new(key));
        if !self.is_blocked {
            self.heard = Some(now);
        }
    }

    /// A key that comes back also answers the ones before it, because answers come in order. So
    /// the release of a consumed key settles its press.
    pub(super) fn answered(&mut self, key: &xproto::KeyPressEvent, now: Instant) {
        let key = SentKey::new(key);
        let position = self.unanswered.iter().position(|sent| {
            (sent.is_press, sent.code, sent.time) == (key.is_press, key.code, key.time)
        });
        if let Some(position) = position {
            self.unanswered.drain(..=position);
            self.heard = Some(now);
        }
    }

    pub(super) fn forget(&mut self, window: xproto::Window) {
        self.unanswered.retain(|sent| sent.window != window);
    }

    pub(super) fn forget_all(&mut self) {
        self.unanswered.clear();
    }

    /// Forgets the keys of an input method that has been silent for too long. Only call this once
    /// the queue is empty, or its answers may still be in it.
    pub(super) fn give_up(&mut self, now: Instant) {
        if self.time_left(now) == Some(Duration::ZERO) {
            self.forget_all();
        }
    }

    pub(super) fn time_left(&self, now: Instant) -> Option<Duration> {
        let heard = self.heard.filter(|_| !self.unanswered.is_empty())?;
        Some(ANSWER_LIMIT.saturating_sub(now.duration_since(heard)))
    }

    /// Returns the event if its turn has come.
    pub(super) fn take_in(&mut self, turn: Turn, event: Event) -> Option<Event> {
        let must_wait = match turn {
            Turn::Passes => false,
            _ if !self.held.is_empty() => !self.releases_sent_key(&event),
            Turn::Waits => !self.unanswered.is_empty(),
            Turn::Follows => false,
        };
        if must_wait {
            self.is_blocked |= self.held.is_empty();
            self.held.push_back((turn, event));
            None
        } else {
            Some(event)
        }
    }

    /// The input method may answer only the release of a key, so that can't wait.
    fn releases_sent_key(&self, event: &Event) -> bool {
        let Event::KeyRelease(release) = event else {
            return false;
        };
        !self.held.iter().any(
            |(_, held)| matches!(held, Event::KeyPress(press) if press.detail == release.detail),
        )
    }

    pub(super) fn next(&mut self) -> Option<Event> {
        let (turn, _) = self.held.front()?;
        self.is_blocked = *turn == Turn::Waits && !self.unanswered.is_empty();
        if self.is_blocked {
            return None;
        }
        self.held.pop_front().map(|(_, event)| event)
    }

    pub(super) fn is_holding(&self) -> bool {
        !self.held.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(response_type: u8, detail: u8) -> xproto::KeyPressEvent {
        xproto::KeyPressEvent {
            response_type,
            detail,
            event: 7,
            ..Default::default()
        }
    }

    fn press(detail: u8) -> xproto::KeyPressEvent {
        key(xproto::KEY_PRESS_EVENT, detail)
    }

    fn release(detail: u8) -> xproto::KeyReleaseEvent {
        key(xproto::KEY_RELEASE_EVENT, detail)
    }

    fn click() -> Event {
        Event::XinputButtonPress(Default::default())
    }

    fn name(event: Option<Event>) -> &'static str {
        match event {
            None => "nothing",
            Some(Event::KeyPress(_)) => "key press",
            Some(Event::KeyRelease(_)) => "key release",
            Some(Event::XinputButtonPress(_)) => "button press",
            Some(Event::XinputMotion(_)) => "motion",
            Some(Event::XinputButtonRelease(_)) => "button release",
            Some(Event::FocusOut(_)) => "focus out",
            Some(_) => "other",
        }
    }

    #[test]
    fn nothing_waits_without_sent_keys() {
        let mut order = InputOrder::default();
        assert!(order.take_in(Turn::Waits, click()).is_some());
        assert!(!order.is_holding());
    }

    #[test]
    fn a_drag_stays_together_behind_the_keys() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        order.sent(&press(38), now);
        assert!(order.take_in(Turn::Waits, click()).is_none());
        let motion = Event::XinputMotion(Default::default());
        assert!(order.take_in(Turn::Follows, motion).is_none());
        let released = Event::XinputButtonRelease(Default::default());
        assert!(order.take_in(Turn::Waits, released).is_none());
        let focus = Event::FocusOut(Default::default());
        assert!(order.take_in(Turn::Waits, focus).is_none());
        assert_eq!(name(order.next()), "nothing");

        order.answered(&press(38), now);
        assert_eq!(name(order.next()), "button press");
        assert_eq!(name(order.next()), "motion");
        assert_eq!(name(order.next()), "button release");
        assert_eq!(name(order.next()), "focus out");
        assert!(!order.is_holding());
    }

    #[test]
    fn a_release_passes_only_if_its_press_does_not_wait() {
        let mut order = InputOrder::default();
        order.sent(&press(38), Instant::now());
        assert!(order.take_in(Turn::Waits, click()).is_none());
        let later = Event::KeyPress(press(56));
        assert!(order.take_in(Turn::Follows, later).is_none());
        let released = Event::KeyRelease(release(38));
        assert!(order.take_in(Turn::Follows, released).is_some());
        let released = Event::KeyRelease(release(56));
        assert!(order.take_in(Turn::Follows, released).is_none());
    }

    #[test]
    fn a_release_settles_the_presses_of_a_consumed_key() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        // A held key repeats its press.
        order.sent(&press(38), now);
        order.sent(&press(38), now);
        order.sent(&release(38), now);
        order.answered(&release(38), now);
        assert_eq!(order.time_left(now), None);
    }

    #[test]
    fn an_answer_does_not_settle_a_later_key_of_the_same_code() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        let later = xproto::KeyPressEvent {
            time: 5,
            ..press(38)
        };
        order.sent(&press(38), now);
        order.sent(&later, now);
        order.answered(&press(38), now);
        assert!(order.time_left(now).is_some());
        order.answered(&later, now);
        assert_eq!(order.time_left(now), None);
    }

    #[test]
    fn keys_sent_during_a_wait_do_not_prolong_it() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        order.sent(&press(38), now);
        assert!(order.take_in(Turn::Waits, click()).is_none());
        let almost = now + ANSWER_LIMIT - Duration::from_millis(1);
        order.sent(&release(38), almost);
        order.give_up(almost);
        assert_eq!(name(order.next()), "nothing");
        order.give_up(now + ANSWER_LIMIT);
        assert_eq!(name(order.next()), "button press");
        // Nothing is left of a key that never gets an answer.
        assert!(order.take_in(Turn::Waits, click()).is_some());
    }

    #[test]
    fn an_input_method_that_still_answers_is_waited_for() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        order.sent(&press(38), now);
        order.sent(&press(56), now);
        assert!(order.take_in(Turn::Waits, click()).is_none());
        let answer = now + ANSWER_LIMIT / 2;
        order.answered(&press(38), answer);
        order.give_up(now + ANSWER_LIMIT);
        assert_eq!(name(order.next()), "nothing");
        order.give_up(answer + ANSWER_LIMIT);
        assert_eq!(name(order.next()), "button press");
    }

    #[test]
    fn keys_of_a_closed_window_are_not_waited_for() {
        let mut order = InputOrder::default();
        let now = Instant::now();
        order.sent(&press(38), now);
        order.forget(7);
        assert_eq!(order.time_left(now), None);
    }
}
