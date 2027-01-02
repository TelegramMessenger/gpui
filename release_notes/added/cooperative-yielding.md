gpui: Keep long-running foreground tasks from blocking the thread.
`yield_now` lets tasks that are already queued run first, and the platform's
event loop handle input and frames. `ForegroundExecutor::yield_if_needed` yields
once the task has run for a given time without a break, and
`ForegroundExecutor::cooperative` wraps a stream to do so before each item. Both
are also on `AsyncApp`. In tests, they also yield at random.
