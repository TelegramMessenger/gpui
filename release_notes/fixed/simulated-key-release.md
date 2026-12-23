gpui: Release the keys that tests press with `simulate_keystrokes`,
`simulate_input`, `TestAppWindow::simulate_keystroke` or `dispatch_keystroke`.
Enter and Space now click the focused element, and `on_key_up` handlers run. A
test that sends its own `KeyUpEvent` after these calls can drop it.
