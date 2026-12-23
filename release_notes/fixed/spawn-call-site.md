gpui: The profiler and hang reports now show where the application called
`background_spawn` or `App::spawn_with_priority`. Such tasks showed a line inside
GPUI unless they were spawned from an async context.
