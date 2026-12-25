gpui: Wrap styled and growing cached lines faster by searching across runs instead of scanning glyph by glyph, keeping earlier wrapped rows while a line grows, and hashing each lookup once.
