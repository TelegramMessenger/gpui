gpui_platform_linux: `App::open_with_system` now opens relative paths that start
with a dash, which `xdg-open` read as options. `App::prompt_for_new_path` returns an
error instead of panicking if the directory contains a NUL byte.
