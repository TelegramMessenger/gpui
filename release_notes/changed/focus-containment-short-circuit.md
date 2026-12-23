gpui: Avoid locking the focus registry in `FocusId::contains_focused` and `FocusId::within_focused` when the dispatch tree already rules out containment.
