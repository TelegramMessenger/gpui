use super::*;
use anyhow::{anyhow, bail, ensure};
use gpui::{
    EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage, EffectShader,
    EffectStep, EffectTarget, EffectTexture, PlacedEffect, effect_scissor,
};
use naga::{ShaderStage as Stage, back::hlsl, valid};
use std::{
    collections::HashMap,
    ffi::CString,
    mem::size_of_val,
    rc::{Rc, Weak},
};
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, D3D_SRV_DIMENSION_TEXTURE2D,
            D3D11_SRV_DIMENSION_BUFFEREX, Fxc::D3DCompile, ID3DBlob,
        },
        Direct3D11::*,
        Dxgi::Common::*,
    },
    core::{PCSTR, s},
};

pub(super) struct Effects {
    modules: HashMap<*const u8, Result<Module>>,
    images: HashMap<*const EffectImage, (Weak<EffectImage>, Texture)>,
    snapshot: Option<Surface>,
    pool: Vec<(Texture, u64)>,
    frame: u64,
    buffers: HashMap<Slot, Buffer>,
    blend: ID3D11BlendState,
    no_depth: ID3D11DepthStencilState,
}

struct Module {
    module: naga::Module,
    info: valid::ModuleInfo,
    code: String,
    entries: HashMap<String, (Stage, String)>,
    shaders: HashMap<ShaderKey, Result<Shader>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ShaderKey {
    Vertex {
        vertex: &'static str,
        fragment: &'static str,
    },
    Pixel(&'static str),
    Compute(&'static str),
}

#[derive(Clone)]
enum Shader {
    Vertex(ID3D11VertexShader),
    Pixel(ID3D11PixelShader),
    Compute(ID3D11ComputeShader),
}

impl Module {
    fn new(shader: EffectShader) -> Result<Self> {
        let module = naga::front::wgsl::parse_str(shader.source)
            .map_err(|e| anyhow!("{}", e.emit_to_string(shader.source)))?;
        let info = valid::Validator::new(
            valid::ValidationFlags::all(),
            valid::Capabilities::default(),
        )
        .validate(&module)
        .map_err(|e| anyhow!("{}", e.emit_to_string(shader.source)))?;
        let (code, names) = Self::translate(&module, &info, None)?;
        let entries = module
            .entry_points
            .iter()
            .zip(names)
            .map(|(ep, name)| (ep.name.clone(), (ep.stage, name)))
            .collect();
        Ok(Self {
            module,
            info,
            code,
            entries,
            shaders: HashMap::new(),
        })
    }

    fn translate(
        module: &naga::Module,
        info: &valid::ModuleInfo,
        draw: Option<(&str, &str)>,
    ) -> Result<(String, Vec<String>)> {
        let options = hlsl::Options {
            shader_model: hlsl::ShaderModel::V5_0,
            force_loop_bounding: false,
            zero_initialize_workgroup_memory: false,
            ..Default::default()
        };
        let mut code = String::new();
        let mut pipeline = hlsl::PipelineOptions::default();
        let fragment = if let Some((vertex, fragment)) = draw {
            // D3D11 links by register, so only emit outputs consumed by this fragment.
            pipeline.entry_point = Some((Stage::Vertex, vertex.to_owned()));
            Some(
                hlsl::FragmentEntryPoint::new(module, fragment)
                    .context("missing fragment entry")?,
            )
        } else {
            None
        };
        let reflection = hlsl::Writer::new(&mut code, &options, &pipeline).write(
            module,
            info,
            fragment.as_ref(),
        )?;
        let names = reflection
            .entry_point_names
            .into_iter()
            .collect::<Result<_, _>>()?;
        Ok((lower_sm5_samplers(&code)?, names))
    }

    fn shader(&mut self, device: &ID3D11Device, key: ShaderKey) -> Result<Shader> {
        let (stage, entry) = match key {
            ShaderKey::Vertex { vertex, .. } => (Stage::Vertex, vertex),
            ShaderKey::Pixel(fragment) => (Stage::Fragment, fragment),
            ShaderKey::Compute(entry) => (Stage::Compute, entry),
        };
        self.shaders
            .entry(key)
            .or_insert_with(|| {
                if let ShaderKey::Vertex { vertex, fragment } = key {
                    let (code, names) =
                        Self::translate(&self.module, &self.info, Some((vertex, fragment)))?;
                    let name = names.first().context("missing vertex entry")?;
                    return Self::compile(device, stage, name, &code);
                }
                let (actual, name) = self.entries.get(entry).context("missing shader entry")?;
                ensure!(*actual == stage, "wrong shader stage for {entry}");
                Self::compile(device, stage, name, &self.code)
            })
            .as_ref()
            .cloned()
            .map_err(|e| anyhow!("{entry}: {e:#}"))
    }

    fn compile(
        device: &ID3D11Device,
        stage: Stage,
        reflected_name: &str,
        code: &str,
    ) -> Result<Shader> {
        let model = match stage {
            Stage::Vertex => s!("vs_5_0"),
            Stage::Fragment => s!("ps_5_0"),
            Stage::Compute => s!("cs_5_0"),
            _ => bail!("unsupported shader stage"),
        };
        let name = CString::new(reflected_name)?;
        let mut blob = None;
        let mut errors = None;
        // SAFETY: Naga produced the HLSL source and the output blobs are owned by D3D11.
        let compile_result = unsafe {
            D3DCompile(
                code.as_ptr().cast(),
                code.len(),
                None,
                None,
                None,
                PCSTR(name.as_ptr().cast()),
                model,
                0,
                0,
                &mut blob,
                Some(&mut errors),
            )
        };
        fn bytes(blob: &ID3DBlob) -> &[u8] {
            // SAFETY: the slice borrows the live compiler blob and spans only its byte count.
            unsafe { slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
        }
        if let Err(error) = compile_result {
            let message = errors
                .as_ref()
                .map(|blob| String::from_utf8_lossy(bytes(blob)));
            bail!("{reflected_name}: {message:?} ({error})");
        }
        let blob = blob.context("no shader")?;
        let bytes = bytes(&blob);
        match stage {
            Stage::Vertex => Ok(Shader::Vertex(create_vertex_shader(device, bytes)?)),
            Stage::Fragment => Ok(Shader::Pixel(create_fragment_shader(device, bytes)?)),
            Stage::Compute => {
                let mut cs = None;
                // SAFETY: the bytecode came from D3DCompile for this live device.
                unsafe { device.CreateComputeShader(bytes, None, Some(&mut cs))? };
                Ok(Shader::Compute(cs.context("no compute shader")?))
            }
            _ => bail!("unsupported shader stage"),
        }
    }
}

fn effect_format(format: EffectFormat) -> DXGI_FORMAT {
    match format {
        EffectFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        EffectFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
        EffectFormat::R32Float => DXGI_FORMAT_R32_FLOAT,
        EffectFormat::R8Unorm => DXGI_FORMAT_R8_UNORM,
    }
}

// Naga emits sampler heaps even for SM 5.0. FXC needs individual sampler registers.
fn lower_sm5_samplers(code: &str) -> Result<String> {
    let mut output = String::with_capacity(code.len());
    for line in code.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("SamplerState nagaSamplerHeap[")
            || trimmed.starts_with("SamplerComparisonState nagaComparisonSamplerHeap[")
            || trimmed.starts_with("StructuredBuffer<uint> nagaGroup0SamplerIndexArray ")
        {
            continue;
        }
        if let Some((name, slot)) = trimmed
            .strip_prefix("static const SamplerState ")
            .and_then(|s| s.strip_suffix("]];"))
            .and_then(|s| s.split_once(" = nagaSamplerHeap[nagaGroup0SamplerIndexArray["))
        {
            let slot: u32 = slot.parse()?;
            output.push_str(&format!("SamplerState {name} : register(s{slot});"));
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    ensure!(
        !output.contains("nagaSamplerHeap")
            && !output.contains("nagaComparisonSamplerHeap")
            && !output.contains("nagaGroup"),
        "unsupported SM 5.0 sampler binding"
    );
    Ok(output)
}

struct Surface {
    raw: ID3D11Texture2D,
    view: Option<ID3D11ShaderResourceView>,
}

impl Surface {
    fn new(
        device: &ID3D11Device,
        size: [u32; 2],
        format: DXGI_FORMAT,
        mip_levels: u32,
        writable: bool,
    ) -> Result<Self> {
        let mut flags = D3D11_BIND_SHADER_RESOURCE;
        if writable {
            flags |= D3D11_BIND_RENDER_TARGET | D3D11_BIND_UNORDERED_ACCESS;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size[0],
            Height: size[1],
            MipLevels: mip_levels,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: flags.0 as u32,
            ..Default::default()
        };
        let mut raw = None;
        // SAFETY: `desc` is a valid D3D11 texture descriptor and the output belongs to this live device.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut raw))? };
        let raw = raw.context("creating effect texture returned no texture")?;
        let mut view = None;
        // SAFETY: `raw` is a live texture created by `device`; the output slot is valid.
        unsafe { device.CreateShaderResourceView(&raw, None, Some(&mut view))? };
        Ok(Self { raw, view })
    }
}

struct Mip {
    size: [u32; 2],
    view: Option<ID3D11ShaderResourceView>,
    rtv: Option<ID3D11RenderTargetView>,
    uav: Option<ID3D11UnorderedAccessView>,
}

struct Texture {
    desc: EffectTexture,
    surface: Surface,
    mips: Vec<Mip>,
    bytes: u64,
}

impl Texture {
    fn new(device: &ID3D11Device, desc: EffectTexture) -> Result<Self> {
        let EffectTexture {
            size: [w, h],
            format,
            mip_levels,
        } = desc;
        ensure!(
            w > 0 && h > 0 && (1..=w.max(h).ilog2() + 1).contains(&mip_levels),
            "invalid effect dimensions or mip count"
        );
        let writable = format != EffectFormat::R8Unorm;
        let format = effect_format(format);
        let surface = Surface::new(device, desc.size, format, mip_levels, writable)?;
        let mut bytes = 0;
        let mut mips = Vec::with_capacity(mip_levels as usize);
        let raw = &surface.raw;
        for mip in 0..mip_levels {
            let size = [(w >> mip).max(1), (h >> mip).max(1)];
            bytes +=
                u64::from(size[0]) * u64::from(size[1]) * u64::from(desc.format.bytes_per_texel());
            let srv = if mip_levels == 1 {
                surface.view.clone()
            } else {
                let mut srv = None;
                let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: mip,
                            MipLevels: 1,
                        },
                    },
                };
                // SAFETY: `srv_desc` addresses one valid mip of `raw`, created by this device.
                unsafe { device.CreateShaderResourceView(raw, Some(&srv_desc), Some(&mut srv))? };
                srv
            };
            let mut rtv = None;
            let mut uav = None;
            if writable {
                let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_RTV { MipSlice: mip },
                    },
                };
                // SAFETY: `rtv_desc` addresses one writable mip of `raw`, created by this device.
                unsafe { device.CreateRenderTargetView(raw, Some(&rtv_desc), Some(&mut rtv))? };

                let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_UAV { MipSlice: mip },
                    },
                };
                // SAFETY: `uav_desc` addresses one writable mip of `raw`, created by this device.
                unsafe { device.CreateUnorderedAccessView(raw, Some(&uav_desc), Some(&mut uav))? };
            }
            mips.push(Mip {
                size,
                view: srv,
                rtv,
                uav,
            });
        }
        Ok(Self {
            desc,
            surface,
            mips,
            bytes,
        })
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Slot {
    Uniform(u32),
    Storage(u32),
    Indices,
}

