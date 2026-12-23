gpui: Touch scrolling now ends without momentum instead of panicking when the calculated fling time is negative, NaN, infinite, or exceeds `Duration::MAX` (even for a finite number of seconds).
