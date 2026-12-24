gpui_platform_windows: Open a maximized or fullscreen window on the display its saved bounds are
on when `WindowOptions::display_id` isn't set or its display is disconnected, instead of on the
primary display. Displays with different scales can share coordinates, and bounds that are also
mostly on the primary display open there.