struct Buffer {
    capacity: usize,
    buffer: ID3D11Buffer,
    view: Option<ID3D11ShaderResourceView>,
}

impl Buffer {
    fn new(device: &ID3D11Device, slot: Slot, bytes: usize) -> Result<Self> {
        let mut view = None;
        let (bind, flags) = match slot {
            Slot::Uniform(_) => {
                let capacity = bytes.next_multiple_of(16);
                let buffer =
                    create_constant_buffer(device, capacity)?.context("missing constant buffer")?;
                return Ok(Self {
                    capacity,
                    buffer,
                    view,
                });
            }
            Slot::Storage(_) => (
                D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0,
            ),
            Slot::Indices => (D3D11_BIND_INDEX_BUFFER, 0),
        };
        let capacity = bytes;
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: capacity.try_into()?,
            Usage: D3D11_USAGE_DYNAMIC,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            BindFlags: bind.0 as u32,
            MiscFlags: flags as u32,
            StructureByteStride: 0,
        };
        let mut buffer = None;
        // SAFETY: the dynamic buffer descriptor needs no initial data.
        unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer))? };
        let buffer = buffer.context("missing dynamic buffer")?;
        if matches!(slot, Slot::Storage(_)) {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    BufferEx: D3D11_BUFFEREX_SRV {
                        FirstElement: 0,
                        NumElements: (bytes / 4) as u32,
                        Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                    },
                },
            };
            // SAFETY: `desc` is a valid raw view of the live storage buffer.
            unsafe { device.CreateShaderResourceView(&buffer, Some(&desc), Some(&mut view))? };
        }
        Ok(Self {
            capacity,
            buffer,
            view,
        })
    }
}

