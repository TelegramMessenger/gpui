use std::cell::RefCell;

use gpui::PlatformInputHandler;

struct SlotState<T> {
    handler: Option<T>,
    generation: u64,
}

/// Guards a window's input handler so re-entrant edits or queries do not
/// restore a handler that was replaced or lost focus meanwhile.
pub(crate) struct InputHandlerSlot<T = PlatformInputHandler>(RefCell<SlotState<T>>);

impl<T> Default for InputHandlerSlot<T> {
    fn default() -> Self {
        Self(RefCell::new(SlotState {
            handler: None,
            generation: 0,
        }))
    }
}

impl<T> InputHandlerSlot<T> {
    pub(crate) fn set(&self, handler: T) {
        let mut state = self.0.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
        state.handler = Some(handler);
    }

    pub(crate) fn take(&self) -> Option<T> {
        self.0.borrow_mut().handler.take()
    }

    pub(crate) fn invalidate(&self) {
        let mut state = self.0.borrow_mut();
        state.generation = state.generation.wrapping_add(1);
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let (mut handler, generation) = {
            let mut state = self.0.borrow_mut();
            (state.handler.take()?, state.generation)
        };
        let result = f(&mut handler);
        let mut state = self.0.borrow_mut();
        if state.generation == generation {
            state.handler = Some(handler);
        }
        Some(result)
    }

    /// Queries the active handler, retrying if the callback replaces it and
    /// returning `None` if focus is lost before the query settles.
    pub(crate) fn query<R>(&self, mut f: impl FnMut(&mut T) -> R) -> Option<R> {
        const MAX_ATTEMPTS: usize = 4;
        for _ in 0..MAX_ATTEMPTS {
            let (mut handler, generation) = {
                let mut state = self.0.borrow_mut();
                (state.handler.take()?, state.generation)
            };
            let result = f(&mut handler);
            let mut state = self.0.borrow_mut();
            if state.generation == generation {
                state.handler = Some(handler);
                return Some(result);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_or_drops_handler_by_generation() {
        let slot = InputHandlerSlot::default();
        slot.set(1);
        assert_eq!(
            slot.with(|v| {
                *v += 1;
                *v
            }),
            Some(2)
        );
        assert_eq!(slot.take(), Some(2));
        assert_eq!(slot.with(|v| *v), None);

        for replacement in [Some(2), None] {
            slot.set(1);
            slot.with(|_| match replacement {
                Some(next) => slot.set(next),
                None => slot.invalidate(),
            });
            assert_eq!(slot.take(), replacement);
        }

        slot.set(1);
        slot.with(|_| {
            slot.set(2);
            assert_eq!(slot.take(), Some(2));
        });
        assert_eq!(slot.take(), None);

        slot.set(1);
        assert_eq!(
            slot.with(|_| {
                slot.set(10);
                slot.with(|v| {
                    *v += 5;
                    *v
                })
            }),
            Some(Some(15))
        );
        assert_eq!(slot.take(), Some(15));
    }

    #[test]
    fn query_retries_on_replacement_and_returns_none_on_focus_loss() {
        let slot = InputHandlerSlot::default();
        slot.set(1);
        assert_eq!(slot.query(|v| *v), Some(1));
        assert_eq!(slot.take(), Some(1));

        slot.set(1);
        assert_eq!(
            slot.query(|v| {
                if *v == 1 {
                    slot.set(2);
                }
                *v
            }),
            Some(2)
        );
        assert_eq!(slot.take(), Some(2));

        slot.set(1);
        assert_eq!(
            slot.query(|v| {
                slot.invalidate();
                *v
            }),
            None
        );
        assert_eq!(slot.take(), None);

        slot.set(1);
        assert_eq!(
            slot.query(|v| {
                slot.set(*v + 1);
                *v
            }),
            None
        );
        assert_eq!(slot.take(), Some(5));
    }
}
