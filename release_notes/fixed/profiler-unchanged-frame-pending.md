gpui: Clear a window's pending-frame state in the foreground profiler journal
when a redrawn frame is skipped as unchanged (unless the window was invalidated
again before presentation), so subsequent idle boundaries and hang reports are
not delayed until the frame deadline.