const POOL_BYTES: u64 = 128 << 20;
const IDLE_FRAMES: u64 = 2;

pub(super) struct Pass<'a> {
    pub(super) device: &'a ID3D11Device,
    pub(super) cx: &'a ID3D11DeviceContext,
    pub(super) frame: &'a DirectXResources,
    pub(super) size: [u32; 2],
    pub(super) placed: &'a PlacedEffect,
    pub(super) globals: &'a DirectXGlobalElements,
}

enum Command {
    Compute {
        cs: ID3D11ComputeShader,
        groups: [u32; 2],
        slot: u32,
        target: Option<ID3D11UnorderedAccessView>,
    },
    Draw {
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        target: ID3D11RenderTargetView,
        size: [u32; 2],
        scissor: RECT,
        blend: EffectBlend,
        vertices: Range<u32>,
        clear: bool,
    },
}

impl Effects {
    pub(super) fn new(device: &ID3D11Device) -> Result<Self> {
        Ok(Self {
            modules: HashMap::new(),
            images: HashMap::new(),
            snapshot: None,
            pool: Vec::new(),
            frame: 0,
            buffers: HashMap::new(),
            blend: create_blend_state(device, D3D11_BLEND_ONE)?,
            no_depth: create_depth_stencil_state(device, None)?,
        })
    }

