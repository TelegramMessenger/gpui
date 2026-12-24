use gpui::{Bounds, DevicePixels, Pixels, Size, point, px, size};

#[cfg(feature = "x11")]
#[test]
fn x11_window_size_and_resize_clamping_prevent_negative_and_wrapping_bounds() {
    use super::x11::{clamp_initial_x11_size, clamp_x11_resize};

    assert_eq!(
        clamp_initial_x11_size(Size {
            width: DevicePixels(-10),
            height: DevicePixels(400),
        }),
        (
            Size {
                width: DevicePixels(800),
                height: DevicePixels(600),
            },
            true
        )
    );
    assert_eq!(
        clamp_initial_x11_size(Size {
            width: DevicePixels(0),
            height: DevicePixels(0),
        }),
        (
            Size {
                width: DevicePixels(800),
                height: DevicePixels(600),
            },
            true
        )
    );
    assert_eq!(
        clamp_initial_x11_size(Size {
            width: DevicePixels(100_000),
            height: DevicePixels(500),
        }),
        (
            Size {
                width: DevicePixels(u16::MAX as i32),
                height: DevicePixels(500),
            },
            false
        )
    );

    assert_eq!(clamp_x11_resize(size(px(0.), px(-20.)), 2.0), (1, 1));
    assert_eq!(clamp_x11_resize(size(px(120.), px(80.)), 1.5), (180, 120));
}

#[cfg(feature = "wayland")]
#[test]
fn wayland_inset_window_bounds_clamps_negative_sizes_to_zero() {
    use super::wayland::inset_window_bounds;

    let small = Bounds::new(point(px(0.), px(0.)), size(px(10.), px(12.)));
    let inset_small = inset_window_bounds(small, px(16.));
    assert_eq!(inset_small.size, size(Pixels::ZERO, Pixels::ZERO));

    let normal = Bounds::new(point(px(5.), px(10.)), size(px(100.), px(80.)));
    let inset_normal = inset_window_bounds(normal, px(10.));
    assert_eq!(inset_normal.origin, point(px(15.), px(20.)));
    assert_eq!(inset_normal.size, size(px(80.), px(60.)));
}
