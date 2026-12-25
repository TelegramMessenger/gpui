gpui: Lay out a cached view again when a view changes its size inside a `deferred`
element that an invisible element contains. What was next to it stayed in its old place
until something else in the cached view changed.