    pub(super) fn begin_frame(&mut self, active: bool) {
        self.frame += 1;
        self.images.retain(|_, (image, _)| image.strong_count() > 0);
        self.pool
            .retain(|(_, last)| self.frame - *last <= IDLE_FRAMES);
        if !active {
            self.discard_frame();
        }
    }

    pub(super) fn discard_frame(&mut self) {
        self.snapshot = None;
    }

    fn reserve(&mut self, device: &ID3D11Device, slot: Slot, bytes: usize) -> Result<()> {
        ensure!(bytes > 0, "empty effect buffer");
        if self
            .buffers
            .get(&slot)
            .is_none_or(|old| old.capacity < bytes)
        {
            self.buffers.insert(slot, Buffer::new(device, slot, bytes)?);
        }
        Ok(())
    }

    fn module(&mut self, shader: EffectShader) -> Result<&mut Module> {
        self.modules
            .entry(shader.source.as_ptr())
            .or_insert_with(|| Module::new(shader))
            .as_mut()
            .map_err(|e| anyhow!("{}: {e:#}", shader.label))
    }

    fn image(&mut self, p: &Pass, image: &Rc<EffectImage>) -> Result<()> {
        let key = Rc::as_ptr(image);
        if self.images.contains_key(&key) {
            return Ok(());
        }
        let desc = image.texture;
        let texture = Texture::new(p.device, desc)?;
        match &image.contents {
            EffectContents::Pixels(data) => {
                let pitch = desc.size[0] * desc.format.bytes_per_texel();
                ensure!(
                    data.len() == pitch as usize * desc.size[1] as usize,
                    "invalid image length"
                );
                // SAFETY: data covers the entire top mip with tightly packed rows.
                unsafe {
                    p.cx.UpdateSubresource(
                        &texture.surface.raw,
                        0,
                        None,
                        data.as_ptr().cast(),
                        pitch,
                        0,
                    )
                };
            }
            EffectContents::Steps { textures, steps } => {
                ensure!(
                    desc.format != EffectFormat::R8Unorm
                        && steps.iter().all(|s| !s.reads_frame()
                            && !matches!(s.target(), EffectTarget::Frame | EffectTarget::Kept)),
                    "invalid effect image steps"
                );
                self.run(p, textures, steps, Some(&texture))?;
            }
            EffectContents::Kept => ensure!(
                desc.mip_levels == 1 && desc.format != EffectFormat::R8Unorm,
                "invalid kept image"
            ),
        }
        self.images.insert(key, (Rc::downgrade(image), texture));
        Ok(())
    }

