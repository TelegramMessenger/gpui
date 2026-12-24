gpui, gpui_platform_windows: `App::set_shader_cache_directory` keeps the compiled
shaders of backdrop effects on disk. Without it, Windows compiles them again in
every run, and windows are drawn without effects for up to a few seconds. The
directory has to be in the user's local application data.
