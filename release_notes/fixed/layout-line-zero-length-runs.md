gpui: Skip zero-length `TextRun`s when laying out non-empty lines in `WindowTextSystem::layout_line` and `shape_line`, keeping adjacent runs with the same shaping style merged.
