gpui_platform_web: Tasks on the main thread no longer wait at least 4 ms after
each wake, or about a second in a hidden tab. Each wake now sends a `message`
event to the window, which other listeners on the page also receive.
