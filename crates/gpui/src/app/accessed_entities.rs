use super::EntityId;
use gpui_util::collections::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::{cell::RefCell, rc::Rc};

/// The entities read by one part of a draw, while it is drawn.
#[derive(Default)]
pub(crate) struct AccessScope {
    /// Read directly in this part.
    pub(super) entities: FxHashSet<EntityId>,
    /// Read by the recorded parts inside this one, such as cached views.
    pub(super) recordings: Vec<AccessRecording>,
}

/// The entities read by a part of a draw that later frames can reuse. A frame that reuses the
/// part refers to its recording instead of copying the entities.
#[derive(Clone, Default)]
pub(crate) struct AccessRecording(Rc<RefCell<RecordingState>>);

const MAX_SPARE_RECORDINGS: usize = 16;

#[derive(Default)]
struct RecordingState {
    /// May repeat an entity that several phases read.
    entities: SmallVec<[EntityId; 2]>,
    recordings: Vec<AccessRecording>,
    /// How many tracked recordings refer to this one, or 1 for the one of the whole frame.
    uses: usize,
}

impl AccessRecording {
    /// Adds what `scope` read, leaving its entities in place. The current draw must have made
    /// this recording.
    pub(super) fn append(&self, scope: &mut AccessScope) {
        let mut state = self.0.borrow_mut();
        debug_assert_eq!(state.uses, 0, "the window already tracks this recording");
        state.entities.extend(scope.entities.iter().copied());
        state.recordings.append(&mut scope.recordings);
    }
}

/// The entities read by a window's last frame.
///
/// Each recording in the frame counts once for the entities it lists. Only recordings that
/// enter or leave the frame are visited, so reused ones cost nothing for their entities.
#[derive(Default)]
pub(super) struct TrackedEntities {
    uses: FxHashMap<EntityId, usize>,
    frame: AccessRecording,
}

impl TrackedEntities {
    pub(super) fn contains(&self, entity: EntityId) -> bool {
        self.uses.contains_key(&entity)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.uses.keys().copied()
    }

    /// Forgets a released entity. Recordings may still list it.
    pub(super) fn remove(&mut self, entity: EntityId) {
        self.uses.remove(&entity);
    }

    /// Replaces the last frame's entities. Entities that aren't `is_alive` are skipped, because
    /// nothing would clean up after them. Leaves the recordings that nothing refers to anymore
    /// in `spare`.
    pub(super) fn replace_frame(
        &mut self,
        frame: AccessRecording,
        is_alive: &impl Fn(EntityId) -> bool,
        spare: &mut Vec<AccessRecording>,
    ) -> TrackedEntityChanges {
        let mut changes = TrackedEntityChanges::default();
        // Add before removing, so that whatever both frames share isn't counted again.
        self.add(&frame, is_alive, &mut changes.added);
        let previous = std::mem::replace(&mut self.frame, frame);
        self.subtract(previous, &mut changes.removed, spare);
        changes
    }

    fn add(
        &mut self,
        recording: &AccessRecording,
        is_alive: &impl Fn(EntityId) -> bool,
        added: &mut Vec<EntityId>,
    ) {
        let mut state = recording.0.borrow_mut();
        state.uses += 1;
        if state.uses > 1 {
            return;
        }
        for &entity in &state.entities {
            if is_alive(entity) {
                let uses = self.uses.entry(entity).or_insert(0);
                *uses += 1;
                if *uses == 1 {
                    added.push(entity);
                }
            }
        }
        for recording in &state.recordings {
            self.add(recording, is_alive, added);
        }
    }

    fn subtract(
        &mut self,
        mut recording: AccessRecording,
        removed: &mut Vec<EntityId>,
        spare: &mut Vec<AccessRecording>,
    ) {
        {
            let mut state = recording.0.borrow_mut();
            state.uses = state.uses.saturating_sub(1);
            if state.uses > 0 {
                return;
            }
            for entity in &state.entities {
                if let Some(uses) = self.uses.get_mut(entity) {
                    *uses -= 1;
                    if *uses == 0 {
                        self.uses.remove(entity);
                        removed.push(*entity);
                    }
                }
            }
        }
        if let Some(state) = Rc::get_mut(&mut recording.0) {
            let state = state.get_mut();
            state.entities.clear();
            for recording in state.recordings.drain(..) {
                self.subtract(recording, removed, spare);
            }
            // Don't let a small recording hold on to the buffer of a large one.
            if !state.entities.spilled() && state.recordings.capacity() <= MAX_SPARE_RECORDINGS {
                spare.push(recording);
            }
        } else {
            // The view that made the recording may still draw it again.
            let count = recording.0.borrow().recordings.len();
            for index in 0..count {
                let child = recording.0.borrow().recordings[index].clone();
                self.subtract(child, removed, spare);
            }
        }
    }
}

