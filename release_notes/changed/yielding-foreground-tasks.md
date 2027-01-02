gpui_platform: Windows and Linux now return to their event loops after 4 ms of
foreground work. Before, the limit on Windows was 10 ms and Linux had none.
