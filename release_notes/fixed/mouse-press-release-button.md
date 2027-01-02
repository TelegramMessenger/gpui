gpui: `on_click` and `on_aux_click` only fire when the button that started the
press is released. Releasing another button no longer completes the click. A
press also ends at its release if the click listener was removed or the element
was hidden in between, so a later, unrelated release can't trigger a click.