    fn prepare(
        &mut self,
        p: &Pass,
        step: &EffectStep,
        textures: &[Texture],
        image: Option<&Texture>,
    ) -> Result<Option<Command>> {
        let target = step.target();
        let texture = |i: usize| textures.get(i).context("invalid texture index");
        let destination = match target {
            EffectTarget::Texture { index, mip } => Some(
                texture(index)?
                    .mips
                    .get(mip as usize)
                    .context("invalid target mip")?,
            ),
            EffectTarget::Image => Some(&image.context("not drawing an image")?.mips[0]),
            EffectTarget::Frame => None,
            EffectTarget::Kept => {
                let kept = step.kept_image().context("missing kept draw target")?;
                self.image(p, kept)?;
                Some(&self.images[&Rc::as_ptr(kept)].1.mips[0])
            }
        };
        let mut command = match step {
            EffectStep::Compute {
                shader,
                entry,
                workgroups,
                ..
            } => {
                if workgroups.contains(&0) {
                    return Ok(None);
                }
                ensure!(
                    workgroups.iter().all(|&n| n <= 65535),
                    "too many workgroups"
                );
                let uav = destination
                    .and_then(|m| m.uav.clone())
                    .context("invalid compute target")?;
                let Shader::Compute(cs) = self
                    .module(*shader)?
                    .shader(p.device, ShaderKey::Compute(entry))?
                else {
                    bail!("expected compute shader")
                };
                Command::Compute {
                    cs,
                    groups: *workgroups,
                    slot: 0,
                    target: Some(uav),
                }
            }
            EffectStep::Draw {
                shader,
                vertex,
                fragment,
                vertices,
                area,
                blend,
                ..
            } => {
                if vertices.is_empty() {
                    return Ok(None);
                }
                let (size, rtv) = match destination {
                    None => (p.size, &p.frame.render_target_view),
                    Some(mip) => (mip.size, &mip.rtv),
                };
                let rtv = rtv.clone().context("invalid draw target")?;
                let [w, h] = size;
                let [x, y, sw, sh] = if let Some(area) = area {
                    let clip = (target == EffectTarget::Frame).then_some(&p.placed.clip);
                    let Some(rect) = effect_scissor(*area, clip, w, h) else {
                        return Ok(None);
                    };
                    rect
                } else {
                    ensure!(target != EffectTarget::Frame, "frame draw requires an area");
                    [0, 0, w, h]
                };
                if vertices.start != 0 {
                    self.reserve(p.device, Slot::Indices, vertices.len() * 4)?;
                }
                let module = self.module(*shader)?;
                let Shader::Vertex(vs) =
                    module.shader(p.device, ShaderKey::Vertex { vertex, fragment })?
                else {
                    bail!("expected vertex shader")
                };
                let Shader::Pixel(ps) = module.shader(p.device, ShaderKey::Pixel(fragment))? else {
                    bail!("expected pixel shader")
                };
                Command::Draw {
                    vs,
                    ps,
                    target: rtv,
                    size,
                    scissor: RECT {
                        left: x as i32,
                        top: y as i32,
                        right: (x + sw) as i32,
                        bottom: (y + sh) as i32,
                    },
                    blend: *blend,
                    vertices: vertices.clone(),
                    clear: area.is_none(),
                }
            }
        };
        ensure!(step.resources().len() <= 128, "too many effect bindings");
        let mut output = None;
        for (slot, binding) in step.resources().iter().enumerate() {
            let slot = slot as u32;
            match binding {
                EffectBinding::Frame => {
                    if self.snapshot.is_none() {
                        self.snapshot = Some(Surface::new(
                            p.device,
                            p.size,
                            RENDER_TARGET_FORMAT,
                            1,
                            false,
                        )?);
                    }
                }
                EffectBinding::Texture(i) => {
                    texture(*i)?;
                    ensure!(
                        !matches!(target, EffectTarget::Texture { index, .. } if index == *i),
                        "reading the draw target"
                    );
                }
                EffectBinding::TextureMip(i, m) => {
                    ensure!(
                        *m < texture(*i)?.desc.mip_levels
                            && target != (EffectTarget::Texture { index: *i, mip: *m }),
                        "unreadable mip"
                    );
                }
                EffectBinding::Image(src) => {
                    ensure!(
                        !step.kept_image().is_some_and(|dst| Rc::ptr_eq(src, dst)),
                        "reading the kept target"
                    );
                    self.image(p, src)?;
                }
                EffectBinding::Storage(data) => {
                    self.reserve(p.device, Slot::Storage(slot), size_of_val(&**data))?
                }
                EffectBinding::Uniform(data) => {
                    ensure!(slot < 14, "invalid uniform slot");
                    self.reserve(p.device, Slot::Uniform(slot), size_of_val(&**data))?;
                }
                EffectBinding::LinearSampler => ensure!(slot < 16, "invalid sampler slot"),
                EffectBinding::Target => {
                    ensure!(slot < 8 && output.is_none(), "invalid target slot");
                    output = Some(slot);
                }
            }
        }
        match &mut command {
            Command::Compute { slot, .. } => *slot = output.context("missing compute output")?,
            Command::Draw { .. } => ensure!(output.is_none(), "draw with storage target"),
        }
        Ok(Some(command))
    }

