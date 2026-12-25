use gpui::{ScaledPixels, px};

#[test]
fn logical_and_scaled_pixels_keep_their_units() {
    let mut logical = px(-7.5);
    let mut scaled = ScaledPixels(-7.5);
    assert_eq!(logical / px(2.), -3.75);
    assert_eq!(scaled / ScaledPixels(2.), -3.75);
    assert_eq!(logical % px(2.), px(-1.5));
    assert_eq!(scaled % ScaledPixels(2.), ScaledPixels(-1.5));
    logical %= px(2.);
    scaled %= ScaledPixels(2.);
    logical *= 0.5;
    scaled *= 0.5;
    logical /= px(0.25);
    scaled /= ScaledPixels(0.25);
    assert_eq!(2usize * logical, px(-6.));
    assert_eq!(scaled * 2usize, ScaledPixels(-6.));
    assert_eq!(logical * 1.5, px(-4.5));
    assert_eq!(1.5 * scaled, ScaledPixels(-4.5));
}
