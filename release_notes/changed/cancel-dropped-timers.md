gpui, gpui_scheduler, gpui_platform_apple, gpui_platform_linux: Disarm
underlying timers and release their runnables when a `Timer` is dropped before
elapsing. On macOS and iOS, `AppleDispatcher` uses cancellable GCD
`DispatchSource` timers instead of uncancellable `dispatch_after_f`; on Linux
and `ThreadedDispatcher`, `TimerQueue` removes canceled entries immediately
instead of waking the timer thread at dead deadlines; `TestScheduler` prunes
canceled timers as well.
