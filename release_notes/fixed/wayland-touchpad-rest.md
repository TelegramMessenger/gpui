gpui_platform_linux: On Wayland, fingers that rest on the touchpad send a scroll event with
`TouchPhase::Started`, as on macOS, so they stop a list that still scrolls on from the last swipe.
