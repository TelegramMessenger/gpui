use gpui_util::{
    collections::{FxHashMap, FxHashSet},
    post_inc,
};
use smallvec::SmallVec;
use std::{
    cell::{Cell, RefCell},
    hash::Hash,
    mem,
    rc::Rc,
};

const COMPACT_REMOVE_LIMIT: usize = 32;
const MIN_EMITTER_MAP_CAPACITY: usize = 64;

/// Stores subscriptions for a single emitter.
pub(crate) struct SingleSubscriberSet<Callback>(Rc<Registry<SubscriberList<Callback>>>);

/// Stores subscriptions for emitters.
pub(crate) struct SubscriberSet<EmitterKey, Callback>(
    Rc<Registry<FxHashMap<EmitterKey, SubscriberList<Callback>>, EmitterKey>>,
);

impl<EmitterKey, Callback> Clone for SubscriberSet<EmitterKey, Callback> {
    fn clone(&self) -> Self {
        SubscriberSet(self.0.clone())
    }
}

#[derive(Default)]
struct RetainScratch {
    dropped: FxHashSet<usize>,
    activated: FxHashSet<usize>,
}

#[derive(Default)]
struct RetainState {
    next_subscriber_id: usize,
    active_retains: usize,
    scratch: Option<Box<RetainScratch>>,
}

enum RetainEvent {
    None,
    Activated,
    Dropped,
}

impl RetainState {
    fn next_id(&mut self) -> usize {
        post_inc(&mut self.next_subscriber_id)
    }

    fn record_drop(&mut self, subscriber_id: usize, events: &Cell<usize>) {
        if self.active_retains > 0 {
            let scratch = self.scratch.get_or_insert_default();
            scratch.activated.remove(&subscriber_id);
            scratch.dropped.insert(subscriber_id);
            events.set(events.get().wrapping_add(1));
        }
    }

    fn record_activate(&mut self, subscriber_id: usize, events: &Cell<usize>) {
        if self.active_retains > 0 {
            let scratch = self.scratch.get_or_insert_default();
            if !scratch.dropped.contains(&subscriber_id) {
                scratch.activated.insert(subscriber_id);
                events.set(events.get().wrapping_add(1));
            }
        }
    }

    fn take_event(&mut self, subscriber_id: usize) -> RetainEvent {
        let Some(scratch) = self.scratch.as_mut() else {
            return RetainEvent::None;
        };
        if scratch.dropped.remove(&subscriber_id) {
            RetainEvent::Dropped
        } else if scratch.activated.remove(&subscriber_id) {
            RetainEvent::Activated
        } else {
            RetainEvent::None
        }
    }

    fn take_dropped(&mut self, subscriber_id: usize) -> bool {
        self.scratch
            .as_mut()
            .is_some_and(|scratch| scratch.dropped.remove(&subscriber_id))
    }

    fn finish_retain(&mut self) {
        self.active_retains -= 1;
        if self.active_retains == 0
            && let Some(scratch) = self.scratch.as_mut()
        {
            scratch.dropped.clear();
            scratch.activated.clear();
        }
    }
}

struct Registry<S, K = ()> {
    state: RefCell<RegistryState<S, K>>,
    retain_events: Cell<usize>,
}

struct RegistryState<S, K> {
    subscribers: S,
    retain: RetainState,
    removed_before: FxHashMap<K, usize>,
}

impl<K: Eq + Hash, Callback> RegistryState<FxHashMap<K, SubscriberList<Callback>>, K> {
    fn remove_emitter(&mut self, emitter: &K) -> Option<SubscriberList<Callback>> {
        let removed = self.subscribers.remove(emitter)?;
        let target = (2 * self.subscribers.len()).max(MIN_EMITTER_MAP_CAPACITY);
        if target <= self.subscribers.capacity() / 4 {
            self.subscribers.shrink_to(target);
        }
        Some(removed)
    }
}

impl<S, K: Eq + Hash> RegistryState<S, K> {
    fn record_remove(&mut self, emitter: &K, events: &Cell<usize>)
    where
        K: Clone,
    {
        if self.retain.active_retains > 0 {
            // All detached batches for this emitter predate the next subscription.
            self.removed_before
                .insert(emitter.clone(), self.retain.next_subscriber_id);
            events.set(events.get().wrapping_add(1));
        }
    }

    fn was_removed(&self, emitter: &K, id: usize) -> bool {
        self.removed_before
            .get(emitter)
            .is_some_and(|&end| id < end)
    }
}

struct ActiveBatch<S, K>(Rc<Registry<S, K>>);

impl<S, K> ActiveBatch<S, K> {
    fn take_event(&self, id: usize) -> RetainEvent {
        self.0.state.borrow_mut().retain.take_event(id)
    }
}

impl<S, K> Drop for ActiveBatch<S, K> {
    fn drop(&mut self) {
        let mut state = self.0.state.borrow_mut();
        state.retain.finish_retain();
        if state.retain.active_retains == 0 {
            state.removed_before.clear();
        }
    }
}

struct Subscriber<Callback> {
    active: bool,
    callback: Option<Callback>,
}