    fn execute(
        &self,
        p: &Pass,
        textures: &[Texture],
        step: &EffectStep,
        command: &Command,
    ) -> Result<()> {
        let cx = p.cx;
        let compute = matches!(command, Command::Compute { .. });
        for (slot, binding) in step.resources().iter().enumerate() {
            let slot = slot as u32;
            let view = match binding {
                EffectBinding::Texture(i) => &textures[*i].surface.view,
                EffectBinding::TextureMip(i, mip) => &textures[*i].mips[*mip as usize].view,
                EffectBinding::Frame => {
                    &self
                        .snapshot
                        .as_ref()
                        .context("missing frame snapshot")?
                        .view
                }
                EffectBinding::Image(src) => &self.images[&Rc::as_ptr(src)].1.surface.view,
                EffectBinding::Storage(data) => {
                    let buffer = &self.buffers[&Slot::Storage(slot)];
                    update_buffer(cx, &buffer.buffer, data)?;
                    &buffer.view
                }
                EffectBinding::Uniform(data) => {
                    let buffer = &self.buffers[&Slot::Uniform(slot)].buffer;
                    update_buffer(cx, buffer, data)?;
                    let buffers = [Some(buffer.clone())];
                    // SAFETY: prepare reserved a constant buffer for this slot on this device.
                    unsafe {
                        if compute {
                            cx.CSSetConstantBuffers(slot, Some(&buffers));
                        } else {
                            cx.VSSetConstantBuffers(slot, Some(&buffers));
                            cx.PSSetConstantBuffers(slot, Some(&buffers));
                        }
                    }
                    continue;
                }
                EffectBinding::LinearSampler => {
                    let samplers = Some(slice::from_ref(&p.globals.sampler));
                    // SAFETY: the scene sampler and its slice outlive these calls.
                    unsafe {
                        if compute {
                            cx.CSSetSamplers(slot, samplers);
                        } else {
                            cx.VSSetSamplers(slot, samplers);
                            cx.PSSetSamplers(slot, samplers);
                        }
                    }
                    continue;
                }
                EffectBinding::Target => continue,
            };
            let views = Some(slice::from_ref(view));
            // SAFETY: the step keeps the view alive and prepare excluded output aliasing.
            unsafe {
                if compute {
                    cx.CSSetShaderResources(slot, views);
                } else {
                    cx.VSSetShaderResources(slot, views);
                    cx.PSSetShaderResources(slot, views);
                }
            }
        }
        match command {
            Command::Compute {
                cs,
                groups,
                slot,
                target,
            } => {
                // SAFETY: target points to the one live UAV for the selected mip.
                unsafe {
                    cx.CSSetShader(cs, None);
                    cx.CSSetUnorderedAccessViews(*slot, 1, Some(target), None);
                    cx.Dispatch(groups[0], groups[1], 1);
                }
            }
            Command::Draw {
                vs,
                ps,
                target,
                size,
                scissor,
                blend,
                vertices,
                clear,
            } => {
                let indices = if vertices.start == 0 {
                    None
                } else {
                    // Draw's StartVertexLocation doesn't offset SV_VertexID.
                    let buffer = &self.buffers[&Slot::Indices].buffer;
                    update_buffer(cx, buffer, &vertices.clone().collect::<Vec<_>>())?;
                    Some(buffer)
                };
                let count = vertices.end - vertices.start;
                set_viewport(cx, size[0] as f32, size[1] as f32);
                // SAFETY: all states and views belong to this context's device. The index
                // buffer, when present, contains exactly the requested sequence of u32s.
                unsafe {
                    if *clear {
                        cx.ClearRenderTargetView(target, &[0.; 4]);
                    }
                    cx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                    cx.OMSetDepthStencilState(&self.no_depth, 0);
                    cx.OMSetBlendState(
                        (*blend == EffectBlend::SourceOver).then_some(&self.blend),
                        None,
                        u32::MAX,
                    );
                    cx.RSSetState(&p.globals.rasterizer);
                    cx.RSSetScissorRects(Some(slice::from_ref(scissor)));
                    cx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                    cx.VSSetShader(vs, None);
                    cx.PSSetShader(ps, None);
                    if let Some(buffer) = indices {
                        cx.IASetIndexBuffer(Some(buffer), DXGI_FORMAT_R32_UINT, 0);
                        cx.DrawIndexed(count, 0, 0);
                    } else {
                        cx.Draw(count, 0);
                    }
                }
            }
        }
        Ok(())
    }

