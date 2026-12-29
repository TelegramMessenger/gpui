gpui_platform_linux: On Wayland, lifting fingers after a touchpad hold no
longer interrupts scrolling in another window under the pointer. The original
window also receives a cancellation if the pointer disconnects.
