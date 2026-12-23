gpui: Global action dispatch reuses its listener map entry while invoking handlers, avoiding repeated hash-map removal and reinsertion on the hot path.
