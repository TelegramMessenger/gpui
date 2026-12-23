gpui: Parse `-` in the key and `->key_char` suffix of `Keystroke::parse`
(such as `a->-`, `-->_`, and `shift--->-`). Trailing `-`-separated components
after `->key_char` (such as `A->a-ctrl` and `a->b-c`) now return
`InvalidKeystrokeError` instead of skipping key normalization or overwriting
the key.
