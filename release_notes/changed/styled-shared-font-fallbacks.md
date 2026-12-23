gpui: `Styled::font` now shares the empty fallback list used to clear
inherited fallbacks. If you edit that list through the refinement's
`font_fallbacks` field, use `Arc::make_mut` rather than assuming unique
ownership.
