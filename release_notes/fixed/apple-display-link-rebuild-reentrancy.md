gpui_platform_apple: Keep `DisplayLinkFrames::rebuild` from panicking or dropping pause, wake, and invalidation changes when AppKit calls back into the view while creating a `CADisplayLink`.
