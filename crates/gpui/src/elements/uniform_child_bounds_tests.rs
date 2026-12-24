use super::interactivity::UniformChildBounds;
use crate::{Bounds, geometry::PrecisePixels, point, px, size};

#[test]
fn uniform_child_bounds_visible_rows_never_returns_inverted_range() {
    let bounds = UniformChildBounds::new(
        Bounds::new(point(px(0.), px(0.)), size(px(100.), px(20.))),
        5,
        px(0.),
        px(100.),
        false,
    );
    let past_end = bounds.visible_rows(PrecisePixels::from(px(-200.)));
    assert_eq!(past_end, 5..5);

    let before_start = bounds.visible_rows(PrecisePixels::from(px(200.)));
    assert_eq!(before_start, 0..0);

    let empty = UniformChildBounds::new(
        Bounds::new(point(px(0.), px(0.)), size(px(100.), px(20.))),
        0,
        px(10.),
        px(100.),
        false,
    );
    assert_eq!(empty.visible_rows(PrecisePixels::from(px(-50.))), 0..0);
}
