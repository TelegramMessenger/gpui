gpui_util: Give errors logged from an application's own files the log target
`gpui_util` instead of an empty one, so filters such as `RUST_LOG=gpui=error`
no longer drop them.