struct SubscriberList<Callback> {
    entries: SmallVec<[(usize, Subscriber<Callback>); 1]>,
    dead: usize,
}

impl<Callback> Default for SubscriberList<Callback> {
    fn default() -> Self {
        Self {
            entries: SmallVec::new(),
            dead: 0,
        }
    }
}

impl<Callback> SubscriberList<Callback> {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn push(&mut self, id: usize, active: bool, callback: Callback) {
        debug_assert!(self.entries.last().is_none_or(|(last_id, _)| *last_id < id));
        self.entries.push((
            id,
            Subscriber {
                active,
                callback: Some(callback),
            },
        ));
    }

    fn activate(&mut self, subscriber_id: usize) -> bool {
        let Ok(idx) = self
            .entries
            .binary_search_by_key(&subscriber_id, |(id, _)| *id)
        else {
            return false;
        };
        let subscriber = &mut self.entries[idx].1;
        if subscriber.callback.is_some() {
            subscriber.active = true;
        }
        true
    }

    fn remove_by_id(&mut self, subscriber_id: usize) -> Option<Callback> {
        let idx = self
            .entries
            .binary_search_by_key(&subscriber_id, |(id, _)| *id)
            .ok()?;
        let removed = if idx + 1 == self.entries.len() {
            self.entries
                .pop()
                .and_then(|(_, subscriber)| subscriber.callback)
        } else if self.entries.len() <= COMPACT_REMOVE_LIMIT {
            self.entries.remove(idx).1.callback
        } else {
            let callback = self.entries[idx].1.callback.take();
            if callback.is_some() {
                self.dead += 1;
            }
            callback
        };
        if self.dead > 0 && self.dead * 2 >= self.entries.len() {
            self.entries
                .retain(|(_, subscriber)| subscriber.callback.is_some());
            self.dead = 0;
        }
        removed
    }

    fn into_active<S, K>(
        self,
        registry: &Rc<Registry<S, K>>,
    ) -> impl Iterator<Item = Callback> + use<S, K, Callback> {
        registry.state.borrow_mut().retain.active_retains += 1;
        let batch = ActiveBatch(registry.clone());
        let events_before = registry.retain_events.get();
        self.entries
            .into_iter()
            .filter_map(move |(id, subscriber)| {
                let active = if batch.0.retain_events.get() == events_before {
                    subscriber.active
                } else {
                    match batch.take_event(id) {
                        RetainEvent::Dropped => false,
                        RetainEvent::Activated => true,
                        RetainEvent::None => subscriber.active,
                    }
                };
                if active { subscriber.callback } else { None }
            })
    }

    fn retain_in_place<S, K: Eq + Hash>(
        &mut self,
        registry: &Registry<S, K>,
        emitter: &K,
        events_before: usize,
        f: &mut impl FnMut(&mut Callback) -> bool,
    ) {
        let events = &registry.retain_events;
        self.dead = 0;
        self.entries.retain_mut(|(id, subscriber)| {
            if subscriber.callback.is_none() {
                return false;
            }
            if events.get() != events_before {
                let mut state = registry.state.borrow_mut();
                if state.was_removed(emitter, *id) {
                    return false;
                }
                match state.retain.take_event(*id) {
                    RetainEvent::Dropped => return false,
                    RetainEvent::Activated => subscriber.active = true,
                    RetainEvent::None => {}
                }
            }
            if !subscriber.active {
                return true;
            }
            let keep = f(subscriber.callback.as_mut().unwrap());
            if !keep {
                return false;
            }
            if events.get() != events_before && registry.state.borrow_mut().retain.take_dropped(*id)
            {
                return false;
            }
            true
        });
        // A later callback can remove the entire batch, including earlier survivors.
        if events.get() != events_before
            && let Some((id, _)) = self.entries.first()
            && registry.state.borrow().was_removed(emitter, *id)
        {
            self.entries.clear();
        }
    }

    /// Extract callbacks cancelled by later subscribers and apply deferred activations
    /// so cancelled callbacks can be dropped after restoring the batch and releasing the borrow.
    fn apply_retain_events(&mut self, retain: &mut RetainState) -> Vec<Callback> {
        let Some(scratch) = retain.scratch.as_mut() else {
            return Vec::new();
        };
        let mut cancelled = Vec::new();
        if !scratch.dropped.is_empty() {
            self.entries.retain_mut(|(id, subscriber)| {
                if scratch.dropped.remove(id) {
                    if let Some(callback) = subscriber.callback.take() {
                        cancelled.push(callback);
                    }
                    false
                } else {
                    true
                }
            });
        }
        if !scratch.activated.is_empty() {
            for (id, subscriber) in &mut self.entries {
                if scratch.activated.remove(id) {
                    subscriber.active = true;
                }
            }
        }
        cancelled
    }

    fn prepend_older(&mut self, mut older: Self) {
        if self.is_empty() {
            *self = older;
            return;
        }
        debug_assert!(older.entries.last().is_none_or(|(last_old, _)| {
            self.entries
                .first()
                .is_none_or(|(first_new, _)| *last_old < *first_new)
        }));
        older.entries.extend(self.entries.drain(..));
        older.dead += self.dead;
        *self = older;
    }
}

