gpui_platform_web: Run a foreground task as soon as the browser can when
another one on the main thread wakes it. Tasks that wait for each other took
4 ms per step, and a second or more in a hidden tab.
