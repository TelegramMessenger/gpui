gpui_platform_web: `App::text_scale_factor` now reports the default font size
set in the browser, relative to 16 pixels. Applications can observe changes with
`App::on_text_scale_factor_change`.
