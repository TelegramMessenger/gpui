gpui: Draw nothing for text with a font size of zero or less, such as at the end
of an animation that shrinks it. On Linux each glyph was hundreds of pixels tall.
