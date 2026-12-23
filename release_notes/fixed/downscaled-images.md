gpui: Average the pixels of a still image that is drawn at half its size or
less, instead of skipping most of them, so small avatars and thumbnails no
longer look jagged or shimmer. The sprite atlas stores such an image at about
the size it's drawn at, which also takes much less GPU memory.
