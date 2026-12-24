gpui_platform_linux, gpui_platform_windows: Ignore a leading byte order mark
when pasting plain text, so copied links work without an invisible character
at the start. Text with GPUI metadata retains its original offsets.
