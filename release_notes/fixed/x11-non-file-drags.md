gpui_platform_linux: Ignore drags that carry no files, such as selected text, on X11.
Dragging one over a window used to send the app mouse moves with the left button pressed
and leave the last element under it hovered.
