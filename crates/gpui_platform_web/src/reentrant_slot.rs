use std::cell::RefCell;

/// A slot inside a `RefCell`-guarded owner whose value is checked out while running
/// user code so re-entrant borrows do not panic, while tracking mutations so a
/// re-entrant replacement (including a subsequent removal of that replacement) is
/// never overwritten or resurrected on restore.
pub(crate) struct ReentrantSlot<T> {
    value: Option<T>,
    generation: u64,
}

impl<T> Default for ReentrantSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> ReentrantSlot<T> {
    pub(crate) const fn new() -> Self {
        Self {
            value: None,
            generation: 0,
        }
    }

    pub(crate) fn is_some(&self) -> bool {
        self.value.is_some()
    }

    fn replace(&mut self, value: T) -> Option<T> {
        self.generation = self.generation.wrapping_add(1);
        self.value.replace(value)
    }

    fn take(&mut self) -> Option<T> {
        let value = self.value.take()?;
        self.generation = self.generation.wrapping_add(1);
        Some(value)
    }

    pub(crate) fn set_in<Owner>(
        owner: &RefCell<Owner>,
        select: impl FnOnce(&mut Owner) -> &mut Self,
        value: T,
    ) {
        let previous = select(&mut owner.borrow_mut()).replace(value);
        drop(previous);
    }

    pub(crate) fn take_in<Owner>(
        owner: &RefCell<Owner>,
        select: impl FnOnce(&mut Owner) -> &mut Self,
    ) -> Option<T> {
        select(&mut owner.borrow_mut()).take()
    }

