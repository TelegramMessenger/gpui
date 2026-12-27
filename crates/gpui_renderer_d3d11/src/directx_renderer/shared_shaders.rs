use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

use anyhow::Result;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11PixelShader, ID3D11VertexShader};

use super::{
    create_fragment_shader, create_vertex_shader,
    effect::EffectShaders,
    shader_resources::{ShaderModule, ShaderStage, shader_bytes},
};

/// The shaders created on one device, for all renderers that use it.
///
/// The driver translates a shader for the GPU when something is first drawn with it, and does so
/// again for another shader object with the same bytecode.
#[derive(Default)]
pub(crate) struct SharedShaders {
    scene: Mutex<HashMap<ShaderModule, (ID3D11VertexShader, ID3D11PixelShader)>>,
    effects: Mutex<EffectShaders>,
}

impl SharedShaders {
    pub(super) fn scene(
        &self,
        device: &ID3D11Device,
        module: ShaderModule,
    ) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
        let mut scene = self.scene.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(shaders) = scene.get(&module) {
            return Ok(shaders.clone());
        }
        let shaders = (
            create_vertex_shader(device, shader_bytes(module, ShaderStage::Vertex)?)?,
            create_fragment_shader(device, shader_bytes(module, ShaderStage::Fragment)?)?,
        );
        scene.insert(module, shaders.clone());
        Ok(shaders)
    }

    pub(super) fn effects(&self) -> MutexGuard<'_, EffectShaders> {
        self.effects.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
