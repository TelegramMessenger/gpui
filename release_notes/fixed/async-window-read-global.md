gpui: Borrow the app immutably in `AsyncWindowContext::read_global` so it succeeds during shared borrows without flushing effects or taking the window off the app.
