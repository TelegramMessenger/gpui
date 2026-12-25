gpui_platform_linux: Re-arm the calloop priority queue wakeup when a message callback unwinds so pending and subsequent tasks still wake the event loop.
