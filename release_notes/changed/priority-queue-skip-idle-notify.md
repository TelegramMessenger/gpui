gpui: Skip waking `PriorityQueue` condition variable waiters when no receiver is parked, and release the queue lock before notifying.