    fn unbind(cx: &ID3D11DeviceContext, count: usize) {
        let views = &[const { None }; 128][..count];
        let constants = &[const { None }; 14][..count.min(14)];
        let samplers = &[const { None }; 16][..count.min(16)];
        // SAFETY: the slices of null views cover the slots used by the step.
        unsafe {
            cx.OMSetRenderTargets(None, None);
            cx.VSSetShaderResources(0, Some(views));
            cx.PSSetShaderResources(0, Some(views));
            cx.CSSetShaderResources(0, Some(views));
            cx.VSSetConstantBuffers(0, Some(constants));
            cx.PSSetConstantBuffers(0, Some(constants));
            cx.CSSetConstantBuffers(0, Some(constants));
            cx.VSSetSamplers(0, Some(samplers));
            cx.PSSetSamplers(0, Some(samplers));
            cx.CSSetSamplers(0, Some(samplers));
            cx.CSSetUnorderedAccessViews(0, 8, Some([const { None }; 8].as_ptr()), None);
            cx.CSSetShader(None, None);
            cx.IASetIndexBuffer(None, DXGI_FORMAT_R32_UINT, 0);
        }
    }

    pub(super) fn draw(&mut self, p: &Pass) -> Result<()> {
        let effect = &p.placed.effect;
        if effect.steps.is_empty()
            || effect_scissor(effect.bounds, None, p.size[0], p.size[1]).is_none()
        {
            return Ok(());
        }
        self.run(p, &effect.textures, &effect.steps, None)
    }

