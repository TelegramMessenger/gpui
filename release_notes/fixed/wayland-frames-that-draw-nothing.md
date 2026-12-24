gpui_platform_linux: Let the Wayland compositor pace frames that only run
`on_next_frame` callbacks. A 60 Hz timer paced them, so an animation that waits
for its next step dropped frames above 60 Hz and a hidden window kept waking up.
