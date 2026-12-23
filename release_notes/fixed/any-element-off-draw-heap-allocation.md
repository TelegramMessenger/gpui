gpui: Allocate `AnyElement` on the heap when constructed outside a draw or when
its `Drawable` exceeds an element arena chunk, matching `ElementBox` so off-draw
elements drop immediately instead of leaking in the thread-local element arena.
