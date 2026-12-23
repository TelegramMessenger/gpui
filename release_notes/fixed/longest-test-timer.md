gpui_scheduler: Fix a panic in tests that start a timer too long to add to the
current time, such as `Duration::MAX`. The timer never elapses, as on a real
platform.
