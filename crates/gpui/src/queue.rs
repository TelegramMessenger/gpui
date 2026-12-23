//! Provides a thread-safe queue with weighted random selection between priorities.
//!
//! Items within each priority are received in FIFO order. Receivers can be cloned
//! to share work, and queued items remain available after the sender is dropped.

use std::{
    collections::VecDeque,
    fmt,
    iter::FusedIterator,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError, atomic::AtomicUsize},
};

use rand::{Rng, SeedableRng, rngs::SmallRng};

use crate::Priority;

struct PriorityQueues<T> {
    high_priority: VecDeque<T>,
    medium_priority: VecDeque<T>,
    low_priority: VecDeque<T>,
    waiters: usize,
    pending_wakes: usize,
}

impl<T> PriorityQueues<T> {
    fn is_empty(&self) -> bool {
        self.high_priority.is_empty()
            && self.medium_priority.is_empty()
            && self.low_priority.is_empty()
    }
}

struct PriorityQueueState<T> {
    // std's Wasm atomic backend unlocks and notifies without acquiring another
    // lock. parking_lot can park during those operations, even after try_lock.
    queues: Mutex<PriorityQueues<T>>,
    condvar: Condvar,
    receiver_count: AtomicUsize,
    sender_count: AtomicUsize,
}

impl<T> PriorityQueueState<T> {
    fn send(&self, priority: Priority, item: T) -> Result<(), SendError<T>> {
        let queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        self.push(queues, priority, item)
    }

    fn spin_send(&self, priority: Priority, item: T) -> Result<(), SendError<T>> {
        let queues = loop {
            match self.queues.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        };
        self.push(queues, priority, item)
    }

    fn push(
        &self,
        mut queues: MutexGuard<'_, PriorityQueues<T>>,
        priority: Priority,
        item: T,
    ) -> Result<(), SendError<T>> {
        if self
            .receiver_count
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        {
            return Err(SendError(item));
        }

        match priority {
            #[allow(deprecated)]
            Priority::RealtimeAudio => {
                drop(queues);
                unreachable!(
                    "Realtime audio priority runs on a dedicated thread and is never queued"
                )
            }
            Priority::High => queues.high_priority.push_back(item),
            Priority::Medium => queues.medium_priority.push_back(item),
            Priority::Low => queues.low_priority.push_back(item),
        };
        let should_notify = queues.waiters > queues.pending_wakes;
        if should_notify {
            queues.pending_wakes += 1;
        }
        drop(queues);
        if should_notify {
            self.condvar.notify_one();
        }
        Ok(())
    }

    fn recv<'a>(&'a self) -> Result<MutexGuard<'a, PriorityQueues<T>>, RecvError> {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);

        // Re-checked after every wake: dropping the last sender wakes waiting receivers
        // so they can end instead of blocking forever on a queue nothing can fill.
        while queues.is_empty() {
            if self.sender_count.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return Err(crate::queue::RecvError);
            }
            queues.waiters += 1;
            queues = self
                .condvar
                .wait(queues)
                .unwrap_or_else(PoisonError::into_inner);
            queues.waiters -= 1;
            queues.pending_wakes = queues.pending_wakes.saturating_sub(1);
        }

        Ok(queues)
    }

    #[inline(always)]
    fn try_pop_locked(
        &self,
        rand: &mut SmallRng,
        mut queues: MutexGuard<'_, PriorityQueues<T>>,
    ) -> Result<Option<T>, RecvError> {
        let item = PriorityQueueReceiver::pop_from_queues(rand, &mut queues);
        if item.is_none() && self.sender_count.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return Err(crate::queue::RecvError);
        }
        Ok(item)
    }
}

#[derive(Clone, Copy)]
enum Wait {
    Blocking,
    NonBlocking,
}

#[doc(hidden)]
pub struct PriorityQueueSender<T> {
    state: Arc<PriorityQueueState<T>>,
}

impl<T> PriorityQueueSender<T> {
    fn new(state: Arc<PriorityQueueState<T>>) -> Self {
        Self { state }
    }

    /// Enqueues an item at the given priority, waiting for the queue lock if necessary.
    ///
    /// # Errors
    ///
    /// Returns the item in a [`SendError<T>`] if all receivers have been dropped.
    ///
    /// # Panics
    ///
    /// Panics if `priority` is [`Priority::RealtimeAudio`] and a receiver still exists.
    pub fn send(&self, priority: Priority, item: T) -> Result<(), SendError<T>> {
        self.state.send(priority, item)?;
        Ok(())
    }

