gpui: Cache resolved entries on the window text style stack lazily and read
`text_align` directly during text prepaint instead of rebuilding the full
`TextStyle` on every text leaf.
