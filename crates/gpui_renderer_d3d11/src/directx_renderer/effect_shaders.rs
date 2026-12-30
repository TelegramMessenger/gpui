//! Translates the WGSL of backdrop effects to HLSL and compiles it on other threads.
//!
//! Every window of the process shares the results. They don't belong to a device, so they outlive a lost one.

use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet, VecDeque},
    ffi::{CStr, CString, c_void},
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result};
use gpui::{EffectBuild, EffectEntryPoints, EffectPrograms, EffectSource, EffectState};
use naga::back::hlsl;
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        Graphics::Direct3D::ID3DBlob,
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::{HRESULT, HSTRING, PCSTR, s},
};

use super::shader_cache::ShaderCache;

/// The constant buffer that says at which vertex a draw starts, which `SV_VertexID` leaves out.
pub(super) const CONSTANTS_SLOT: u32 = 13;

/// Windows' own HLSL compiler, in the system's folder.
pub(super) const COMPILER_LIBRARY: &str = "d3dcompiler_47.dll";
pub(super) const COMPILE_FLAGS: u32 = 0;

/// What a step runs. The key of the source stands for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Program {
    pub(super) source: usize,
    entry_points: EffectEntryPoints,
}

impl Program {
    pub(super) fn new(source: &EffectSource, entry_points: EffectEntryPoints) -> Self {
        Self {
            source: source.key(),
            entry_points,
        }
    }
}

/// Compiled shaders, in the order of [`EffectEntryPoints`].
pub(super) type Bytecode = Vec<Vec<u8>>;
type Compiled = Arc<Result<Bytecode, String>>;

/// Compiles programs, each one once.
pub(super) struct Compiler {
    state: Mutex<State>,
    finished: Condvar,
    has_generated: AtomicBool,
    cache_directory: OnceLock<PathBuf>,
    /// `None` if the directory can't be used.
    cache: OnceLock<Option<ShaderCache>>,
}

struct State {
    /// `None` until it is compiled.
    programs: Option<HashMap<Program, Option<Compiled>>>,
    /// The generated shaders in `programs`.
    generated: Option<EffectPrograms>,
    queue: VecDeque<(Program, EffectSource)>,
    /// Programs that a frame needs and that aren't compiled yet. The rest of the queue is prepared for later.
    needed: Option<HashSet<Program>>,
    /// Programs whose compilation an [`EffectBuild`] waits for.
    awaited: Option<HashSet<Program>>,
    workers: usize,
    /// Called when no needed program is left to compile.
    waiting: Vec<Box<dyn FnOnce() + Send>>,
}

pub(super) static COMPILER: Compiler = Compiler::new();

