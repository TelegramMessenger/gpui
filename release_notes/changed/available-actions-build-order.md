gpui: On the focus path, `Window::available_actions` now calls `Action::build`
in `TypeId` order instead of listener order from root to target. It tries
each type at most once, even when a build fails and more listeners exist
for that type. Global actions are still processed separately.
