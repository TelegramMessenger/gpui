pub(crate) use gpui::layer_shell::*;

use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

pub(super) fn wayland_layer(layer: Layer) -> zwlr_layer_shell_v1::Layer {
    match layer {
        Layer::Background => zwlr_layer_shell_v1::Layer::Background,
        Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
        Layer::Top => zwlr_layer_shell_v1::Layer::Top,
        Layer::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
    }
}

pub(super) fn wayland_anchor(anchor: Anchor) -> zwlr_layer_surface_v1::Anchor {
    zwlr_layer_surface_v1::Anchor::from_bits_truncate(anchor.bits())
}

pub(super) fn wayland_keyboard_interactivity(
    value: KeyboardInteractivity,
    version: u32,
) -> zwlr_layer_surface_v1::KeyboardInteractivity {
    match value {
        KeyboardInteractivity::None => zwlr_layer_surface_v1::KeyboardInteractivity::None,
        KeyboardInteractivity::Exclusive => zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        KeyboardInteractivity::OnDemand if version < 4 => {
            zwlr_layer_surface_v1::KeyboardInteractivity::None
        }
        KeyboardInteractivity::OnDemand => zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
    }
}

#[test]
fn on_demand_keyboard_interactivity_requires_layer_shell_version_4() {
    use zwlr_layer_surface_v1::KeyboardInteractivity as Wire;

    for version in 1..=5 {
        let wire = |mode| wayland_keyboard_interactivity(mode, version);
        assert_eq!(wire(KeyboardInteractivity::None), Wire::None);
        assert_eq!(wire(KeyboardInteractivity::Exclusive), Wire::Exclusive);
        assert_eq!(
            wire(KeyboardInteractivity::OnDemand),
            if version < 4 {
                Wire::None
            } else {
                Wire::OnDemand
            }
        );
    }
}
