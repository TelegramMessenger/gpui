gpui_platform_windows: Keep the owner of a `WindowKind::Dialog` window usable if
the dialog fails to open. The owner used to stay disabled and ignore all input.