    pub(crate) fn with_in<Owner, R>(
        owner: &RefCell<Owner>,
        select: impl Fn(&mut Owner) -> &mut Self,
        invoke: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        struct RestoreGuard<'a, Owner, T, S>
        where
            S: Fn(&mut Owner) -> &mut ReentrantSlot<T>,
        {
            owner: &'a RefCell<Owner>,
            select: S,
            value: Option<T>,
            generation: u64,
        }

        impl<Owner, T, S> Drop for RestoreGuard<'_, Owner, T, S>
        where
            S: Fn(&mut Owner) -> &mut ReentrantSlot<T>,
        {
            fn drop(&mut self) {
                let Some(value) = self.value.take() else {
                    return;
                };
                let discarded = {
                    let mut owner = self.owner.borrow_mut();
                    let slot = (self.select)(&mut owner);
                    if slot.generation == self.generation {
                        slot.value.replace(value)
                    } else {
                        Some(value)
                    }
                };
                drop(discarded);
            }
        }

        let (value, generation) = {
            let mut owner_ref = owner.borrow_mut();
            let slot = select(&mut owner_ref);
            let value = slot.value.take()?;
            (value, slot.generation)
        };
        let mut guard = RestoreGuard {
            owner,
            select,
            value: Some(value),
            generation,
        };
        let result = invoke(guard.value.as_mut()?);
        drop(guard);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::{Rc, Weak};

    struct Owner<T> {
        slot: ReentrantSlot<T>,
    }

    impl<T> Default for Owner<T> {
        fn default() -> Self {
            Self {
                slot: ReentrantSlot::default(),
            }
        }
    }

    #[test]
    fn normal_with_in_restores_value_and_nested_with_in_returns_none() {
        let owner = RefCell::new(Owner::<&'static str>::default());
        assert!(!owner.borrow().slot.is_some());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            None
        );

        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "initial");
        assert!(owner.borrow().slot.is_some());

        let result = ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |value| {
                assert!(!owner.borrow().slot.is_some());
                let nested =
                    ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |inner| *inner);
                assert_eq!(nested, None);
                *value
            },
        );
        assert_eq!(result, Some("initial"));
        assert!(owner.borrow().slot.is_some());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("initial")
        );
    }

    #[test]
    fn empty_reentrant_take_in_preserves_checked_out_value() {
        let owner = RefCell::new(Owner::<&'static str>::default());
        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "old");

        let taken_inside = ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |value| {
                assert_eq!(*value, "old");
                ReentrantSlot::take_in(&owner, |owner| &mut owner.slot)
            },
        );
        assert_eq!(taken_inside, Some(None));
        assert!(owner.borrow().slot.is_some());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("old")
        );
    }

    #[test]
    fn reentrant_set_in_is_not_overwritten_by_previous_value() {
        let owner = RefCell::new(Owner::<&'static str>::default());
        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "old");

        let nested_seen = ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |value| {
                assert_eq!(*value, "old");
                ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "new");
                assert!(owner.borrow().slot.is_some());
                ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |inner| *inner)
            },
        );
        assert_eq!(nested_seen, Some(Some("new")));
        assert!(owner.borrow().slot.is_some());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("new")
        );
        assert_eq!(
            ReentrantSlot::take_in(&owner, |owner| &mut owner.slot),
            Some("new")
        );
    }

    #[test]
    fn reentrant_set_then_take_does_not_resurrect_previous_value() {
        let owner = RefCell::new(Owner::<&'static str>::default());
        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "old");

        let taken_after_set = ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |_| {
                ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "temp");
                ReentrantSlot::take_in(&owner, |owner| &mut owner.slot)
            },
        );
        assert_eq!(taken_after_set, Some(Some("temp")));
        assert!(!owner.borrow().slot.is_some());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            None
        );
    }

    #[test]
    fn dropped_values_do_not_hold_refcell_borrow() {
        struct DropBorrowsOwner {
            owner: Weak<RefCell<Owner<Self>>>,
            drops: Rc<Cell<usize>>,
        }

        impl Drop for DropBorrowsOwner {
            fn drop(&mut self) {
                if let Some(owner) = self.owner.upgrade() {
                    let _guard = owner.borrow_mut();
                    self.drops.set(self.drops.get() + 1);
                }
            }
        }

        let drops = Rc::new(Cell::new(0));
        let owner = Rc::new(RefCell::new(Owner::<DropBorrowsOwner>::default()));
        let make = || DropBorrowsOwner {
            owner: Rc::downgrade(&owner),
            drops: Rc::clone(&drops),
        };

        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, make());
        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, make());
        assert_eq!(drops.get(), 1);

        ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |_| {
                ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, make());
            },
        );
        assert_eq!(drops.get(), 2);
        assert!(owner.borrow().slot.is_some());

        ReentrantSlot::with_in(
            &owner,
            |owner| &mut owner.slot,
            |_| {
                ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, make());
                let taken = ReentrantSlot::take_in(&owner, |owner| &mut owner.slot);
                assert!(taken.is_some());
            },
        );
        assert_eq!(drops.get(), 4);
        assert!(!owner.borrow().slot.is_some());
    }

    #[test]
    fn panic_during_with_in_restores_unchanged_slot_and_preserves_updates() {
        let owner = RefCell::new(Owner::<&'static str>::default());
        ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "stable");

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            ReentrantSlot::with_in(
                &owner,
                |owner| &mut owner.slot,
                |_| {
                    panic!("boom");
                },
            );
        }));
        assert!(panicked.is_err());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("stable")
        );

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            ReentrantSlot::with_in(
                &owner,
                |owner| &mut owner.slot,
                |_| {
                    assert_eq!(
                        ReentrantSlot::take_in(&owner, |owner| &mut owner.slot),
                        None
                    );
                    panic!("boom");
                },
            );
        }));
        assert!(panicked.is_err());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("stable")
        );

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            ReentrantSlot::with_in(
                &owner,
                |owner| &mut owner.slot,
                |_| {
                    ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "replacement");
                    panic!("boom");
                },
            );
        }));
        assert!(panicked.is_err());
        assert_eq!(
            ReentrantSlot::with_in(&owner, |owner| &mut owner.slot, |value| *value),
            Some("replacement")
        );

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            ReentrantSlot::with_in(
                &owner,
                |owner| &mut owner.slot,
                |_| {
                    ReentrantSlot::set_in(&owner, |owner| &mut owner.slot, "temp");
                    assert_eq!(
                        ReentrantSlot::take_in(&owner, |owner| &mut owner.slot),
                        Some("temp")
                    );
                    panic!("boom");
                },
            );
        }));
        assert!(panicked.is_err());
        assert!(!owner.borrow().slot.is_some());
    }
}
