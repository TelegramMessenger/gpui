gpui: An `img` without a set size keeps its proportions when `max_w` and `max_h`
are both set and one of them is a percentage, as in
`max_w_full().max_h_full()`.