impl<EmitterKey, Callback> SubscriberSet<EmitterKey, Callback>
where
    EmitterKey: 'static + Eq + Hash + Clone,
    Callback: 'static,
{
    pub(crate) fn new() -> Self {
        Self(Rc::new(Registry {
            state: RefCell::new(RegistryState {
                subscribers: FxHashMap::default(),
                retain: RetainState::default(),
                removed_before: FxHashMap::default(),
            }),
            retain_events: Cell::new(0),
        }))
    }

    /// Inserts an immediately active subscription for the given emitter.
    pub(crate) fn insert(&self, emitter_key: EmitterKey, callback: Callback) -> Subscription {
        self.insert_with_state(emitter_key, callback, true).0
    }

    /// Inserts a pending subscription and returns its handle and activation function.
    ///
    /// Pending callbacks are skipped by `retain` and excluded from `remove` until activated.
    pub(crate) fn insert_pending(
        &self,
        emitter_key: EmitterKey,
        callback: Callback,
    ) -> (Subscription, impl FnOnce() + use<EmitterKey, Callback>) {
        let activate_key = emitter_key.clone();
        let (subscription, subscriber_id) = self.insert_with_state(emitter_key, callback, false);
        let this = Rc::downgrade(&self.0);

        (subscription, move || {
            let Some(this) = this.upgrade() else {
                return;
            };
            let mut lock = this.state.borrow_mut();
            if let Some(subscribers) = lock.subscribers.get_mut(&activate_key)
                && subscribers.activate(subscriber_id)
            {
                return;
            }
            lock.retain
                .record_activate(subscriber_id, &this.retain_events);
        })
    }

    fn insert_with_state(
        &self,
        emitter_key: EmitterKey,
        callback: Callback,
        active: bool,
    ) -> (Subscription, usize) {
        let mut lock = self.0.state.borrow_mut();
        let subscriber_id = lock.retain.next_id();
        lock.subscribers
            .entry(emitter_key.clone())
            .or_default()
            .push(subscriber_id, active, callback);
        let this = Rc::downgrade(&self.0);

        let subscription = Subscription {
            unsubscribe: Some(Box::new(move || {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let mut lock = this.state.borrow_mut();
                let removed = if let Some(subscribers) = lock.subscribers.get_mut(&emitter_key) {
                    let removed = subscribers.remove_by_id(subscriber_id);
                    if removed.is_some() && subscribers.is_empty() {
                        lock.remove_emitter(&emitter_key);
                    }
                    removed
                } else {
                    None
                };
                if removed.is_none() {
                    lock.retain.record_drop(subscriber_id, &this.retain_events);
                }
                drop(lock);
                drop(removed);
            })),
        };
        (subscription, subscriber_id)
    }

    pub(crate) fn remove(
        &self,
        emitter: &EmitterKey,
    ) -> impl IntoIterator<Item = Callback> + use<EmitterKey, Callback> {
        let subscribers = {
            let mut lock = self.0.state.borrow_mut();
            lock.record_remove(emitter, &self.0.retain_events);
            if lock.subscribers.is_empty() {
                None
            } else {
                lock.remove_emitter(emitter)
            }
        };
        subscribers
            .map(|list| list.into_active(&self.0))
            .into_iter()
            .flatten()
    }

    /// Call the given callback for each subscriber to the given emitter.
    /// If the callback returns false, the subscriber is removed.
    pub(crate) fn retain<F>(&self, emitter: &EmitterKey, mut f: F)
    where
        F: FnMut(&mut Callback) -> bool,
    {
        // Keep the slot in the map to avoid rehashing on restore.
        let (mut subscribers, events_before) = {
            let mut lock = self.0.state.borrow_mut();
            if lock.subscribers.is_empty() {
                return;
            }
            let Some(slot) = lock.subscribers.get_mut(emitter) else {
                return;
            };
            if slot.is_empty() {
                return;
            }
            let subscribers = mem::take(slot);
            lock.retain.active_retains += 1;
            (subscribers, self.0.retain_events.get())
        };
        let guard = ActiveBatch(self.0.clone());

        subscribers.retain_in_place(&self.0, emitter, events_before, &mut f);

        let _cancelled;
        {
            let mut lock = self.0.state.borrow_mut();
            _cancelled = if self.0.retain_events.get() != events_before {
                subscribers.apply_retain_events(&mut lock.retain)
            } else {
                Vec::new()
            };
            if subscribers.is_empty() {
                if lock
                    .subscribers
                    .get(emitter)
                    .is_some_and(SubscriberList::is_empty)
                {
                    lock.remove_emitter(emitter);
                }
            } else if let Some(slot) = lock.subscribers.get_mut(emitter) {
                slot.prepend_older(subscribers);
            } else {
                lock.subscribers.insert(emitter.clone(), subscribers);
            }
        }
        drop(guard);
    }
}

