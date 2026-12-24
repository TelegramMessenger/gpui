/// Returns the display that a window covers if it opens maximized or fullscreen, and the one that
/// shows its saved bounds, or `None` if it can't use them.
///
/// The window covers the display that the app named, and its saved bounds can be on another one.
/// If the app named none, it covers the one with its bounds. A window that opens in its bounds
/// goes to the display they are on, unless the app named another one that isn't the primary.
pub(crate) fn displays_for_saved_bounds<D: Copy + PartialEq>(
    named: Option<D>,
    primary: D,
    displays: impl IntoIterator<Item = D>,
    opens_in_bounds: bool,
    shows_bounds: impl Fn(D) -> bool,
) -> (D, Option<D>) {
    let requested = named.unwrap_or(primary);
    let shown_on = if shows_bounds(requested) {
        Some(requested)
    } else if opens_in_bounds && requested != primary {
        None
    } else {
        displays.into_iter().find(|display| shows_bounds(*display))
    };
    let covers = named.or(shown_on).unwrap_or(primary);
    (covers, shown_on)
}

#[cfg(test)]
mod tests {
    use super::displays_for_saved_bounds;

    const DISPLAYS: [u32; 3] = [1, 2, 3];

    /// The displays for bounds on `shown_on`, on a desktop whose primary display is the first.
    fn displays_for(
        named: Option<u32>,
        shown_on: u32,
        opens_in_bounds: bool,
    ) -> (u32, Option<u32>) {
        displays_for_saved_bounds(named, DISPLAYS[0], DISPLAYS, opens_in_bounds, |display| {
            display == shown_on
        })
    }

    #[test]
    fn a_window_reopens_on_the_display_its_bounds_are_on() {
        for opens_in_bounds in [true, false] {
            for display in DISPLAYS {
                assert_eq!(
                    displays_for(None, display, opens_in_bounds),
                    (display, Some(display))
                );
            }
            // No display shows these bounds anymore.
            assert_eq!(displays_for(None, 4, opens_in_bounds), (1, None));
        }
    }

    #[test]
    fn a_window_stays_on_the_display_the_app_named() {
        assert_eq!(displays_for(Some(2), 2, true), (2, Some(2)));
        assert_eq!(displays_for(Some(2), 3, true), (2, None));
        // The primary display doesn't keep a window from the bounds it opens in.
        assert_eq!(displays_for(Some(1), 3, true), (1, Some(3)));
        // Maximized windows cover the named display and return to their bounds on another one.
        assert_eq!(displays_for(Some(2), 3, false), (2, Some(3)));
        assert_eq!(displays_for(Some(1), 3, false), (1, Some(3)));
    }
}
