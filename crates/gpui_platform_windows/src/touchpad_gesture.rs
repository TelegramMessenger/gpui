#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GestureKind {
    None,
    Scroll,
    Pinch,
}

impl GestureKind {
    /// Returns the kind of the gesture after an update from `last_scale` to `scale`.
    ///
    /// Direct Manipulation reports both translation and scale in every content update.
    /// Translation values can shift during a pinch due to the zoom center shifting.
    /// We classify each gesture as either scroll or pinch and only emit one type of event.
    /// We allow Scroll -> Pinch (a pinch can start with a small pan) but not the reverse.
    ///
    /// A gesture that interrupts the inertia of a pinch starts at the scale of that pinch, so
    /// only a change of the scale makes a pinch.
    pub(crate) fn after_update(self, last_scale: f32, scale: f32) -> Self {
        if !float_equals(scale, last_scale) {
            Self::Pinch
        } else if self == Self::None {
            Self::Scroll
        } else {
            self
        }
    }
}

pub(crate) fn float_equals(f1: f32, f2: f32) -> bool {
    const EPSILON_SCALE: f32 = 0.00001;
    (f1 - f2).abs() < EPSILON_SCALE * f1.abs().max(f2.abs()).max(EPSILON_SCALE)
}

#[cfg(test)]
mod tests {
    use super::GestureKind::{self, None, Pinch, Scroll};

    fn follow(scales: &[f32]) -> Vec<GestureKind> {
        let mut gesture = None;
        scales
            .windows(2)
            .map(|scales| {
                gesture = gesture.after_update(scales[0], scales[1]);
                gesture
            })
            .collect()
    }

    #[test]
    fn a_pinch_can_start_with_a_pan_and_stays_a_pinch() {
        assert_eq!(
            follow(&[1.0, 1.0, 1.2, 1.2, 1.0]),
            [Scroll, Pinch, Pinch, Pinch]
        );
    }

    #[test]
    fn a_scroll_that_interrupts_the_inertia_of_a_pinch_is_a_scroll() {
        assert_eq!(follow(&[1.5, 1.5, 1.5]), [Scroll, Scroll]);
        assert_eq!(follow(&[1.5, 1.5, 1.6]), [Scroll, Pinch]);
    }
}
