#![doc = include_str!("../README.md")]

mod cosmic_text_system;
mod wgpu_atlas;
#[cfg(all(test, target_os = "linux"))]
mod wgpu_atlas_memory_tests;
mod wgpu_context;
mod wgpu_renderer;

pub use cosmic_text_system::*;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
#[cfg(all(not(target_family = "wasm"), any(test, feature = "headless-renderer")))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
