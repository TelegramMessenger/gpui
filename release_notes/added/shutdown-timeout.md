gpui: Configure how long quitting waits for the futures returned from
`on_app_quit` with `Application::with_shutdown_timeout` or
`App::set_shutdown_timeout`. The default remains `SHUTDOWN_TIMEOUT`, 200 ms.
When it runs out, the logged error names where the unfinished handlers were
registered.
