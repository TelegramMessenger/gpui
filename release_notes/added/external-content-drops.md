gpui: `Window::accept_external_content` lets other programs drop images and
text on a window on Linux, macOS and Windows, such as an image from a web page.
Elements get them as `ExternalContent` with `on_drop` and `on_drag_move`. A
drag with files still brings `ExternalPaths`.
Code that matches every case of `FileDropEvent` also has to handle
`ContentEntered` and `ContentSubmit`.
