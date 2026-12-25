gpui_platform_linux: `App::register_url_scheme` registers the scheme for the current user using an
XDG `.desktop` entry and `mimeapps.list`. Opening such a URL starts the app with the URL as its argument.
