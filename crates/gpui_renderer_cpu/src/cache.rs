use std::rc::Rc;

/// Remembers values that take a while to compute. A new one replaces the one before it in the
/// slot that its key hashes to, so there are never more than `SLOTS`.
pub(crate) struct Cache<T, const KEY: usize, const SLOTS: usize> {
    slots: Box<[Option<(Key<KEY>, Rc<T>)>]>,
}

/// The bits of all numbers that a value depends on.
pub(crate) type Key<const KEY: usize> = [u32; KEY];

impl<T, const KEY: usize, const SLOTS: usize> Default for Cache<T, KEY, SLOTS> {
    fn default() -> Self {
        Self {
            slots: std::iter::repeat_with(|| None).take(SLOTS).collect(),
        }
    }
}

impl<T, const KEY: usize, const SLOTS: usize> Cache<T, KEY, SLOTS> {
    pub(crate) fn get(&mut self, key: Key<KEY>, compute: impl FnOnce() -> T) -> Rc<T> {
        let hash = key.iter().fold(0, |hash: u32, bits| {
            (hash.rotate_left(5) ^ bits).wrapping_mul(0x9e37_79b9)
        });
        let sets = (SLOTS / 2).max(1);
        let base = ((hash >> 16) as usize % sets) * 2;
        if let Some((slot_key, value)) = &self.slots[base]
            && *slot_key == key
        {
            return value.clone();
        }
        if base + 1 < SLOTS
            && let Some((slot_key, value)) = &self.slots[base + 1]
            && *slot_key == key
        {
            let value = value.clone();
            self.slots.swap(base, base + 1);
            return value;
        }
        let value = Rc::new(compute());
        if base + 1 < SLOTS {
            self.slots[base + 1] = self.slots[base].take();
        }
        self.slots[base] = Some((key, value.clone()));
        value
    }
}
