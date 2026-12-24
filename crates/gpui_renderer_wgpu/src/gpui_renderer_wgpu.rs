#![doc = include_str!("../README.md")]

mod cosmic_text_system;
mod paint_graph;
mod wgpu_atlas;
mod wgpu_context;
mod wgpu_renderer;
#[cfg(test)]
mod surface_size_tests;

pub use cosmic_text_system::*;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
#[cfg(all(not(target_family = "wasm"), any(test, feature = "headless-renderer")))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
