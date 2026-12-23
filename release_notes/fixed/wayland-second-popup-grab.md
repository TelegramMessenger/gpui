gpui_platform_linux: Keep running on GNOME and Weston when a popup with
`PopupOptions::grab` opens while another one is open that isn't its parent. The
earlier popup closes now, on every Wayland compositor.
