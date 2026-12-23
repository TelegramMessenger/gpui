gpui: Report the row at the top of the viewport after `ListState::scroll_by` reaches the
end of a `list` through rows that were not measured yet. The position named an earlier row,
and removing that row made the list jump.
