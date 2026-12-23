gpui: Keep `LineWrapper::truncate_wrapped_line` output within `max_lines` when
the last visible row has no kept characters before the end truncation affix.
When collapsing a blank final line would wrap past `max_lines`, the ellipsis
stays on the final line or trims the preceding text to fit.
