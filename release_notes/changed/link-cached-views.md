gpui: Clicking the text of an `InteractiveText` with links keeps the other
cached views instead of redrawing the whole window twice. Call `cx.notify()` in
its `on_click` listener if the click changes what another cached view shows.