    /// Enqueues an item at the given priority, spinning until the queue lock is acquired.
    ///
    /// # Errors
    ///
    /// Returns the item in a [`SendError<T>`] if all receivers have been dropped.
    ///
    /// # Panics
    ///
    /// Panics if `priority` is [`Priority::RealtimeAudio`] and a receiver still exists.
    pub fn spin_send(&self, priority: Priority, item: T) -> Result<(), SendError<T>> {
        self.state.spin_send(priority, item)?;
        Ok(())
    }
}

impl<T> Drop for PriorityQueueSender<T> {
    fn drop(&mut self) {
        let previous = self
            .state
            .sender_count
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        if previous == 1 {
            // A receiver checks the sender count and starts waiting under the queue lock,
            // atomically. Acquiring that lock once means any receiver that saw a live sender
            // has already incremented `waiters`, so skipping `notify_all` when `waiters == 0`
            // cannot miss a blocking receiver.
            let mut queues = self
                .state
                .queues
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let should_notify = queues.waiters > 0;
            queues.pending_wakes = queues.waiters;
            drop(queues);
            if should_notify {
                self.state.condvar.notify_all();
            }
        }
    }
}

#[doc(hidden)]
pub struct PriorityQueueReceiver<T> {
    state: Arc<PriorityQueueState<T>>,
    rand: SmallRng,
    disconnected: bool,
}

impl<T> Clone for PriorityQueueReceiver<T> {
    fn clone(&self) -> Self {
        self.state
            .receiver_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self {
            state: Arc::clone(&self.state),
            rand: SmallRng::seed_from_u64(0),
            disconnected: self.disconnected,
        }
    }
}

#[doc(hidden)]
pub struct SendError<T>(pub T);

impl<T: fmt::Debug> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SendError").field(&self.0).finish()
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub struct RecvError;

#[allow(dead_code)]
impl<T> PriorityQueueReceiver<T> {
    /// Creates an empty priority queue and returns its sender and receiver.
    ///
    /// # Examples
    ///
    /// ```
    /// use gpui::{Priority, queue::PriorityQueueReceiver};
    ///
    /// let (sender, mut receiver) = PriorityQueueReceiver::new();
    /// sender.send(Priority::Medium, 42).unwrap();
    /// assert_eq!(receiver.pop().unwrap(), 42);
    /// ```
    pub fn new() -> (PriorityQueueSender<T>, Self) {
        let state = PriorityQueueState {
            queues: Mutex::new(PriorityQueues {
                high_priority: VecDeque::new(),
                medium_priority: VecDeque::new(),
                low_priority: VecDeque::new(),
                waiters: 0,
                pending_wakes: 0,
            }),
            condvar: Condvar::new(),
            receiver_count: AtomicUsize::new(1),
            sender_count: AtomicUsize::new(1),
        };
        let state = Arc::new(state);

        let sender = PriorityQueueSender::new(Arc::clone(&state));

        let receiver = PriorityQueueReceiver {
            state,
            rand: SmallRng::seed_from_u64(0),
            disconnected: false,
        };

        (sender, receiver)
    }

