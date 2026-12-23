gpui_platform_windows: `PlatformDisplay::uuid` identifies the monitor instead of
the graphics output it is connected to, so a saved UUID no longer matches a
different monitor. UUIDs saved by earlier versions don't match the new ones.
