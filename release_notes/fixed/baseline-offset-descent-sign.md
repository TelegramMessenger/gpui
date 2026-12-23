gpui: `TextSystem::baseline_offset`, `WindowTextSystem::baseline_offset` and
`FontMetrics::baseline_offset` return the baseline that text is painted on.
They returned a position too low by the font's descent.