    /// Returns whether the queue currently contains no elements.
    pub fn is_empty(&self) -> bool {
        self.state
            .queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Returns the number of queued elements across all priorities.
    pub(crate) fn len(&self) -> usize {
        let queues = self
            .state
            .queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        queues.high_priority.len() + queues.medium_priority.len() + queues.low_priority.len()
    }

    /// Tries to pop one element from the priority queue without blocking.
    ///
    /// This will early return if there are no elements in the queue.
    ///
    /// This method is best suited if you only intend to pop one element, for better performance
    /// on large queues see [`Self::try_iter`]
    ///
    /// # Errors
    ///
    /// If the sender was dropped
    pub fn try_pop(&mut self) -> Result<Option<T>, RecvError> {
        self.pop_inner(Wait::NonBlocking)
    }

    /// Pops an item if available, spinning until the queue lock is acquired.
    ///
    /// Returns `Ok(None)` if the queue is empty and the sender still exists.
    /// Does not wait for new items to arrive.
    ///
    /// # Errors
    ///
    /// Returns [`RecvError`] if the queue is empty and the sender has been dropped.
    pub fn spin_try_pop(&mut self) -> Result<Option<T>, RecvError> {
        let queues = loop {
            match self.state.queues.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        };
        self.state.try_pop_locked(&mut self.rand, queues)
    }

    /// Pops an element from the priority queue blocking if necessary.
    ///
    /// This method is best suited if you only intend to pop one element, for better performance
    /// on large queues see [`Self::iter`].
    ///
    /// # Errors
    ///
    /// If the sender was dropped
    pub fn pop(&mut self) -> Result<T, RecvError> {
        self.pop_inner(Wait::Blocking).map(|e| e.unwrap())
    }

    /// Returns an iterator over the elements of the queue
    /// this iterator will end when all elements have been consumed and will not wait for new ones.
    pub fn try_iter(self) -> TryIter<T> {
        TryIter {
            receiver: self,
            ended: false,
        }
    }

    /// Returns an iterator over the elements of the queue
    /// this iterator will wait for new elements if the queue is empty.
    pub fn iter(self) -> Iter<T> {
        Iter(self)
    }

    #[inline(always)]
    fn pop_from_queues(rand: &mut SmallRng, queues: &mut PriorityQueues<T>) -> Option<T> {
        use Priority as P;

        if queues.high_priority.is_empty() {
            if queues.low_priority.is_empty() {
                return queues.medium_priority.pop_front();
            }
            if queues.medium_priority.is_empty() {
                return queues.low_priority.pop_front();
            }
        } else if queues.medium_priority.is_empty() && queues.low_priority.is_empty() {
            return queues.high_priority.pop_front();
        }

        let high = P::High.weight() * !queues.high_priority.is_empty() as u32;
        let medium = P::Medium.weight() * !queues.medium_priority.is_empty() as u32;
        let low = P::Low.weight() * !queues.low_priority.is_empty() as u32;
        let mut ticket = rand.random_range(0..high + medium + low);

        if ticket < high {
            return queues.high_priority.pop_front();
        }
        ticket -= high;

        if ticket < medium {
            return queues.medium_priority.pop_front();
        }

        queues.low_priority.pop_front()
    }

    #[inline(always)]
    fn pop_inner(&mut self, wait: Wait) -> Result<Option<T>, RecvError> {
        match wait {
            Wait::NonBlocking => {
                let queues = self
                    .state
                    .queues
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.state.try_pop_locked(&mut self.rand, queues)
            }
            Wait::Blocking => {
                let mut queues = self.state.recv()?;
                Ok(Self::pop_from_queues(&mut self.rand, &mut queues))
            }
        }
    }
}

impl<T> Drop for PriorityQueueReceiver<T> {
    fn drop(&mut self) {
        let previous = self
            .state
            .receiver_count
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        if previous == 1 {
            let mut queues = self
                .state
                .queues
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let pending = (
                std::mem::take(&mut queues.high_priority),
                std::mem::take(&mut queues.medium_priority),
                std::mem::take(&mut queues.low_priority),
            );
            // Dropping an item can send to this same queue.
            drop(queues);
            drop(pending);
        }
    }
}

#[doc(hidden)]
pub struct Iter<T>(PriorityQueueReceiver<T>);
impl<T> Iterator for Iter<T> {
    type Item = T;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.pop().ok()
    }
}
impl<T> FusedIterator for Iter<T> {}

#[doc(hidden)]
pub struct TryIter<T> {
    receiver: PriorityQueueReceiver<T>,
    ended: bool,
}
impl<T> Iterator for TryIter<T> {
    type Item = Result<T, RecvError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }

        let res = self.receiver.try_pop();
        self.ended = !matches!(res, Ok(Some(_)));

        res.transpose()
    }
}
impl<T> FusedIterator for TryIter<T> {}

#[cfg(test)]
mod tests {
    use gpui_util::collections::FxHashSet;

    use super::*;

    #[test]
    fn last_receiver_releases_queued_items() {
        let (sender, receiver) = PriorityQueueReceiver::new();
        let items = [Priority::High, Priority::Medium, Priority::Low].map(|priority| {
            let item = Arc::new(());
            sender.send(priority, item.clone()).unwrap();
            item
        });
        let last = receiver.clone();
        drop(receiver);
        assert_eq!(last.len(), 3);
        drop(last);
        for item in items {
            assert_eq!(Arc::strong_count(&item), 1);
            let SendError(returned) = sender.send(Priority::High, item.clone()).unwrap_err();
            assert!(Arc::ptr_eq(&returned, &item));
            let SendError(returned) = sender.spin_send(Priority::Low, returned).unwrap_err();
            assert!(Arc::ptr_eq(&returned, &item));
        }
        assert!(sender.state.queues.lock().unwrap().is_empty());

        struct Reenter(Arc<PriorityQueueSender<Option<Reenter>>>);

        impl Drop for Reenter {
            fn drop(&mut self) {
                assert!(self.0.state.queues.try_lock().is_ok());
                assert!(self.0.send(Priority::High, None).is_err());
                assert!(self.0.spin_send(Priority::Low, None).is_err());
            }
        }

        let (sender, receiver) = PriorityQueueReceiver::new();
        let sender = Arc::new(sender);
        let item = Reenter(sender.clone());
        assert!(sender.send(Priority::Medium, Some(item)).is_ok());
        drop(receiver);
        assert_eq!(Arc::strong_count(&sender), 1);
    }