impl<Callback> Clone for SingleSubscriberSet<Callback> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<Callback: 'static> SingleSubscriberSet<Callback> {
    pub(crate) fn new() -> Self {
        Self(Rc::new(Registry {
            state: RefCell::new(RegistryState {
                subscribers: SubscriberList::default(),
                retain: RetainState::default(),
                removed_before: FxHashMap::default(),
            }),
            retain_events: Cell::new(0),
        }))
    }

    /// Inserts an immediately active subscription.
    pub(crate) fn insert(&self, callback: Callback) -> Subscription {
        self.insert_with_state(callback, true).0
    }

    /// Inserts a pending subscription and returns its handle and activation function.
    ///
    /// Pending callbacks are skipped by `retain` and excluded from `remove` until activated.
    pub(crate) fn insert_pending(
        &self,
        callback: Callback,
    ) -> (Subscription, impl FnOnce() + use<Callback>) {
        let (subscription, subscriber_id) = self.insert_with_state(callback, false);
        let this = Rc::downgrade(&self.0);

        (subscription, move || {
            let Some(this) = this.upgrade() else {
                return;
            };
            let mut lock = this.state.borrow_mut();
            if lock.subscribers.activate(subscriber_id) {
                return;
            }
            lock.retain
                .record_activate(subscriber_id, &this.retain_events);
        })
    }

    fn insert_with_state(&self, callback: Callback, active: bool) -> (Subscription, usize) {
        let mut lock = self.0.state.borrow_mut();
        let subscriber_id = lock.retain.next_id();
        lock.subscribers.push(subscriber_id, active, callback);
        let this = Rc::downgrade(&self.0);

        let subscription = Subscription {
            unsubscribe: Some(Box::new(move || {
                let Some(this) = this.upgrade() else {
                    return;
                };
                let mut lock = this.state.borrow_mut();
                let removed = lock.subscribers.remove_by_id(subscriber_id);
                if removed.is_none() {
                    lock.retain.record_drop(subscriber_id, &this.retain_events);
                }
                drop(lock);
                drop(removed);
            })),
        };
        (subscription, subscriber_id)
    }

    /// Removes all subscriptions and returns the active callbacks in registration order.
    pub(crate) fn remove(&self) -> impl IntoIterator<Item = Callback> + use<Callback> {
        let subscribers = {
            let mut lock = self.0.state.borrow_mut();
            lock.record_remove(&(), &self.0.retain_events);
            mem::take(&mut lock.subscribers)
        };
        subscribers.into_active(&self.0)
    }

    /// Invokes each active callback, removing subscriptions for which `f` returns false.
    pub(crate) fn retain(&self, mut f: impl FnMut(&mut Callback) -> bool) {
        let (mut subscribers, events_before) = {
            let mut lock = self.0.state.borrow_mut();
            if lock.subscribers.is_empty() {
                return;
            }
            lock.retain.active_retains += 1;
            (mem::take(&mut lock.subscribers), self.0.retain_events.get())
        };
        let guard = ActiveBatch(self.0.clone());

        subscribers.retain_in_place(&self.0, &(), events_before, &mut f);

        let _cancelled;
        {
            let mut lock = self.0.state.borrow_mut();
            _cancelled = if self.0.retain_events.get() != events_before {
                subscribers.apply_retain_events(&mut lock.retain)
            } else {
                Vec::new()
            };
            if !subscribers.is_empty() {
                lock.subscribers.prepend_older(subscribers);
            }
        }
        drop(guard);
    }
}

/// A handle to a subscription created by GPUI. When dropped, the subscription
/// is cancelled and the callback will no longer be invoked.
#[must_use]
pub struct Subscription {
    unsubscribe: Option<Box<dyn FnOnce() + 'static>>,
}

impl Subscription {
    /// Creates a new subscription with a callback that gets invoked when
    /// this subscription is dropped.
    pub fn new(unsubscribe: impl 'static + FnOnce()) -> Self {
        Self {
            unsubscribe: Some(Box::new(unsubscribe)),
        }
    }

    /// Detaches the subscription from this handle. The callback will
    /// continue to be invoked until the entities it has been
    /// subscribed to are dropped
    pub fn detach(mut self) {
        self.unsubscribe.take();
    }

