gpui: Deprecate `spawn_with_priority` on `ForegroundExecutor`, `App` and
`Window`, and `Context::spawn_in_with_priority`, which ignore the priority. Use
`spawn` and `spawn_in` instead, `ForegroundExecutor::spawn_when_idle` for work
that can wait, or `BackgroundExecutor::spawn_with_priority` for work that can
leave the main thread.