    #[test]
    fn drained_try_iter_leaves_later_items_for_other_receivers() {
        let (sender, mut receiver) = PriorityQueueReceiver::new();
        let mut drained = receiver.clone().try_iter();
        assert!(drained.next().is_none());

        sender.send(Priority::Medium, 7).expect("receiver is live");
        assert!(drained.next().is_none());
        assert_eq!(receiver.try_pop().expect("sender is live"), Some(7));

        drop(sender);
        let mut disconnected = receiver.try_iter();
        assert!(matches!(disconnected.next(), Some(Err(RecvError))));
        assert!(disconnected.next().is_none());
    }

    #[test]
    fn blocked_receivers_end_when_the_sender_drops() {
        let (sender, receiver) = PriorityQueueReceiver::<u32>::new();
        let (item_sender, item_receiver) = std::sync::mpsc::channel();
        let (done_sender, done_receiver) = std::sync::mpsc::channel();
        let workers = (0..2)
            .map(|_| {
                let receiver = receiver.clone();
                let item_sender = item_sender.clone();
                let done_sender = done_sender.clone();
                std::thread::spawn(move || {
                    let received: Vec<u32> = receiver
                        .iter()
                        .inspect(|item| item_sender.send(*item).unwrap())
                        .collect();
                    done_sender.send(received).ok();
                })
            })
            .collect::<Vec<_>>();
        drop(receiver);

        // Once the queue is empty, a receiver still takes the next item, so
        // receivers keep waiting while the sender is alive.
        for item in [7, 8] {
            sender.send(Priority::Medium, item).unwrap();
            assert_eq!(item_receiver.recv().unwrap(), item);
        }
        assert!(
            done_receiver.try_recv().is_err(),
            "receivers keep waiting while the sender is alive"
        );

        drop(sender);
        let mut received = Vec::new();
        for _ in 0..2 {
            received.extend(
                done_receiver
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("a waiting receiver should end once the sender is dropped"),
            );
        }
        received.sort_unstable();
        assert_eq!(received, [7, 8]);
        for worker in workers {
            worker.join().expect("worker should exit cleanly");
        }
    }

    #[test]
    fn all_tasks_get_yielded() {
        let (tx, rx) = PriorityQueueReceiver::new();
        tx.send(Priority::Medium, 20).unwrap();
        tx.send(Priority::High, 30).unwrap();
        tx.send(Priority::Low, 10).unwrap();
        tx.send(Priority::Medium, 21).unwrap();
        tx.send(Priority::High, 31).unwrap();

        drop(tx);

        assert_eq!(
            rx.iter().collect::<FxHashSet<_>>(),
            [30, 31, 20, 21, 10].into_iter().collect::<FxHashSet<_>>()
        )
    }

    #[test]
    fn priority_queue_preserves_fifo_drains_and_weights() {
        for priority in [Priority::High, Priority::Medium, Priority::Low] {
            let (sender, mut receiver) = PriorityQueueReceiver::new();
            for value in 0..100 {
                sender.send(priority, value).unwrap();
            }
            drop(sender);

            for value in 0..100 {
                assert_eq!(receiver.try_pop().unwrap(), Some(value));
            }
            assert!(matches!(receiver.try_pop(), Err(RecvError)));
        }

        {
            let (sender, mut receiver) = PriorityQueueReceiver::new();
            for (index, priority) in [Priority::High, Priority::Medium, Priority::Low]
                .into_iter()
                .enumerate()
            {
                for value in 0..100 {
                    sender.send(priority, (index, value)).unwrap();
                }
            }
            drop(sender);

            let mut seen = [0; 3];
            for _ in 0..300 {
                let (index, value) = receiver
                    .spin_try_pop()
                    .unwrap()
                    .expect("queued items remain after the sender is dropped");
                assert_eq!(value, seen[index]);
                seen[index] += 1;
            }
            assert_eq!(seen, [100, 100, 100]);
            assert!(matches!(receiver.spin_try_pop(), Err(RecvError)));
        }

        {
            const SAMPLES: usize = 60_000;
            let (sender, mut receiver) = PriorityQueueReceiver::new();
            let priorities = [Priority::High, Priority::Medium, Priority::Low];
            for (index, priority) in priorities.into_iter().enumerate() {
                sender.send(priority, index).unwrap();
            }

            let mut counts = [0; 3];
            for _ in 0..SAMPLES {
                let index = receiver.try_pop().unwrap().unwrap();
                counts[index] += 1;
                sender.send(priorities[index], index).unwrap();
            }

            for (count, minimum, maximum) in
                [(counts[0], 57, 63), (counts[1], 27, 33), (counts[2], 7, 13)]
            {
                assert!(
                    count * 100 >= SAMPLES * minimum && count * 100 <= SAMPLES * maximum,
                    "priority weight outside tolerance: {counts:?}"
                );
            }
        }
    }