    fn run(
        &mut self,
        p: &Pass,
        descs: &[EffectTexture],
        steps: &[EffectStep],
        image: Option<&Texture>,
    ) -> Result<()> {
        let mut textures = Vec::with_capacity(descs.len());
        let result = (|| -> Result<()> {
            for &desc in descs {
                textures.push(match self.pool.iter().position(|(t, _)| t.desc == desc) {
                    Some(i) => self.pool.swap_remove(i).0,
                    None => Texture::new(p.device, desc)?,
                });
            }
            // Resolve every shader, resource and nested image before touching the frame.
            let mut commands = Vec::with_capacity(steps.len());
            for step in steps {
                if let Some(command) = self.prepare(p, step, &textures, image)? {
                    commands.push((step, command));
                }
            }
            let mut stale = Some(p.placed.effect.bounds);
            for (step, command) in commands {
                if step.reads_frame()
                    && let Some(bounds) = stale.take()
                    && let Some([x, y, w, h]) = effect_scissor(bounds, None, p.size[0], p.size[1])
                {
                    let source = p.frame.render_target.as_ref().context("missing frame")?;
                    let snapshot = self.snapshot.as_ref().context("missing frame snapshot")?;
                    let dest = &snapshot.raw;
                    let rect = D3D11_BOX {
                        left: x,
                        top: y,
                        right: x + w,
                        bottom: y + h,
                        front: 0,
                        back: 1,
                    };
                    // SAFETY: the read rectangle fits both same-size, unbound textures.
                    unsafe {
                        p.cx.CopySubresourceRegion(dest, 0, x, y, 0, source, 0, Some(&rect))
                    };
                }
                let result = self.execute(p, &textures, step, &command);
                Self::unbind(p.cx, step.resources().len());
                result?;
                if let EffectStep::Draw {
                    target: EffectTarget::Frame,
                    area: Some(area),
                    ..
                } = step
                {
                    stale = Some(stale.map_or(*area, |old| old.union(area)));
                }
            }
            Ok(())
        })();
        self.pool
            .extend(textures.into_iter().map(|t| (t, self.frame)));
        let mut bytes = self.pool.iter().map(|(t, _)| t.bytes).sum::<u64>();
        while bytes > POOL_BYTES {
            let Some((i, _)) = self
                .pool
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, last))| last)
            else {
                break;
            };
            bytes -= self.pool.swap_remove(i).0.bytes;
        }
        result
    }
}
