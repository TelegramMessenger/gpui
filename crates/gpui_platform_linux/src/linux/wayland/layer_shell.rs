pub(crate) use gpui::layer_shell::*;

use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

// `zwlr_layer_surface_v1::keyboard_interactivity::on_demand` was added in protocol version 4.
const ON_DEMAND_KEYBOARD_INTERACTIVITY_SINCE: u32 = 4;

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
    layer_surface_version: u32,
) -> zwlr_layer_surface_v1::KeyboardInteractivity {
    match value {
        KeyboardInteractivity::None => zwlr_layer_surface_v1::KeyboardInteractivity::None,
        KeyboardInteractivity::Exclusive => zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        KeyboardInteractivity::OnDemand
            if layer_surface_version >= ON_DEMAND_KEYBOARD_INTERACTIVITY_SINCE =>
        {
            zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
        }
        KeyboardInteractivity::OnDemand => {
            log::warn!(
                "ignoring on-demand keyboard interactivity: the compositor's layer shell is version {layer_surface_version}, which is older than {ON_DEMAND_KEYBOARD_INTERACTIVITY_SINCE}"
            );
            zwlr_layer_surface_v1::KeyboardInteractivity::None
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::WindowKind;
    use wayland_client::Proxy as _;
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1;

    use super::*;
    use crate::linux::wayland::client::test_client::{RegistryEvent, TestClient};

    #[test]
    fn on_demand_keyboard_interactivity_requires_layer_shell_version_4() {
        const VERSIONS: [(u32, &[RegistryEvent]); 5] = [
            (1, &[RegistryEvent::Global(6, "zwlr_layer_shell_v1", 1)]),
            (2, &[RegistryEvent::Global(6, "zwlr_layer_shell_v1", 2)]),
            (3, &[RegistryEvent::Global(6, "zwlr_layer_shell_v1", 3)]),
            (4, &[RegistryEvent::Global(6, "zwlr_layer_shell_v1", 4)]),
            (5, &[RegistryEvent::Global(6, "zwlr_layer_shell_v1", 5)]),
        ];

        for (version, globals) in VERSIONS {
            let client = TestClient::connect_with(globals, &[]);
            let cases = [
                (
                    KeyboardInteractivity::None,
                    zwlr_layer_surface_v1::KeyboardInteractivity::None,
                ),
                (
                    KeyboardInteractivity::Exclusive,
                    zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
                ),
                (
                    KeyboardInteractivity::OnDemand,
                    if version >= 4 {
                        zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand
                    } else {
                        zwlr_layer_surface_v1::KeyboardInteractivity::None
                    },
                ),
            ];

            for (requested, expected) in cases {
                let window = client.open_window_of_kind(
                    WindowKind::LayerShell(LayerShellOptions {
                        keyboard_interactivity: requested,
                        ..Default::default()
                    }),
                    None,
                );
                let layer_surface_id = window
                    .0
                    .layer_surface()
                    .expect("layer surface")
                    .id()
                    .protocol_id();
                assert_eq!(
                    client.last_request(
                        layer_surface_id,
                        zwlr_layer_surface_v1::REQ_SET_KEYBOARD_INTERACTIVITY_OPCODE,
                    ),
                    Some(vec![expected as u32]),
                    "layer shell version {version}, requested {requested:?}"
                );
                drop(window);
            }
        }
    }
}
