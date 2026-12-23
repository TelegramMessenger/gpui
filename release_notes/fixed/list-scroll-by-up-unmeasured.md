gpui: Scroll up by the requested distance when `ListState::scroll_by` passes `list` rows
that have not been measured yet. After jumping to the end of a long list, scrolling up by
a page could land near its start.
