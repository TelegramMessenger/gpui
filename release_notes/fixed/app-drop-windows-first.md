gpui: Drop the windows of an app before its platform. After a panic with a window open,
the process could crash on Wayland instead of exiting with the status of the panic.