    /// Joins two subscriptions into a single subscription. Detach will
    /// detach both interior subscriptions.
    pub fn join(mut subscription_a: Self, mut subscription_b: Self) -> Self {
        let a_unsubscribe = subscription_a.unsubscribe.take();
        let b_unsubscribe = subscription_b.unsubscribe.take();
        Self {
            unsubscribe: Some(Box::new(move || {
                if let Some(self_unsubscribe) = a_unsubscribe {
                    self_unsubscribe();
                }
                if let Some(other_unsubscribe) = b_unsubscribe {
                    other_unsubscribe();
                }
            })),
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(unsubscribe) = self.unsubscribe.take() {
            unsubscribe();
        }
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EmptyView, Global, TestApp, TestAppContext};

    #[test]
    fn emitter_map_releases_capacity_after_subscription_churn() {
        let set = SubscriberSet::new();
        let _first = set.insert(0, 'A');
        let (pending, activate) = set.insert_pending(0, 'B');
        let _last = set.insert(0, 'C');
        let mut visited = Vec::new();

        for removal in 0..3 {
            let subscriptions: Vec<_> = (1..=2048).map(|key| set.insert(key, 'X')).collect();
            let peak = set.0.state.borrow().subscribers.capacity();
            match removal {
                0 => drop(subscriptions),
                1 => {
                    for key in 1..=2048 {
                        assert!(set.remove(&key).into_iter().eq(['X']));
                    }
                }
                _ => {
                    for key in 1..=2048 {
                        set.retain(&key, |_| false);
                    }
                }
            }
            let state = set.0.state.borrow();
            assert_eq!(state.subscribers.len(), 1);
            assert!(
                state.subscribers.capacity() < peak / 4,
                "emitter map still has capacity {} after peaking at {peak}",
                state.subscribers.capacity()
            );
            drop(state);

            set.retain(&0, |value| {
                visited.push(*value);
                true
            });
        }

        activate();
        set.retain(&0, |value| {
            visited.push(*value);
            true
        });
        drop(pending);
        assert_eq!(visited, ['A', 'C', 'A', 'C', 'A', 'C', 'A', 'B', 'C']);
        assert!(set.remove(&0).into_iter().eq(['A', 'C']));
    }

    #[test]
    fn remove_skips_subscribers_dropped_by_an_earlier_callback() {
        let set = SubscriberSet::new();
        let _first = set.insert(1usize, 10);
        let mut second = Some(set.insert(1, 20));
        let mut visited = Vec::new();
        for value in set.remove(&1) {
            visited.push(value);
            drop(second.take());
        }
        assert_eq!(visited, [10]);
    }

    #[test]
    fn single_remove_skips_subscribers_dropped_by_an_earlier_callback() {
        let set = SingleSubscriberSet::new();
        let _first = set.insert(10);
        let mut second = Some(set.insert(20));
        let mut visited = Vec::new();
        for value in set.remove() {
            visited.push(value);
            drop(second.take());
        }
        assert_eq!(visited, [10]);
    }

    fn nested_subscription(
        insert: impl Fn(Box<dyn FnMut()>) -> Subscription,
    ) -> (Subscription, Rc<Cell<usize>>) {
        let calls = Rc::new(Cell::new(0));
        let first = insert(Box::new({
            let calls = calls.clone();
            move || calls.set(calls.get() + 1)
        }));
        let second = insert(Box::new(move || {
            let _keep_alive = &first;
        }));
        (second, calls)
    }

    #[test]
    fn remove_during_retain_stops_dispatch() {
        for replace in [false, true] {
            let set = SubscriberSet::new();
            set.insert(1, 'A').detach();
            set.insert(1, 'B').detach();
            let mut visited = Vec::new();
            set.retain(&1, |value| {
                visited.push(*value);
                if *value == 'A' {
                    drop(set.remove(&1));
                    if replace {
                        set.insert(1, 'C').detach();
                    }
                }
                true
            });
            assert_eq!(visited, ['A']);
            let remaining = set.remove(&1).into_iter().collect::<Vec<_>>();
            assert_eq!(remaining, replace.then_some('C').as_slice());
        }
    }

    #[test]
    fn remove_during_nested_retain_releases_captures() {
        let set = SubscriberSet::new();
        let (_second, capture) = nested_subscription(|callback| set.insert(1, callback));
        set.retain(&1, |callback| {
            callback();
            set.insert(1, Box::new(|| {})).detach();
            set.retain(&1, |_| {
                drop(set.remove(&1));
                true
            });
            true
        });
        assert_eq!(Rc::strong_count(&capture), 1);
        assert_eq!(set.remove(&1).into_iter().count(), 0);
    }

    #[test]
    fn single_remove_during_retain_stops_dispatch() {
        for replace in [false, true] {
            let set = SingleSubscriberSet::new();
            set.insert('A').detach();
            set.insert('B').detach();
            let mut visited = Vec::new();
            set.retain(|value| {
                visited.push(*value);
                if *value == 'A' {
                    drop(set.remove());
                    if replace {
                        set.insert('C').detach();
                    }
                }
                true
            });
            assert_eq!(visited, ['A']);
            let remaining = set.remove().into_iter().collect::<Vec<_>>();
            assert_eq!(remaining, replace.then_some('C').as_slice());
        }
    }

    #[test]
    fn single_remove_during_nested_retain_releases_captures() {
        let set = SingleSubscriberSet::new();
        let (_second, capture) = nested_subscription(|callback| set.insert(callback));
        set.retain(|callback| {
            callback();
            set.insert(Box::new(|| {})).detach();
            set.retain(|_| {
                drop(set.remove());
                true
            });
            true
        });
        assert_eq!(Rc::strong_count(&capture), 1);
        assert_eq!(set.remove().into_iter().count(), 0);
    }

    #[test]
    fn dropping_nested_subscription() {
        let set = SubscriberSet::new();
        let (second, capture) = nested_subscription(|callback| set.insert(1, callback));
        drop(second);
        assert_eq!(Rc::strong_count(&capture), 1);
    }

    #[test]
    fn dropping_single_nested_subscription() {
        let set = SingleSubscriberSet::new();
        let (second, capture) = nested_subscription(|callback| set.insert(callback));
        drop(second);
        assert_eq!(Rc::strong_count(&capture), 1);
    }

    #[test]
    fn dropping_single_subscriber_set_releases_nested_subscriptions() {
        let set = SingleSubscriberSet::new();
        let (second, capture) = nested_subscription(|callback| set.insert(callback));
        second.detach();
        drop(set);
        assert_eq!(Rc::strong_count(&capture), 1);
    }

    #[gpui::test]
    fn closing_window_releases_observer_before_subscription_drops(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| EmptyView);
        let calls = Rc::new(Cell::new(0));
        let subscription = window
            .update(cx, |_, window, cx| {
                let calls = calls.clone();
                cx.observe_window_bounds(window, move |_, _, _| calls.set(calls.get() + 1))
            })
            .expect("window is open");
        assert_eq!(Rc::strong_count(&calls), 2);

        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("window is open");
        cx.run_until_parked();
        assert_eq!(Rc::strong_count(&calls), 1);
        drop(subscription);
    }