    #[test]
    fn new_high_prio_task_get_scheduled_quickly() {
        let (tx, mut rx) = PriorityQueueReceiver::new();
        for _ in 0..100 {
            tx.send(Priority::Low, 1).unwrap();
        }

        assert_eq!(rx.pop().unwrap(), 1);
        tx.send(Priority::High, 3).unwrap();
        assert_eq!(rx.pop().unwrap(), 3);
        assert_eq!(rx.pop().unwrap(), 1);
    }

    #[test]
    fn waiter_tracking_wakes_blocked_receivers_across_bursts_and_disconnect() {
        fn wait_for_waiters<T>(sender: &PriorityQueueSender<T>, expected: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                {
                    let queues = sender.state.queues.lock().unwrap();
                    if queues.waiters == expected && queues.pending_wakes == 0 && queues.is_empty()
                    {
                        return;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {expected} parked receivers"
                );
                std::thread::yield_now();
            }
        }

        const WORKERS: usize = 4;
        const BURST: usize = 64;

        // Non-blocking use leaves waiter counters at zero and still drains after sender drop.
        {
            let (sender, mut receiver) = PriorityQueueReceiver::new();
            sender.send(Priority::Medium, 1u32).unwrap();
            sender.spin_send(Priority::High, 2u32).unwrap();
            {
                let queues = sender.state.queues.lock().unwrap();
                assert_eq!(queues.waiters, 0);
                assert_eq!(queues.pending_wakes, 0);
            }
            drop(sender);
            let mut drained = Vec::new();
            while let Ok(Some(item)) = receiver.try_pop() {
                drained.push(item);
            }
            drained.sort_unstable();
            assert_eq!(drained, [1, 2]);
            assert!(matches!(receiver.try_pop(), Err(RecvError)));
        }

        // Blocked workers wake for single items, spin_send, bursts larger than the worker count,
        // and final sender drop without losing any wake-up or leaking waiter counts.
        let (sender, receiver) = PriorityQueueReceiver::<usize>::new();
        let (item_tx, item_rx) = std::sync::mpsc::channel();
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                let mut rx = receiver.clone();
                let item_tx = item_tx.clone();
                std::thread::spawn(move || {
                    while let Ok(item) = rx.pop() {
                        item_tx.send(item).unwrap();
                    }
                })
            })
            .collect();
        drop(receiver);

        wait_for_waiters(&sender, WORKERS);

        sender.send(Priority::High, 1000).unwrap();
        sender.spin_send(Priority::Low, 1001).unwrap();
        let mut pair = [
            item_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("first blocked worker should wake"),
            item_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("second blocked worker should wake"),
        ];
        pair.sort_unstable();
        assert_eq!(pair, [1000, 1001]);

        wait_for_waiters(&sender, WORKERS);

        let priorities = [Priority::High, Priority::Medium, Priority::Low];
        for i in 0..BURST {
            sender.send(priorities[i % priorities.len()], i).unwrap();
        }
        let mut received = Vec::with_capacity(BURST);
        for _ in 0..BURST {
            received.push(
                item_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("burst item should wake and be delivered"),
            );
        }
        received.sort_unstable();
        assert_eq!(received, (0..BURST).collect::<Vec<_>>());

        wait_for_waiters(&sender, WORKERS);

        let state = Arc::clone(&sender.state);
        drop(sender);
        for worker in workers {
            worker.join().expect("worker should exit on sender drop");
        }
        let queues = state.queues.lock().unwrap();
        assert_eq!(queues.waiters, 0);
        assert_eq!(queues.pending_wakes, 0);
    }
}
