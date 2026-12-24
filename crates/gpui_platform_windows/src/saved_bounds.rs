/// Returns the display that shows the saved bounds of a window, or `None` if the window can't
/// use them.
///
/// GPUI requests the primary display if the app names none, so then a window opens on whichever
/// display its bounds are on. A window that opens in its bounds stays on any other display that
/// was requested. One that opens maximized or fullscreen covers the requested display, but its
/// saved bounds can be on another one.
pub(crate) fn display_for_saved_bounds<D: Copy + PartialEq>(
    requested: D,
    primary: D,
    displays: impl IntoIterator<Item = D>,
    opens_in_bounds: bool,
    shows_bounds: impl Fn(D) -> bool,
) -> Option<D> {
    if shows_bounds(requested) {
        return Some(requested);
    }
    if opens_in_bounds && requested != primary {
        return None;
    }
    displays.into_iter().find(|display| shows_bounds(*display))
}

#[cfg(test)]
mod tests {
    use super::display_for_saved_bounds;

    const DISPLAYS: [u32; 3] = [1, 2, 3];

    /// The display for bounds on `shown_on`, on a desktop whose primary display is the first.
    fn display_for(requested: u32, shown_on: u32, opens_in_bounds: bool) -> Option<u32> {
        display_for_saved_bounds(
            requested,
            DISPLAYS[0],
            DISPLAYS,
            opens_in_bounds,
            |display| display == shown_on,
        )
    }

    #[test]
    fn a_window_reopens_on_the_display_its_bounds_are_on() {
        assert_eq!(display_for(1, 1, true), Some(1));
        assert_eq!(display_for(1, 2, true), Some(2));
        assert_eq!(display_for(1, 3, true), Some(3));
        // No display shows these bounds anymore.
        assert_eq!(display_for(1, 4, true), None);
    }

    #[test]
    fn a_window_stays_on_the_display_the_app_named() {
        assert_eq!(display_for(2, 2, true), Some(2));
        assert_eq!(display_for(2, 3, true), None);
        // It covers display 2 and returns to its bounds on display 3.
        assert_eq!(display_for(2, 3, false), Some(3));
    }
}
