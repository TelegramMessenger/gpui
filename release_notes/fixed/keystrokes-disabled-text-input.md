gpui: Respect `InputHandler::accepts_text_input` when inserting characters from
`Window::dispatch_keystroke` or replaying an incomplete key binding. A field
that stopped accepting text while a binding was pending no longer receives
the buffered characters.