    #[test]
    fn backward_cancellation_releases_nested_subscription() {
        let set = SubscriberSet::new();
        let (second, capture) = nested_subscription(|callback| set.insert(1, callback));
        let mut second = Some(second);
        set.insert(1, Box::new(move || drop(second.take())))
            .detach();
        set.retain(&1, |callback| {
            callback();
            true
        });
        assert_eq!(capture.get(), 1);
        assert_eq!(Rc::strong_count(&capture), 1);
    }

    #[test]
    fn single_backward_cancellation_releases_nested_subscription() {
        let set = SingleSubscriberSet::new();
        let (second, capture) = nested_subscription(|callback| set.insert(callback));
        let mut second = Some(second);
        set.insert(Box::new(move || drop(second.take()))).detach();
        set.retain(|callback| {
            callback();
            true
        });
        assert_eq!(capture.get(), 1);
        assert_eq!(Rc::strong_count(&capture), 1);
    }

    #[test]
    fn test_immediate_and_pending_insertions() {
        let subscribers = SubscriberSet::new();
        let first = subscribers.insert(1usize, 10);
        let (second, activate_second) = subscribers.insert_pending(1, 20);
        let mut visited = Vec::new();
        subscribers.retain(&1, |callback| {
            visited.push(*callback);
            subscribers.insert(1, 30).detach();
            true
        });
        assert_eq!(visited, [10]);
        activate_second();
        assert_eq!(
            subscribers.remove(&1).into_iter().collect::<Vec<_>>(),
            [10, 20, 30]
        );
        drop(first);
        drop(second);

        let (pending, _activate) = subscribers.insert_pending(1, 40);
        assert_eq!(subscribers.remove(&1).into_iter().count(), 0);
        drop(pending);
    }

    #[test]
    fn test_single_immediate_and_pending_insertions() {
        let subscribers = SingleSubscriberSet::new();
        let first = subscribers.insert(10);
        let (second, activate_second) = subscribers.insert_pending(20);
        let mut visited = Vec::new();
        subscribers.retain(|callback| {
            visited.push(*callback);
            subscribers.insert(30).detach();
            true
        });
        assert_eq!(visited, [10]);
        activate_second();
        assert_eq!(
            subscribers.remove().into_iter().collect::<Vec<_>>(),
            [10, 20, 30]
        );
        drop(first);
        drop(second);

        let (pending, _activate) = subscribers.insert_pending(40);
        assert_eq!(subscribers.remove().into_iter().count(), 0);
        drop(pending);
    }

    #[test]
    fn test_activation_after_drop_during_retain() {
        let subscribers = SubscriberSet::new();
        let (first, activate_first) = subscribers.insert_pending(1usize, 10);
        let (second, activate_second) = subscribers.insert_pending(1, 20);
        subscribers.retain(&1, |_| panic!("pending subscriber invoked"));
        activate_first();
        let mut second = Some((second, activate_second));
        let mut visited = Vec::new();

        subscribers.retain(&1, |callback| {
            visited.push(*callback);
            let (subscription, activate) = second.take().expect("only the first callback runs");
            drop(subscription);
            activate();
            true
        });

        assert_eq!(visited, [10]);
        assert_eq!(subscribers.remove(&1).into_iter().collect::<Vec<_>>(), [10]);
        drop(first);
    }

    #[test]
    fn test_single_activation_after_drop_during_retain() {
        let subscribers = SingleSubscriberSet::new();
        let (first, activate_first) = subscribers.insert_pending(10);
        let (second, activate_second) = subscribers.insert_pending(20);
        subscribers.retain(|_| panic!("pending subscriber invoked"));
        activate_first();
        let mut second = Some((second, activate_second));
        let mut visited = Vec::new();

        subscribers.retain(|callback| {
            visited.push(*callback);
            let (subscription, activate) = second.take().expect("only the first callback runs");
            drop(subscription);
            activate();
            true
        });

        assert_eq!(visited, [10]);
        assert_eq!(subscribers.remove().into_iter().collect::<Vec<_>>(), [10]);
        drop(first);
    }

