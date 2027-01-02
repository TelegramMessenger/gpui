gpui: Fix a panic on touch flings when a platform's `ScrollPhysics` gives them no
valid duration, such as with a `decay_per_ms` of 1 or a `pixels_per_inch` of 0.
In that case, lifting the finger now ends the pan without momentum.
