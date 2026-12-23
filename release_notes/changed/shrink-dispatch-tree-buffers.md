gpui: Reuse the lowest-index free slots in `DispatchTree`, release listener
buffers on freed nodes, and truncate and shrink `DispatchTree` storage and
lookup maps after 64 consecutive frames of low usage.
