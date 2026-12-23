gpui: Keep items whose fractional sizes exactly fill a `flex_wrap` container, such as three `w_1_3()`, on one line. Rounding errors moved the last one to another line at some container sizes.
