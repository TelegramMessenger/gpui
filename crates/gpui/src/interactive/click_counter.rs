use super::{HeldButtons, MouseButton, MouseUpEvent, PlatformInput};
use crate::{Modifiers, point, px};
use gpui_util::collections::FxHashMap;
use smallvec::SmallVec;

/// Counts the presses that make a double or triple click. A platform keeps in `Press` what it
/// needs to tell whether the next press is close enough in time and place.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct ClickCounter<Press> {
    pub last: Option<(MouseButton, Press)>,
    count: usize,
    /// The count of the last press of each button, for its release. Another button can be
    /// pressed before then.
    press_counts: FxHashMap<MouseButton, usize>,
    pub held: HeldButtons,
}

impl<Press> ClickCounter<Press> {
    /// Counts a press. It adds to the last one if that was of the same button and `continues`
    /// accepts it.
    pub fn press(
        &mut self,
        button: MouseButton,
        press: Press,
        continues: impl FnOnce(&Press) -> bool,
    ) -> usize {
        let follows =
            matches!(&self.last, Some((last, press)) if *last == button && continues(press));
        self.count = if follows { self.count + 1 } else { 1 };
        self.last = Some((button, press));
        self.press_counts.insert(button, self.count);
        self.held.press(button);
        self.count
    }

    /// The count of the button's last press, or of the last press of all if it had none.
    pub fn release(&mut self, button: MouseButton) -> usize {
        self.held.release(button);
        self.press_counts
            .get(&button)
            .copied()
            .unwrap_or(self.count)
    }

    /// Ends every press when the system takes the pointer away, because no release follows.
    pub fn cancel(&mut self, modifiers: Modifiers) -> SmallVec<[PlatformInput; 2]> {
        let held = std::mem::take(&mut self.held.0).into_iter();
        held.map(|button| {
            PlatformInput::MouseUp(MouseUpEvent {
                button,
                // An off-window release ends the press without clicking a hitbox (gpui#615).
                position: point(px(-1.), px(-1.)),
                modifiers,
                click_count: self.release(button),
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_has_the_count_of_its_own_press_or_else_of_the_last_one() {
        let mut clicks = ClickCounter::default();
        assert_eq!(clicks.release(MouseButton::Right), 0);
        clicks.press(MouseButton::Left, (), |_| true);
        clicks.press(MouseButton::Left, (), |_| true);
        assert_eq!(clicks.release(MouseButton::Right), 2);
        clicks.press(MouseButton::Right, (), |_| true);
        assert_eq!(clicks.release(MouseButton::Left), 2);
        assert_eq!(clicks.release(MouseButton::Right), 1);
    }

    #[test]
    fn cancelling_releases_each_button_once_outside_the_window() {
        let mut clicks = ClickCounter::default();
        for button in [MouseButton::Right, MouseButton::Right, MouseButton::Left] {
            clicks.press(button, (), |_| true);
        }
        let mut cancel = || {
            let releases = clicks.cancel(Modifiers::shift()).into_iter();
            let releases = releases.map(|input| match input {
                PlatformInput::MouseUp(up) => {
                    (up.button, up.position, up.modifiers, up.click_count)
                }
                input => panic!("unexpected {input:?}"),
            });
            releases.collect::<Vec<_>>()
        };
        let release = |button, count| (button, point(px(-1.), px(-1.)), Modifiers::shift(), count);
        assert_eq!(
            cancel(),
            [
                release(MouseButton::Right, 2),
                release(MouseButton::Left, 1)
            ]
        );
        assert_eq!(cancel(), []);
    }
}
