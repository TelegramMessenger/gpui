gpui: On Linux, FreeBSD and Windows, shortcuts such as Alt+G no longer insert
text through `Window::dispatch_keystroke`, hide the pointer in
`CursorHideMode::OnTyping` or start a text input timeout while waiting for
the next key. Replaying a key in a browser on Linux or FreeBSD preserves AltGr text.
