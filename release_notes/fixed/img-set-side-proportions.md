gpui: An `img` with only a width or only a height set keeps its proportions
when its container limits, shrinks or grows that side. For example,
`img(photo).w(px(320.)).max_w_full()` no longer leaves a gap below the image
in a narrow column.
