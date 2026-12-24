gpui_platform_linux: On X11, text that is still being composed stays in its window when you
switch to another one. Input methods such as fcitx5 and IBus don't always send it back, and it
was lost.
