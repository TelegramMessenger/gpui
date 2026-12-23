gpui: Reject negative and non-finite `font.size` values with `usvg::Error::InvalidSize` in `SvgRenderer::measure_text_width`, and return `0.0` directly for zero sizes.