impl Compiler {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                programs: None,
                generated: None,
                queue: VecDeque::new(),
                needed: None,
                awaited: None,
                workers: 0,
                waiting: Vec::new(),
            }),
            finished: Condvar::new(),
            has_generated: AtomicBool::new(false),
            cache_directory: OnceLock::new(),
            cache: OnceLock::new(),
        }
    }

    /// Has the shaders that are compiled from now on kept in `directory`.
    pub(super) fn set_cache_directory(&self, directory: PathBuf) {
        let kept_in = self.cache_directory.get_or_init(|| directory.clone());
        if *kept_in != directory {
            log::warn!("compiled shaders are already kept in {kept_in:?}");
        }
    }

    fn cache(&self) -> Option<&ShaderCache> {
        let directory = self.cache_directory.get()?;
        let open = || {
            ShaderCache::open(directory)
                .inspect_err(|error| {
                    log::warn!("can't keep compiled shaders in {directory:?}: {error:#}");
                })
                .ok()
        };
        self.cache.get_or_init(open).as_ref()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has a program compiled after the ones asked for before it.
    pub(super) fn prepare(&'static self, program: Program, source: &EffectSource) {
        let mut state = self.state();
        let programs = state.programs.get_or_insert_default();
        if programs.contains_key(&program) {
            return;
        }
        programs.insert(program, None);
        if matches!(source, EffectSource::Program(_)) {
            self.has_generated.store(true, Ordering::Release);
            state.generated.get_or_insert_default().watch(source);
        }
        state.queue.push_back((program, source.clone()));
        self.start_worker(state);
    }

    /// Whether all of `wanted` is compiled. If not, has the rest compiled, and returns how to wait for the part of it
    /// that nobody waits for.
    pub(super) fn build(
        &'static self,
        wanted: &[(EffectSource, EffectEntryPoints)],
    ) -> (EffectState, Option<EffectBuild>) {
        let mut missing = Vec::new();
        for (source, entry_points) in wanted {
            let program = Program::new(source, *entry_points);
            let state = self.state();
            match state.programs.as_ref().and_then(|all| all.get(&program)) {
                Some(Some(compiled)) => {
                    if let Err(error) = &**compiled {
                        return (EffectState::Failed(error.into()), None);
                    }
                }
                Some(None) | None => missing.push((program, source)),
            }
        }
        if missing.is_empty() {
            return (EffectState::Ready, None);
        }
        for (program, source) in &missing {
            self.prepare(*program, source);
        }
        let mut state = self.state();
        let awaited = state.awaited.get_or_insert_default();
        let missing: Vec<Program> = missing
            .into_iter()
            .map(|(program, _)| program)
            .filter(|program| awaited.insert(*program))
            .collect();
        if missing.is_empty() {
            return (EffectState::Building, None);
        }
        let wait = move || self.wait_for(&missing);
        (EffectState::Building, Some(Box::new(wait)))
    }

    /// Returns when none of `programs` is left to compile.
    fn wait_for(&self, programs: &[Program]) {
        let mut state = self.state();
        for program in programs {
            while let Some(None) = state.programs.as_ref().and_then(|all| all.get(program)) {
                state = self
                    .finished
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.awaited.get_or_insert_default().remove(program);
        }
    }

    /// Forgets what was compiled from generated shaders that are gone.
    pub(super) fn release_programs(&self) {
        if !self.has_generated.load(Ordering::Acquire) {
            return;
        }
        let State {
            programs: Some(programs),
            generated: Some(generated),
            awaited,
            ..
        } = &mut *self.state()
        else {
            return;
        };
        generated.release(|source| {
            programs.retain(|program, _| program.source != source);
            if let Some(awaited) = awaited {
                awaited.retain(|program| program.source != source);
            }
        });
    }

    /// Returns the compiled program, or has it compiled next and returns `None`.
    pub(super) fn get(&'static self, program: Program, source: &EffectSource) -> Option<Compiled> {
        let mut state = self.state();
        let programs = state.programs.get_or_insert_default();
        match programs.get(&program) {
            Some(Some(compiled)) => return Some(compiled.clone()),
            Some(None) => {
                if state.needed.get_or_insert_default().insert(program)
                    && let Some(place) = state
                        .queue
                        .iter()
                        .position(|(queued, _)| *queued == program)
                    && let Some(queued) = state.queue.remove(place)
                {
                    state.queue.push_front(queued);
                }
                return None;
            }
            None => _ = programs.insert(program, None),
        }
        if matches!(source, EffectSource::Program(_)) {
            self.has_generated.store(true, Ordering::Release);
            state.generated.get_or_insert_default().watch(source);
        }
        state.needed.get_or_insert_default().insert(program);
        state.queue.push_front((program, source.clone()));
        self.start_worker(state);
        None
    }

    /// Whether anything of the shader with this key is kept.
    #[cfg(test)]
    pub(super) fn knows(&self, source: usize) -> bool {
        let state = self.state();
        let mut programs = state.programs.iter().flatten();
        programs.any(|(program, _)| program.source == source)
    }

    fn start_worker(&'static self, mut state: MutexGuard<'_, State>) {
        // Leave some processors to the app.
        let most = std::thread::available_parallelism().map_or(1, |count| count.get() / 2);
        if state.workers < most.clamp(1, 4) {
            state.workers += 1;
            drop(state);
            let worker = std::thread::Builder::new()
                .name("EffectShaders".to_owned())
                .spawn(|| self.work());
            if let Err(error) = worker {
                log::warn!("compiling effect shaders on the drawing thread: {error}");
                self.work();
            }
        }
    }

    /// Returns the compiled program, however long that takes.
    pub(super) fn wait(&'static self, program: Program, source: &EffectSource) -> Compiled {
        if let Some(compiled) = self.get(program, source) {
            return compiled;
        }
        let mut state = self.state();
        loop {
            let compiled = state.programs.as_ref().and_then(|all| all.get(&program));
            if let Some(Some(compiled)) = compiled {
                return compiled.clone();
            }
            state = self
                .finished
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Calls `then` as soon as everything that frames need is compiled, which can be right now.
    pub(super) fn when_ready(&self, then: Box<dyn FnOnce() + Send>) {
        let mut state = self.state();
        if state
            .needed
            .as_ref()
            .is_some_and(|needed| !needed.is_empty())
        {
            state.waiting.push(then);
            return;
        }
        drop(state);
        then();
    }

    fn work(&self) {
        let library = LazyCell::new(|| ShaderLibrary::load().map_err(|error| format!("{error:#}")));
        let compile = |shader: &Translated| match &*library {
            Ok(library) => library.compile(shader),
            Err(error) => Err(anyhow::anyhow!("{error}")),
        };
        let mut state = self.state();
        while let Some((program, source)) = state.queue.pop_front() {
            drop(state);
            let started = Instant::now();
            let compiled = std::panic::catch_unwind(AssertUnwindSafe(|| {
                translate(&source, program.entry_points)?
                    .iter()
                    .map(|shader| match self.cache() {
                        Some(cache) => cache.bytecode(shader, || compile(shader)),
                        None => compile(shader),
                    })
                    .collect::<Result<Bytecode>>()
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the translation panicked")))
            .map_err(|error| format!("{}: {:?}: {error:#}", source.label(), program.entry_points));
            log::debug!(
                "prepared the effect shader {} {:?} in {:?}",
                source.label(),
                program.entry_points,
                started.elapsed()
            );
            state = self.state();
            let programs = state.programs.get_or_insert_default();
            programs.insert(program, Some(Arc::new(compiled)));
            let needed = state.needed.get_or_insert_default();
            let was_last = needed.remove(&program) && needed.is_empty();
            self.finished.notify_all();
            if was_last {
                let waiting = std::mem::take(&mut state.waiting);
                drop(state);
                for then in waiting {
                    then();
                }
                state = self.state();
            }
        }
        state.workers -= 1;
    }
}

type CompileFn = unsafe extern "system" fn(
    source: *const c_void,
    source_size: usize,
    source_name: PCSTR,
    defines: *const c_void,
    include: *mut c_void,
    entry_point: PCSTR,
    target: PCSTR,
    flags: u32,
    effect_flags: u32,
    code: *mut Option<ID3DBlob>,
    errors: *mut Option<ID3DBlob>,
) -> HRESULT;

/// Windows' own HLSL compiler. It is loaded only while there is something to compile, because most apps have no
/// effects and it takes a few megabytes.
struct ShaderLibrary {
    module: HMODULE,
    compile: CompileFn,
}

impl ShaderLibrary {
    fn load() -> Result<Self> {
        // SAFETY: the name is a valid string, and the search is limited to the system's folder.
        let module = unsafe {
            LoadLibraryExW(
                &HSTRING::from(COMPILER_LIBRARY),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .context("loading d3dcompiler_47.dll")?;
        // SAFETY: the module was just loaded and the name is a valid string.
        let Some(compile) = (unsafe { GetProcAddress(module, s!("D3DCompile")) }) else {
            // SAFETY: nothing from the module is in use.
            _ = unsafe { FreeLibrary(module) };
            anyhow::bail!("d3dcompiler_47.dll has no D3DCompile");
        };
        Ok(Self {
            module,
            // SAFETY: this is the documented signature of `D3DCompile`.
            compile: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, CompileFn>(compile)
            },
        })
    }

    fn compile(&self, shader: &Translated) -> Result<Vec<u8>> {
        let entry_point = CString::new(shader.entry_point.as_str())?;
        let mut code = None;
        let mut errors = None;
        // SAFETY: the strings and output slots outlive the call, and null means no name, defines or includes.
        let result = unsafe {
            (self.compile)(
                shader.hlsl.as_ptr().cast(),
                shader.hlsl.len(),
                PCSTR::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                PCSTR(entry_point.as_ptr().cast()),
                PCSTR(shader.target.as_ptr().cast()),
                COMPILE_FLAGS,
                0,
                &mut code,
                &mut errors,
            )
        };
        match code {
            Some(code) if result.is_ok() => Ok(blob_bytes(&code)),
            _ => {
                let errors = errors.map(|errors| blob_bytes(&errors)).unwrap_or_default();
                let errors = String::from_utf8_lossy(&errors);
                anyhow::bail!("{result}: {}", errors.trim_end_matches(['\0', '\n']))
            }
        }
    }
}

impl Drop for ShaderLibrary {
    fn drop(&mut self) {
        // SAFETY: the blobs were copied, so nothing from the module is in use.
        _ = unsafe { FreeLibrary(self.module) };
    }
}

fn blob_bytes(blob: &ID3DBlob) -> Vec<u8> {
    // SAFETY: a blob's pointer is valid for its size for as long as the blob lives.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
    .to_vec()
}

/// What Direct3D's compiler gets.
#[derive(Hash)]
pub(super) struct Translated {
    pub(super) hlsl: String,
    pub(super) entry_point: String,
    pub(super) target: &'static CStr,
}

fn translate(source: &EffectSource, entry_points: EffectEntryPoints) -> Result<Vec<Translated>> {
    let is_generated = matches!(source, EffectSource::Program(_));
    let source = source.wgsl(false);
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|error| anyhow::anyhow!("{}", error.emit_to_string(source)))?;
    let write = |stage, name: &str, next: Option<&hlsl::FragmentEntryPoint<'_>>, target| {
        let mut output = String::new();
        let options = options(&module, is_generated);
        let pipeline_options = hlsl::PipelineOptions {
            entry_point: Some((stage, name.to_owned())),
            ..Default::default()
        };
        let mut names = hlsl::Writer::new(&mut output, &options, &pipeline_options)
            .write(&module, &info, next)?
            .entry_point_names;
        anyhow::ensure!(names.len() == 1, "naga wrote {} entry points", names.len());
        Ok(Translated {
            hlsl: declare_for_shader_model_5(&output)?,
            entry_point: names.remove(0)?,
            target,
        })
    };
    match entry_points {
        EffectEntryPoints::Draw { vertex, fragment } => {
            let next = hlsl::FragmentEntryPoint::new(&module, fragment)
                .with_context(|| format!("no fragment entry point {fragment}"))?;
            check_stages(&module, vertex, fragment)?;
            Ok(vec![
                write(naga::ShaderStage::Vertex, vertex, Some(&next), c"vs_5_0")?,
                write(naga::ShaderStage::Fragment, fragment, None, c"ps_5_0")?,
            ])
        }
        EffectEntryPoints::Compute(entry) => Ok(vec![write(
            naga::ShaderStage::Compute,
            entry,
            None,
            c"cs_5_0",
        )?]),
    }
}

/// Fails if the fragment shader reads something that the vertex shader doesn't write. Direct3D would draw anyway, with
/// undefined values.
fn check_stages(module: &naga::Module, vertex: &str, fragment: &str) -> Result<()> {
    let entry_point = |stage, name: &str| {
        let mut all = module.entry_points.iter();
        all.find(|entry| entry.stage == stage && entry.name == name)
            .with_context(|| format!("no {stage:?} entry point {name}"))
    };
    let written = entry_point(naga::ShaderStage::Vertex, vertex)?;
    let written: Vec<_> = written
        .function
        .result
        .iter()
        .flat_map(|result| passed(module, result.ty, result.binding.as_ref()))
        .collect();
    let arguments = &entry_point(naga::ShaderStage::Fragment, fragment)?
        .function
        .arguments;
    for value in arguments
        .iter()
        .flat_map(|argument| passed(module, argument.ty, argument.binding.as_ref()))
    {
        let naga::Binding::Location { location, .. } = value.0 else {
            continue;
        };
        anyhow::ensure!(
            written.contains(&value),
            "{fragment} reads @location({location}), which {vertex} doesn't write in the same way"
        );
    }
    Ok(())
}

/// What an argument or a result passes from or to a stage, with the types.
fn passed<'a>(
    module: &'a naga::Module,
    ty: naga::Handle<naga::Type>,
    binding: Option<&'a naga::Binding>,
) -> Vec<(&'a naga::Binding, &'a naga::TypeInner)> {
    match (&module.types[ty].inner, binding) {
        (inner, Some(binding)) => vec![(binding, inner)],
        (naga::TypeInner::Struct { members, .. }, None) => members
            .iter()
            .filter_map(|member| Some((member.binding.as_ref()?, &module.types[member.ty].inner)))
            .collect(),
        _ => Vec::new(),
    }
}

/// A resource's register is its binding number. The only storage texture is the target, which takes the first slot
/// because Direct3D 11.0 has just eight.
fn options(module: &naga::Module, is_generated: bool) -> hlsl::Options {
    let target = |register| hlsl::BindTarget {
        register,
        ..Default::default()
    };
    hlsl::Options {
        shader_model: hlsl::ShaderModel::V5_0,
        binding_map: module
            .global_variables
            .iter()
            .filter_map(|(_, variable)| Some((variable.binding?, variable.ty)))
            .filter(|(binding, _)| binding.group == 0)
            .map(|(binding, ty)| {
                let is_target = matches!(
                    module.types[ty].inner,
                    naga::TypeInner::Image {
                        class: naga::ImageClass::Storage { .. },
                        ..
                    }
                );
                (binding, target(if is_target { 0 } else { binding.binding }))
            })
            .collect(),
        sampler_buffer_binding_map: [(hlsl::SamplerIndexBufferKey { group: 0 }, target(0))].into(),
        special_constants_binding: Some(target(CONSTANTS_SLOT)),
        fake_missing_bindings: false,
        zero_initialize_workgroup_memory: false,
        // Direct3D 11 defines what happens to an access out of bounds, except in the shader's own arrays. A shader that
        // the app generates can do more than its author foresaw, so it gets the checks that wgpu gives every shader.
        restrict_indexing: is_generated,
        force_loop_bounding: is_generated,
        ..Default::default()
    }
}

/// Rewrites the declarations that naga writes for Direct3D 12: a sampler that is looked up in a heap, and a constant
/// buffer in the syntax of shader model 5.1.
///
/// Fails if naga writes them in another form, because a wrong binding would only show in the picture.
fn declare_for_shader_model_5(hlsl: &str) -> Result<String> {
    use std::fmt::Write as _;

    let mut output = String::with_capacity(hlsl.len());
    for line in hlsl.lines() {
        if line.starts_with("SamplerState nagaSamplerHeap[")
            || line.starts_with("SamplerComparisonState nagaComparisonSamplerHeap[")
            || line.starts_with("StructuredBuffer<uint> nagaGroup0SamplerIndexArray ")
        {
            continue;
        }
        if let Some((name, register)) = line
            .strip_prefix("static const SamplerState ")
            .and_then(|rest| rest.strip_suffix("]];"))
            .and_then(|rest| rest.split_once(" = nagaSamplerHeap[nagaGroup0SamplerIndexArray["))
        {
            let register: u32 = register.parse().context("reading a sampler's register")?;
            writeln!(output, "SamplerState {name} : register(s{register});")?;
        } else if let Some(register) =
            line.strip_prefix("ConstantBuffer<NagaConstants> _NagaConstants: ")
        {
            let register = register.trim_end_matches(';');
            writeln!(
                output,
                "cbuffer _NagaConstantsBuffer : {register} {{ NagaConstants _NagaConstants; }}"
            )?;
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    for unknown in [
        "SamplerHeap",
        "DescriptorHeap",
        "SamplerIndexArray",
        "ConstantBuffer<",
        ", space",
    ] {
        anyhow::ensure!(
            !output.contains(unknown),
            "naga wrote a declaration with `{unknown}` that Direct3D 11 doesn't know"
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{super::shader_cache::tests::TestDirectory, *};
    use gpui::{EffectProgram, EffectShader};

    const SOURCE: &str = "
        @group(0) @binding(0) var source: texture_2d<f32>;
        @group(0) @binding(2) var smooth_edges: sampler;
        @group(0) @binding(4) var<uniform> params: vec4<f32>;
        @group(0) @binding(5) var<storage, read> values: array<vec4<f32>, 3>;
        @group(0) @binding(6) var target_texture: texture_storage_2d<rgba16float, write>;

        struct Corner { @builtin(position) position: vec4<f32>, @location(0) at: vec2<f32> }

        @vertex
        fn corner(@builtin(vertex_index) index: u32) -> Corner {
            let at = vec2<f32>(f32(index & 1u), f32(index >> 1u));
            return Corner(vec4<f32>(at * params.xy, 0.0, 1.0), at);
        }

        @fragment
        fn color(@location(0) at: vec2<f32>) -> @location(0) vec4<f32> {
            return textureSampleLevel(source, smooth_edges, at, 0.0) + values[1];
        }

        @compute @workgroup_size(8, 8)
        fn store(@builtin(global_invocation_id) id: vec3<u32>) {
            textureStore(target_texture, id.xy, textureLoad(source, vec2<i32>(id.xy), 0));
        }
    ";
    const DRAW: EffectEntryPoints = EffectEntryPoints::Draw {
        vertex: "corner",
        fragment: "color",
    };

    fn source(label: &'static str, source: &'static str) -> EffectSource {
        EffectSource::Shader(EffectShader {
            label,
            source,
            half_source: None,
        })
    }

    /// The same shader at an address that nothing has compiled yet.
    fn new_source(label: &'static str) -> EffectSource {
        source(label, Box::leak(SOURCE.to_owned().into()))
    }

    /// The renderer binds by these registers. If this fails after an update of naga, check how it declares samplers
    /// and constants now, and change `declare_for_shader_model_5` to match.
    #[test]
    fn resources_get_the_registers_that_the_renderer_binds() -> Result<()> {
        let source = source("registers", SOURCE);
        let draw = translate(&source, DRAW)?;
        let compute = translate(&source, EffectEntryPoints::Compute("store"))?;
        assert_eq!((draw.len(), compute.len()), (2, 1));
        let library = ShaderLibrary::load()?;
        for shader in draw.iter().chain(&compute) {
            let declarations: Vec<&str> = shader
                .hlsl
                .lines()
                .filter(|line| line.contains("register("))
                .collect();
            assert_eq!(
                declarations,
                [
                    "cbuffer _NagaConstantsBuffer : register(b13) { NagaConstants _NagaConstants; }",
                    "Texture2D<float4> source : register(t0);",
                    "SamplerState smooth_edges : register(s2);",
                    "cbuffer params : register(b4) { float4 params; }",
                    "ByteAddressBuffer values : register(t5);",
                    "RWTexture2D<float4> target_texture : register(u0);",
                ]
            );
            library.compile(shader)?;
        }
        Ok(())
    }

    #[test]
    fn only_generated_shaders_get_bounds() -> Result<()> {
        const LOOP: &str = "
            @group(0) @binding(0) var<uniform> params: vec4<f32>;

            @vertex
            fn corner(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                return params * f32(index);
            }

            @fragment
            fn color() -> @location(0) vec4<f32> {
                var weights = array<f32, 4>(1.0, 2.0, 3.0, 4.0);
                var sum = 0.0;
                for (var i = 0; f32(i) < params.x; i += i32(params.y)) {
                    sum += weights[i];
                }
                return vec4<f32>(sum);
            }
        ";
        let library = ShaderLibrary::load()?;
        let generated = EffectSource::Program(Arc::new(EffectProgram {
            label: "loop".into(),
            source: LOOP.to_owned(),
        }));
        for (source, is_generated) in [(source("loop", LOOP), false), (generated, true)] {
            let shaders = translate(&source, DRAW)?;
            for shader in &shaders {
                library.compile(shader)?;
            }
            let fragment = &shaders[1].hlsl;
            assert_eq!(fragment.contains("loop_bound"), is_generated, "{fragment}");
            assert_eq!(
                fragment.contains("weights[min("),
                is_generated,
                "{fragment}"
            );
        }
        Ok(())
    }

    #[test]
    fn declarations_in_another_form_are_refused() {
        let known =
            "static const SamplerState s = nagaSamplerHeap[nagaGroup0SamplerIndexArray[2]];";
        assert_eq!(
            declare_for_shader_model_5(known).unwrap(),
            "SamplerState s : register(s2);\n"
        );
        for changed in [
            "static const SamplerState s = nagaSamplerHeap[nagaGroup1SamplerIndexArray[2]];",
            "static const SamplerState s = nagaSamplerHeap[NonUniformResourceIndex(2)];",
            "static const SamplerState s = SamplerDescriptorHeap[2];",
            "ConstantBuffer<NagaDrawConstants> _NagaConstants: register(b13);",
            "Texture2D<float4> source : register(t0, space1);",
        ] {
            assert!(declare_for_shader_model_5(changed).is_err(), "{changed}");
        }
    }

    #[test]
    fn errors_name_the_shader_and_what_is_wrong() {
        const OTHER_STAGE: &str = "
            @vertex fn corner() -> @builtin(position) vec4<f32> { return vec4<f32>(1.0); }
            @fragment fn color(@location(0) at: vec2<f32>) -> @location(0) vec4<f32> {
                return vec4<f32>(at, at);
            }
        ";
        for (wgsl, entry_points, expected) in [
            ("fn", DRAW, "expected"),
            (SOURCE, EffectEntryPoints::Compute("missing"), "missing"),
            (SOURCE, EffectEntryPoints::Compute("corner"), "corner"),
            (OTHER_STAGE, DRAW, "@location(0)"),
        ] {
            let shader = source("broken", wgsl);
            let compiled = COMPILER.wait(Program::new(&shader, entry_points), &shader);
            let error = compiled.as_ref().as_ref().unwrap_err();
            assert!(
                error.starts_with("broken: ") && error.contains(expected),
                "{error}"
            );
        }
    }

    #[test]
    fn a_program_is_compiled_away_from_the_thread_that_asks_for_it() {
        let shader = new_source("elsewhere");
        let program = Program::new(&shader, DRAW);
        assert!(COMPILER.get(program, &shader).is_none());
        let (sender, receiver) = std::sync::mpsc::channel();
        COMPILER.when_ready(Box::new(move || sender.send(()).unwrap()));
        receiver.recv().unwrap();
        assert!(
            COMPILER
                .get(program, &shader)
                .is_some_and(|compiled| compiled.is_ok())
        );
    }

    #[test]
    fn a_program_that_a_frame_needs_overtakes_the_prepared_ones() {
        let compiler: &'static Compiler = Box::leak(Box::new(Compiler::new()));
        // No thread starts, so the order is seen before anything is compiled.
        compiler.state().workers = usize::MAX;
        let programs = ["first", "needed", "last"].map(|label| {
            let shader = new_source(label);
            (Program::new(&shader, DRAW), shader)
        });
        for (program, shader) in &programs {
            compiler.prepare(*program, shader);
            compiler.prepare(*program, shader);
        }
        compiler.when_ready(Box::new(|| {}));
        assert!(compiler.state().waiting.is_empty(), "no frame waits");

        let (needed, shader) = &programs[1];
        assert!(compiler.get(*needed, shader).is_none());
        let order = |state: &State| {
            let labels = state
                .queue
                .iter()
                .map(|(_, shader)| shader.label().to_owned());
            labels.collect::<Vec<_>>()
        };
        assert_eq!(order(&compiler.state()), ["needed", "first", "last"]);

        let (sender, receiver) = std::sync::mpsc::channel();
        compiler.when_ready(Box::new(move || {
            sender.send(order(&compiler.state())).unwrap();
        }));
        compiler.work();
        assert_eq!(receiver.try_recv().unwrap(), ["first", "last"]);
        for (program, shader) in &programs {
            assert!(compiler.wait(*program, shader).is_ok());
        }
    }

    #[test]
    fn a_kept_program_is_not_compiled_again() -> Result<()> {
        let directory = TestDirectory::new("kept-program")?;
        let shader = source("kept", SOURCE);
        let compiled = || {
            let compiler: &'static Compiler = Box::leak(Box::new(Compiler::new()));
            compiler.set_cache_directory(directory.to_owned());
            let compiled = compiler.wait(Program::new(&shader, DRAW), &shader);
            compiled.as_ref().clone().unwrap()
        };
        let first = compiled();
        assert_eq!(compiled(), first);

        // Nothing but the cache can return this.
        let cache = ShaderCache::open(&directory)?;
        let kept: Bytecode = translate(&shader, DRAW)?
            .iter()
            .map(|shader| {
                std::fs::remove_file(directory.join(cache.file_name(shader)))?;
                cache.bytecode(shader, || Ok(shader.entry_point.clone().into_bytes()))
            })
            .collect::<Result<_>>()?;
        assert_ne!(kept, first);
        assert_eq!(compiled(), kept);
        Ok(())
    }
}
