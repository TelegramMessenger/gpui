gpui: Don't copy a selection that is too long to send to an input method.
On Wayland, the whole selection was copied on every frame, for example after
selecting all of a large document.
