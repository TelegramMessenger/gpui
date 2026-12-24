gpui: An `img` with only a width or only a height set keeps its proportions
when its container limits, shrinks or grows that side. For example, a narrow
flex column with `img(photo).w(px(320.)).max_w_full()` is no longer higher than
its content.
