gpui: `Touches<T>` tracks simultaneous contacts by target so a pinch does not count as a tap.
For `down`, `tapped`, `up` and `cancel`, use a stable window identifier that implements `Eq` and `Hash` as `T`.
