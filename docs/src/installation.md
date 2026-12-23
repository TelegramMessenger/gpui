---
title: Installation
description: Set up Rust, add GPUI to your project, and run your first window.
---

# Installation

Install Rust and your OS dependencies, then add GPUI to your project.

## Requirements {#requirements}

Install [rustup](https://rustup.rs/) if you don't have it, then update to the
latest stable Rust and make it your default:

```sh
rustup update stable
rustup default stable
```

## System dependencies {#system-dependencies}

- [macOS](./platforms/macos.md#system-dependencies): Install and select Xcode for
  the Metal shader tools.
- [Windows](./platforms/windows.md#system-dependencies): Install the MSVC C++
  build tools and Windows SDK for the Rust MSVC toolchain.
- [Linux](./platforms/linux.md#system-dependencies) and
  [FreeBSD](./platforms/linux.md#freebsd): Install the native development
  packages for your backend and a graphics driver.

## Add the crates {#add-the-crates}

From your project folder, add both crates with the desktop platform features:

```sh
cargo add gpui gpui_platform --features gpui_platform/font-kit,gpui_platform/wayland,gpui_platform/x11
```

Use `gpui_platform::application()` in a standalone app to select the native
backend for your OS. If you're writing a library that leaves app startup to the
caller, depend on `gpui` alone for the app, window, and UI APIs.

To use a local copy of GPUI instead, follow the
[source checkout instructions](./quick-start.md#from-source).

## `gpui_platform` features {#platform-features}

Set the features for your desktop target on the `gpui_platform` dependency:

| OS      | Extra `gpui_platform` features | What they enable                      |
| ------- | ------------------------------ | ------------------------------------- |
| macOS   | `font-kit`                     | Text glyph rendering                  |
| Windows | None                           | Win32, Direct3D 11, and DirectWrite   |
| Linux   | `wayland`, `x11`, or both       | Windows on the chosen display servers |
| FreeBSD | `wayland`, `x11`, or both       | Windows on the chosen display servers |

`gpui_platform` enables `image` and `multithreaded` by default. `image` forwards
to `gpui/image`. `multithreaded` affects only WebAssembly builds.

On Linux and FreeBSD, the `gpui` dependency can show `wayland` and `x11` in
Cargo's feature tree even when neither display backend is compiled. To see
which display backends your app builds, inspect the backend crate:

```sh
cargo tree -e features -i gpui_platform_linux
```

Optional features:

- `inspector` enables GPUI's element inspector.
- `test-support` enables GPUI's testing APIs.

## Verify the installation {#verify-the-installation}

Use the [Quick Start example](./quick-start.md#write-main) in your project. Run
`cargo run` from your project folder and check that a window opens and displays
text.
