gpui: Avoid leasing and updating entities in `Context::on_focus`,
`Context::on_focus_in`, `Context::on_blur`, and `Context::on_focus_out` when a
focus change does not match their `FocusHandle`.
