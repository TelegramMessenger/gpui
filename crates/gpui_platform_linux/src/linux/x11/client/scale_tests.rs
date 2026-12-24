use super::*;

#[test]
fn a_display_that_reports_its_aspect_ratio_as_its_size_is_not_scaled() {
    for (pixels, millimeters) in [
        ((1920, 1080), (160, 90)),
        ((3840, 2160), (160, 90)),
        ((1920, 1200), (160, 100)),
    ] {
        assert_eq!(get_dpi_factor(pixels, millimeters), 1.0, "{pixels:?}");
    }
    assert_eq!(get_dpi_factor((3840, 2160), (600, 340)), 20. / 12.);
}
