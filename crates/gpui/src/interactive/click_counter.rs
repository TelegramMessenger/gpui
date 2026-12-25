use super::MouseButton;
use gpui_util::collections::FxHashMap;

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
        self.count
    }

    /// The count of the button's last press, or of the last press of all if it had none.
    pub fn release_count(&self, button: MouseButton) -> usize {
        self.press_counts
            .get(&button)
            .copied()
            .unwrap_or(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_has_the_count_of_its_own_press_or_else_of_the_last_one() {
        let mut clicks = ClickCounter::default();
        assert_eq!(clicks.release_count(MouseButton::Right), 0);
        clicks.press(MouseButton::Left, (), |_| true);
        clicks.press(MouseButton::Left, (), |_| true);
        assert_eq!(clicks.release_count(MouseButton::Right), 2);
        clicks.press(MouseButton::Right, (), |_| true);
        assert_eq!(clicks.release_count(MouseButton::Left), 2);
        assert_eq!(clicks.release_count(MouseButton::Right), 1);
    }
}
