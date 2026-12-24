use crate::{WgpuContext, WgpuSurfaceConfig, wgpu_context::window_backends};
use gpui::{DevicePixels, size};
use raw_window_handle::{DisplayHandle, HandleError, HasDisplayHandle};
use wgpu::Backends;

const TEST: &str = "wgpu_backend_env_tests::instances_have_only_the_backends_in_wgpu_backend";
const EXPECTED_ENV: &str = "GPUI_TEST_EXPECTED_BACKENDS";

#[derive(Clone, Debug)]
struct NoDisplay;

impl HasDisplayHandle for NoDisplay {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        // Not one of a display server, so that no driver connects to it.
        Ok(DisplayHandle::windows())
    }
}

#[test]
fn windows_use_the_requested_backends_that_can_draw_them() {
    let every_backend = Backends::VULKAN | Backends::GL;
    for (requested, expected) in [
        (Backends::VULKAN, Backends::VULKAN),
        (Backends::GL, Backends::GL),
        (every_backend, every_backend),
        (Backends::METAL | Backends::GL, Backends::GL),
        (Backends::METAL, every_backend),
        (Backends::DX12, every_backend),
        (Backends::empty(), every_backend),
    ] {
        assert_eq!(window_backends(requested), expected, "{requested:?}");
    }
}

/// The environment belongs to the whole process, so each case runs in a process of its own.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "The test has nothing else to do while it waits"
)]
fn instances_have_only_the_backends_in_wgpu_backend() {
    if let Ok(expected) = std::env::var(EXPECTED_ENV) {
        let expected = Backends::from_comma_list(&expected);
        let check = |instance: &wgpu::Instance| {
            let adapters = gpui::block_on(instance.enumerate_adapters(Backends::all()));
            for adapter in adapters {
                let info = adapter.get_info();
                assert!(expected.contains(info.backend.into()), "{info:?}");
            }
        };
        check(&WgpuContext::instance(None));

        // A window tries one instance after another until it gets a surface.
        let config = WgpuSurfaceConfig {
            size: size(DevicePixels(1), DevicePixels(1)),
            transparent: false,
            preferred_present_mode: None,
        };
        let no_surface = |instance: &wgpu::Instance| {
            check(instance);
            anyhow::bail!("there is no window")
        };
        let created = WgpuContext::new_with_surface(&NoDisplay, no_surface, &config, None, false);
        assert_eq!(created.err().unwrap().to_string(), "there is no window");
        return;
    }
    for (requested, expected) in [
        (None, "vulkan,gl"),
        (Some(""), "vulkan,gl"),
        (Some("gl"), "gl"),
        (Some("vulkan"), "vulkan"),
        (Some("vulkan,gl"), "vulkan,gl"),
        (Some("metal"), "vulkan,gl"),
        (Some("metal,gl"), "gl"),
    ] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", TEST])
            .env_remove("WGPU_BACKEND")
            .env(EXPECTED_ENV, expected);
        if let Some(requested) = requested {
            command.env("WGPU_BACKEND", requested);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "WGPU_BACKEND={requested:?}: {stdout}"
        );
    }
}
