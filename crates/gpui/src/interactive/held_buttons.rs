use super::MouseButton;
use smallvec::SmallVec;

/// The mouse buttons held down, in the order they were pressed.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct HeldButtons(pub(super) SmallVec<[MouseButton; 2]>);

impl HeldButtons {
    pub fn press(&mut self, button: MouseButton) {
        if !self.contains(button) {
            self.0.push(button);
        }
    }

    /// Returns whether the button was held.
    pub fn release(&mut self, button: MouseButton) -> bool {
        let held = self.0.len();
        self.0.retain(|other| *other != button);
        self.0.len() < held
    }

    pub fn contains(&self, button: MouseButton) -> bool {
        self.0.contains(&button)
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The button that pointer events report. The left button wins, so that clicking another
    /// button does not interrupt a drag.
    pub fn pressed_button(&self) -> Option<MouseButton> {
        let left = self.contains(MouseButton::Left);
        left.then_some(MouseButton::Left).or(self.0.last().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_button_does_not_interrupt_a_left_drag() {
        let mut held = HeldButtons::default();
        held.press(MouseButton::Left);
        held.press(MouseButton::Right);
        assert_eq!(held.pressed_button(), Some(MouseButton::Left));
        held.release(MouseButton::Right);
        assert_eq!(held.pressed_button(), Some(MouseButton::Left));
        held.release(MouseButton::Left);
        assert_eq!(held.pressed_button(), None);
    }

    #[test]
    fn releasing_one_button_keeps_the_others_held() {
        let mut held = HeldButtons::default();
        held.press(MouseButton::Right);
        held.press(MouseButton::Middle);
        assert_eq!(held.pressed_button(), Some(MouseButton::Middle));
        held.release(MouseButton::Middle);
        assert_eq!(held.pressed_button(), Some(MouseButton::Right));
        held.press(MouseButton::Left);
        held.release(MouseButton::Right);
        assert_eq!(held.pressed_button(), Some(MouseButton::Left));
    }
}
