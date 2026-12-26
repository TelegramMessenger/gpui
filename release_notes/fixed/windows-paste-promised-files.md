gpui_platform_windows: Paste files that another program has copied without
having them on disk, such as an attachment in Outlook, a file in a ZIP folder or
one in a Remote Desktop session. They are written to a temporary folder. Read
them with `App::read_clipboard_async`, which doesn't block the window meanwhile.
`App::read_from_clipboard` only returns those that were copied by then.
