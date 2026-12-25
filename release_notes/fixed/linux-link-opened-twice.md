gpui_platform_linux: Don't open a link again when the browser that it started crashes
later. Without a desktop environment, `xdg-open` returns the status of the browser when it
ends, and GPUI took that for a failure to open the link.
