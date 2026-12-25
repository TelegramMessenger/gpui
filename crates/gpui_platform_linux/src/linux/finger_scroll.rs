use gpui::{Modifiers, Pixels, Point, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

pub(super) const PIXELS_PER_UNIT: f32 = 3.0;

pub(super) struct FingerScroll<T> {
    target: Option<T>,
}

impl<T: PartialEq> FingerScroll<T> {
    pub(super) fn new() -> Self {
        Self { target: None }
    }

    pub(super) fn frame(
        &mut self,
        target: T,
        delta: Option<ScrollDelta>,
        stopped: bool,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) -> Option<ScrollEvent> {
        if let Some(delta) = delta {
            self.target = Some(target);
            Some(ScrollEvent {
                position,
                delta,
                modifiers,
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            })
        } else if stopped && self.target.as_ref() == Some(&target) {
            let (_, lift) = self.finish(position, modifiers, TouchPhase::Ended)?;
            Some(lift)
        } else {
            None
        }
    }

    /// Ends a scroll whose lift won't be heard. Returns the target that has to know.
    pub(super) fn cancel(
        &mut self,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) -> Option<(T, ScrollEvent)> {
        self.finish(position, modifiers, TouchPhase::Cancelled)
    }

    fn finish(
        &mut self,
        position: Point<Pixels>,
        modifiers: Modifiers,
        touch_phase: TouchPhase,
    ) -> Option<(T, ScrollEvent)> {
        let target = self.target.take()?;
        let scroll = ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(Point::default()),
            modifiers,
            touch_phase,
            source: ScrollSource::Pointer,
        };
        Some((target, scroll))
    }
}
