gpui_platform_linux: Resize windows with less work on Linux when there is no
GPU. A window now draws frames of other sizes into the memory that it already
shares with the X server or the Wayland compositor, instead of allocating new
memory for every size.
