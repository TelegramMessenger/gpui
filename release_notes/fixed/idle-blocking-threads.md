gpui: Let the threads of finished `BackgroundExecutor::spawn_blocking` tasks and
of desktop services on Linux exit when they are idle. With `blocking` 1.7.0 they
never did, and each of them woke up twice a second. GPUI now requires `blocking`
1.6.2 or a later 1.6 until a release contains the
[fix](https://github.com/smol-rs/blocking/pull/84).
