gpui_platform_linux: `App::register_url_scheme` now makes the installed app the
handler of the scheme on Linux and FreeBSD. Call `App::set_app_identity` first
with the name of the app's desktop file without `.desktop`.
