gpui: Normalize sample times in `VelocityTracker`'s quadratic flick velocity
estimator so 120 Hz and 240 Hz touch gestures do not fall back to half-speed
window averages.