/// The entities that a window started and stopped reading.
#[derive(Default)]
pub(super) struct TrackedEntityChanges {
    pub(super) added: Vec<EntityId>,
    pub(super) removed: Vec<EntityId>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u64) -> EntityId {
        EntityId::from(value)
    }

    fn recording_with(
        entities: impl IntoIterator<Item = EntityId>,
        children: impl IntoIterator<Item = AccessRecording>,
    ) -> AccessRecording {
        let recording = AccessRecording::default();
        let mut scope = AccessScope::default();
        scope.entities.extend(entities);
        scope.recordings.extend(children);
        recording.append(&mut scope);
        recording
    }

    #[test]
    fn shared_nested_recordings_track_enter_reuse_and_exit() {
        let child = recording_with([id(2), id(3)], []);
        let parent = recording_with([id(1)], [child.clone()]);
        let mut tracked = TrackedEntities::default();
        let mut spare = Vec::new();
        let alive = |_| true;

        let entered = tracked.replace_frame(parent.clone(), &alive, &mut spare);
        let mut added = entered.added;
        added.sort_by_key(|entity| entity.as_u64());
        assert_eq!(added, vec![id(1), id(2), id(3)]);
        assert!(entered.removed.is_empty());
        assert_eq!(spare.len(), 1);
        spare.clear();

        let reused = tracked.replace_frame(parent.clone(), &alive, &mut spare);
        assert!(reused.added.is_empty());
        assert!(reused.removed.is_empty());
        assert!(spare.is_empty());

        let exited = tracked.replace_frame(AccessRecording::default(), &alive, &mut spare);
        let mut removed = exited.removed;
        removed.sort_by_key(|entity| entity.as_u64());
        assert!(exited.added.is_empty());
        assert_eq!(removed, vec![id(1), id(2), id(3)]);
        assert!(spare.is_empty());
        assert!(!tracked.contains(id(1)));
        assert!(!tracked.contains(id(2)));
        assert!(!tracked.contains(id(3)));
        assert_eq!(parent.0.borrow().uses, 0);
        assert_eq!(child.0.borrow().uses, 0);
        assert_eq!(Rc::strong_count(&parent.0), 1);
        assert_eq!(Rc::strong_count(&child.0), 2);
    }

    #[test]
    fn duplicate_entities_across_parent_and_child_fire_once() {
        let child = recording_with([id(10), id(20)], []);
        let parent = recording_with([id(10)], [child.clone()]);
        let mut tracked = TrackedEntities::default();
        let mut spare = Vec::new();
        let alive = |_| true;

        let entered = tracked.replace_frame(parent.clone(), &alive, &mut spare);
        let mut added = entered.added;
        added.sort_by_key(|entity| entity.as_u64());
        assert_eq!(added, vec![id(10), id(20)]);
        assert!(entered.removed.is_empty());
        assert_eq!(tracked.uses[&id(10)], 2);
        assert_eq!(tracked.uses[&id(20)], 1);

        let moved = tracked.replace_frame(child.clone(), &alive, &mut spare);
        assert!(moved.added.is_empty());
        assert!(moved.removed.is_empty());
        assert_eq!(tracked.uses[&id(10)], 1);
        assert_eq!(tracked.uses[&id(20)], 1);

        let exited = tracked.replace_frame(AccessRecording::default(), &alive, &mut spare);
        let mut removed = exited.removed;
        removed.sort_by_key(|entity| entity.as_u64());
        assert!(exited.added.is_empty());
        assert_eq!(removed, vec![id(10), id(20)]);
        assert!(tracked.uses.is_empty());
    }

    #[test]
    fn dead_entities_are_skipped_on_add() {
        let frame = recording_with([id(1), id(2)], []);
        let mut tracked = TrackedEntities::default();
        let mut spare = Vec::new();

        let changes = tracked.replace_frame(frame, &|entity| entity != id(2), &mut spare);
        assert_eq!(changes.added, vec![id(1)]);
        assert!(changes.removed.is_empty());
        assert!(tracked.contains(id(1)));
        assert!(!tracked.contains(id(2)));
    }

    #[test]
    fn spare_pool_keeps_small_unique_recordings_and_drops_oversized_ones() {
        let mut tracked = TrackedEntities::default();
        let mut spare = Vec::new();
        let alive = |_| true;

        let small = recording_with([id(1), id(2)], []);
        tracked.replace_frame(small, &alive, &mut spare);
        spare.clear();
        tracked.replace_frame(AccessRecording::default(), &alive, &mut spare);
        assert_eq!(spare.len(), 1);
        spare.clear();

        let spilled = recording_with([id(1), id(2), id(3)], []);
        assert!(spilled.0.borrow().entities.spilled());
        tracked.replace_frame(spilled, &alive, &mut spare);
        spare.clear();
        tracked.replace_frame(AccessRecording::default(), &alive, &mut spare);
        assert!(spare.is_empty());

        let children: Vec<_> = (0..=MAX_SPARE_RECORDINGS)
            .map(|_| AccessRecording::default())
            .collect();
        let wide = recording_with([], children);
        assert!(wide.0.borrow().recordings.capacity() > MAX_SPARE_RECORDINGS);
        tracked.replace_frame(wide, &alive, &mut spare);
        spare.clear();
        tracked.replace_frame(AccessRecording::default(), &alive, &mut spare);
        assert_eq!(spare.len(), MAX_SPARE_RECORDINGS + 1);
        assert!(
            spare
                .iter()
                .all(|rec| rec.0.borrow().recordings.capacity() <= MAX_SPARE_RECORDINGS)
        );
    }
}