    #[test]
    fn test_unsubscribe_during_callback_with_insert() {
        struct TestGlobal;
        impl Global for TestGlobal {}

        let mut app = TestApp::new();
        app.set_global(TestGlobal);

        let observer_a_count = Rc::new(Cell::new(0usize));
        let observer_b_count = Rc::new(Cell::new(0usize));

        let sub_a: Rc<RefCell<Option<Subscription>>> = Default::default();
        let sub_b: Rc<RefCell<Option<Subscription>>> = Default::default();

        // Observer A fires first (lower subscriber_id). It drops itself and
        // inserts a new observer for the same global.
        *sub_a.borrow_mut() = Some(app.update({
            let count = observer_a_count.clone();
            let sub_a = sub_a.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |cx| {
                    count.set(count.get() + 1);
                    sub_a.borrow_mut().take();
                    cx.observe_global::<TestGlobal>(|_| {}).detach();
                })
            }
        }));

        // Observer B fires second. It just drops itself.
        *sub_b.borrow_mut() = Some(app.update({
            let count = observer_b_count.clone();
            let sub_b = sub_b.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |_cx| {
                    count.set(count.get() + 1);
                    sub_b.borrow_mut().take();
                })
            }
        }));

        // Both fire once.
        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(observer_a_count.get(), 1);
        assert_eq!(observer_b_count.get(), 1);

        // Neither should fire again — both dropped their subscriptions.
        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(observer_a_count.get(), 1);
        assert_eq!(observer_b_count.get(), 1, "orphaned subscriber fired again");
    }

    #[test]
    fn test_callback_dropped_by_earlier_callback_does_not_fire() {
        struct TestGlobal;
        impl Global for TestGlobal {}

        let mut app = TestApp::new();
        app.set_global(TestGlobal);

        let observer_b_count = Rc::new(Cell::new(0usize));
        let sub_b: Rc<RefCell<Option<Subscription>>> = Default::default();

        // Observer A fires first and drops B's subscription.
        app.update({
            let sub_b = sub_b.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |_cx| {
                    sub_b.borrow_mut().take();
                })
                .detach();
            }
        });

        // Observer B fires second — but A already dropped it.
        *sub_b.borrow_mut() = Some(app.update({
            let count = observer_b_count.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |_cx| {
                    count.set(count.get() + 1);
                })
            }
        }));

        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(
            observer_b_count.get(),
            0,
            "B should not fire — A dropped its subscription"
        );
    }

    #[test]
    fn test_self_drop_during_callback() {
        struct TestGlobal;
        impl Global for TestGlobal {}

        let mut app = TestApp::new();
        app.set_global(TestGlobal);

        let count = Rc::new(Cell::new(0usize));
        let sub: Rc<RefCell<Option<Subscription>>> = Default::default();

        *sub.borrow_mut() = Some(app.update({
            let count = count.clone();
            let sub = sub.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |_cx| {
                    count.set(count.get() + 1);
                    sub.borrow_mut().take();
                })
            }
        }));

        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(count.get(), 1);

        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(count.get(), 1, "should not fire after self-drop");
    }

    #[test]
    fn remove_global_keeps_observers_silent_until_the_next_update() {
        struct Setting(usize);
        impl Global for Setting {}

        let mut app = TestApp::new();
        app.set_global(Setting(1));
        let values = Rc::new(RefCell::new(Vec::new()));
        let _subscription = app.update(|cx| {
            let values = values.clone();
            cx.observe_global::<Setting>(move |cx| {
                values.borrow_mut().push(cx.global::<Setting>().0);
            })
        });

        assert_eq!(app.update(|cx| cx.remove_global::<Setting>()).0, 1);
        assert!(values.borrow().is_empty());

        app.update(|cx| {
            cx.set_global(Setting(2));
            cx.remove_global::<Setting>();
        });
        assert!(values.borrow().is_empty());

        app.set_global(Setting(3));
        assert_eq!(*values.borrow(), [3]);
    }

    #[test]
    fn remove_global_during_notification_preserves_later_observers() {
        struct Setting(bool);
        impl Global for Setting {}

        let mut app = TestApp::new();
        let _first = app.update(|cx| {
            cx.observe_global::<Setting>(|cx| {
                if !cx.global::<Setting>().0 {
                    cx.remove_global::<Setting>();
                }
            })
        });
        let calls = Rc::new(Cell::new(0));
        let _second = app.update(|cx| {
            let calls = calls.clone();
            cx.observe_global::<Setting>(move |_| calls.set(calls.get() + 1))
        });

        app.set_global(Setting(false));
        assert_eq!(calls.get(), 0);
        app.set_global(Setting(true));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn test_subscription_drop() {
        struct TestGlobal;
        impl Global for TestGlobal {}

        let mut app = TestApp::new();
        app.set_global(TestGlobal);

        let count = Rc::new(Cell::new(0usize));

        let subscription = app.update({
            let count = count.clone();
            move |cx| {
                cx.observe_global::<TestGlobal>(move |_cx| {
                    count.set(count.get() + 1);
                })
            }
        });

        drop(subscription);

        app.update(|cx| cx.set_global(TestGlobal));
        assert_eq!(count.get(), 0, "should not fire after drop");
    }

    #[test]
    fn large_subscriber_set_fifo_drop_compacts_and_preserves_order() {
        let subscribers = SubscriberSet::new();
        let captures: Vec<Rc<()>> = (0..128).map(|_| Rc::new(())).collect();
        let mut subscriptions = Vec::with_capacity(128);
        for (index, capture) in captures.iter().enumerate() {
            let capture = capture.clone();
            subscriptions.push(subscribers.insert(
                1usize,
                (
                    index,
                    Box::new(move || {
                        let _keep_alive = &capture;
                    }) as Box<dyn FnMut()>,
                ),
            ));
        }

        // Drop the first 96 subscriptions in FIFO order to cross the compaction threshold.
        for (index, subscription) in subscriptions.drain(..96).enumerate() {
            drop(subscription);
            assert_eq!(
                Rc::strong_count(&captures[index]),
                1,
                "callback capture {index} should drop immediately on unsubscribe"
            );
        }

        let mut visited = Vec::new();
        subscribers.retain(&1, |(index, callback)| {
            callback();
            visited.push(*index);
            true
        });
        assert_eq!(visited, (96..128).collect::<Vec<_>>());

        // Drop the rest and verify the emitter entry is cleaned up.
        drop(subscriptions);
        assert!(subscribers.0.state.borrow().subscribers.is_empty());
    }

    #[test]
    fn tombstoned_pending_subscriber_does_not_reactivate() {
        let subscribers = SubscriberSet::new();
        let mut subscriptions = Vec::new();
        let mut activates = Vec::new();
        for index in 0..64usize {
            let (subscription, activate) = subscribers.insert_pending(1usize, index);
            subscriptions.push(subscription);
            activates.push(activate);
        }

        // Drop the first entry (creates a tombstone because len > COMPACT_REMOVE_LIMIT),
        // then run its activation closure and activate the remaining entries.
        drop(subscriptions.remove(0));
        (activates.remove(0))();
        for activate in activates {
            activate();
        }

        let mut visited = Vec::new();
        subscribers.retain(&1, |index| {
            visited.push(*index);
            true
        });
        assert_eq!(visited, (1..64).collect::<Vec<_>>());
        drop(subscriptions);
    }

    #[test]
    fn pending_activation_during_retain_in_both_directions() {
        let subscribers = SubscriberSet::new();
        let (early_sub, activate_early) = subscribers.insert_pending(1usize, 10);
        let middle_sub = subscribers.insert(1, 20);
        let (late_sub, activate_late) = subscribers.insert_pending(1, 30);

        let mut activate_early = Some(activate_early);
        let mut activate_late = Some(activate_late);
        let mut first_pass = Vec::new();
        subscribers.retain(&1, |value| {
            first_pass.push(*value);
            if *value == 20 {
                (activate_early.take().unwrap())();
                (activate_late.take().unwrap())();
            }
            true
        });
        // `late` was activated before it was visited in this pass; `early` was already skipped.
        assert_eq!(first_pass, [20, 30]);

        let mut second_pass = Vec::new();
        subscribers.retain(&1, |value| {
            second_pass.push(*value);
            true
        });
        assert_eq!(second_pass, [10, 20, 30]);
        drop((early_sub, middle_sub, late_sub));
    }

    #[test]
    fn reentrant_retain_with_cross_batch_backward_cancellation() {
        let subscribers = SubscriberSet::new();
        let capture = Rc::new(());
        let first_sub = Rc::new(RefCell::new(Some(subscribers.insert(
            1usize,
            Box::new({
                let capture = capture.clone();
                move |visited: &mut Vec<usize>| {
                    let _keep_alive = &capture;
                    visited.push(1);
                }
            }) as Box<dyn FnMut(&mut Vec<usize>)>,
        ))));

        let subscribers_clone = subscribers.clone();
        let mut triggered_nested = false;
        let second_sub = subscribers.insert(
            1usize,
            Box::new(move |visited: &mut Vec<usize>| {
                visited.push(2);
                if !triggered_nested {
                    triggered_nested = true;
                    let first_sub_inner = first_sub.clone();
                    subscribers_clone
                        .insert(
                            1,
                            Box::new(move |visited: &mut Vec<usize>| {
                                visited.push(3);
                                first_sub_inner.borrow_mut().take();
                            }),
                        )
                        .detach();
                    subscribers_clone.retain(&1, |cb| {
                        cb(visited);
                        true
                    });
                }
            }),
        );

        let mut visited = Vec::new();
        subscribers.retain(&1, |cb| {
            cb(&mut visited);
            true
        });
        assert_eq!(visited, [1, 2, 3]);
        assert_eq!(Rc::strong_count(&capture), 1);

        visited.clear();
        subscribers.retain(&1, |cb| {
            cb(&mut visited);
            true
        });
        assert_eq!(visited, [2, 3]);
        drop(second_sub);
    }

    #[test]
    fn retain_recovers_after_callback_panic() {
        let subscribers = SingleSubscriberSet::new();
        let _first = subscribers.insert(1usize);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            subscribers.retain(|_| panic!("boom"));
        }));
        assert!(result.is_err());
        assert_eq!(subscribers.0.state.borrow().retain.active_retains, 0);

        let second = subscribers.insert(2usize);
        let mut visited = Vec::new();
        subscribers.retain(|value| {
            visited.push(*value);
            true
        });
        assert_eq!(visited, [2]);
        drop(second);
    }
}
