gpui: Close a `PriorityQueue` on the main thread of a browser without waiting
for its lock. Closing an embedded app while its background threads were busy
could fail with "Atomics.wait cannot be called in this context".
