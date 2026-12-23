gpui: Wrap Arabic, Persian and Urdu text at the full width in `LineWrapper`. Its
joined letters were measured one by one, so rows ended up to a third too early,
also in text that starts with an ellipsis and spans several rows.
