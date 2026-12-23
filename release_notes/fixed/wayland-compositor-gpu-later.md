gpui_platform_linux: Prefer the compositor's GPU also in an app that connects
to a Wayland session after its start. With two GPUs, its windows could end up on
the other one.
