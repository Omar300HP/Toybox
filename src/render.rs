//! wgpu renderer: background, blob shadows, toys, confetti, then egui.
//!
//! * Works on a window surface or an offscreen texture (self-test); the
//!   caller provides the target view.
//! * Expects a NON-sRGB target format: the scene shader writes gamma-encoded
//!   colors itself, exactly like egui-wgpu does for UNORM targets.
//! * Optional 4x MSAA for the 3D passes ([`Quality::Smooth`]); egui draws
//!   after the resolve with 1 sample. If the measured frame interval stays
//!   above 20 ms, MSAA is switched off for the rest of the session
//!   ([`Renderer::auto_downgraded`]). If frames are still too slow the 3D
//!   scene is drawn at 0.75, then 0.5 of the window size into an offscreen
//!   texture and upscaled with a blit; egui always draws at full size.
//!   Once the scale is below 1 ("degraded"), confetti is capped, toys use
//!   coarser meshes and the UI draws fewer letter layers: on software
//!   renderers the per-frame costs (uploads, small triangles, full-size
//!   egui overdraw) dominate, not the scene pixels.
//! * Identical egui output (a static Home card) is not uploaded again.
//! * The background is a cheap full-screen gradient; the bokeh bubbles are
//!   14 instanced quads (positions computed in the vertex shader).
//! * All GPU buffers are created once, sized for the world caps; per frame
//!   only `queue.write_buffer` is used and CPU scratch vectors are reused.

use crate::camera::Camera;
use crate::config::Quality;
use crate::model::{floor_quad, gem_mesh, load_glb, MeshData, Vertex};
use crate::theme::{srgb3_to_linear, SceneLook, Toy};
use crate::world::{Instance, World, MAX_PARTICLES, MAX_TOYS};
use bytemuck::{Pod, Zeroable};
use std::time::{Duration, Instant};
use wgpu::util::DeviceExt;

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Number of bokeh bubbles drawn behind the scene (must match the shader).
const BUBBLE_COUNT: u32 = 14;
/// Adaptive quality: measurement window length.
const ADAPT_WINDOW: Duration = Duration::from_secs(3);
/// Adaptive quality: average frame interval above which MSAA is dropped.
const ADAPT_MAX_AVG_S: f64 = 0.020;
/// Frame gaps longer than this (window hidden, paused, ...) restart the
/// measurement instead of counting as slow frames.
const ADAPT_GAP_RESET_S: f64 = 1.0;
/// Adaptive quality: the 3D scene resolution scales tried after MSAA is off,
/// in order (1.0 = full resolution, the direct path without a blit).
const RENDER_SCALE_STEPS: [f32; 3] = [1.0, 0.75, 0.5];
/// Degraded mode (render scale below 1): at most this many confetti gems are
/// drawn per frame (a uniform sample of the live ones). Every byte uploaded
/// to the GPU is expensive on software renderers.
const DEGRADED_MAX_PARTICLES: usize = 100;
/// Degraded mode: toys are drawn with a coarser mesh made by clustering
/// their vertices (per color) on a grid of this many cells along the longest
/// side: about 40% of the triangles remain.
const LOD_GRID_CELLS: f32 = 32.0;

/// Coarser copy of `data`: vertices are merged per grid cell of size
/// `cell` (position, normal and color averaged); triangles that collapse
/// disappear. Used for the small, upscaled degraded-mode scene.
fn lod_mesh(data: &MeshData, cell: f32) -> MeshData {
    use std::collections::HashMap;
    struct Acc {
        pos: [f32; 3],
        normal: [f32; 3],
        color: [f32; 3],
        n: f32,
    }
    let mut ids: HashMap<[i32; 6], u32> = HashMap::new();
    let mut accs: Vec<Acc> = Vec::new();
    let remap: Vec<u32> = data
        .vertices
        .iter()
        .map(|v| {
            // Cells are split by color too, so small colored parts (eyes,
            // cheeks) are not averaged into their surroundings.
            let q = |c: f32| (c * 3.0).round() as i32;
            let key = [
                (v.pos[0] / cell).floor() as i32,
                (v.pos[1] / cell).floor() as i32,
                (v.pos[2] / cell).floor() as i32,
                q(v.color[0]),
                q(v.color[1]),
                q(v.color[2]),
            ];
            let id = *ids.entry(key).or_insert_with(|| {
                accs.push(Acc {
                    pos: [0.0; 3],
                    normal: [0.0; 3],
                    color: [0.0; 3],
                    n: 0.0,
                });
                accs.len() as u32 - 1
            });
            let a = &mut accs[id as usize];
            for k in 0..3 {
                a.pos[k] += v.pos[k];
                a.normal[k] += v.normal[k];
                a.color[k] += v.color[k];
            }
            a.n += 1.0;
            id
        })
        .collect();
    let vertices = accs
        .iter()
        .map(|a| {
            let len =
                (a.normal[0] * a.normal[0] + a.normal[1] * a.normal[1] + a.normal[2] * a.normal[2])
                    .sqrt();
            let nl = if len > 1e-6 { 1.0 / len } else { 0.0 };
            Vertex {
                pos: [a.pos[0] / a.n, a.pos[1] / a.n, a.pos[2] / a.n],
                normal: if len > 1e-6 {
                    [a.normal[0] * nl, a.normal[1] * nl, a.normal[2] * nl]
                } else {
                    [0.0, 1.0, 0.0]
                },
                color: [a.color[0] / a.n, a.color[1] / a.n, a.color[2] / a.n],
            }
        })
        .collect();
    let mut indices = Vec::with_capacity(data.indices.len());
    for tri in data.indices.chunks_exact(3) {
        let (a, b, c) = (
            remap[tri[0] as usize],
            remap[tri[1] as usize],
            remap[tri[2] as usize],
        );
        if a != b && b != c && a != c {
            indices.extend_from_slice(&[a, b, c]);
        }
    }
    MeshData { vertices, indices }
}

/// One adaptive-quality step for a measured window average `avg_s`: first
/// MSAA off, then the render scale down one step. Never goes back up.
fn next_quality(samples: u32, scale: f32, avg_s: f64) -> (u32, f32) {
    if avg_s <= ADAPT_MAX_AVG_S {
        return (samples, scale);
    }
    if samples > 1 {
        return (1, scale);
    }
    let next = RENDER_SCALE_STEPS
        .iter()
        .copied()
        .find(|&s| s < scale - 1e-3)
        .unwrap_or(scale);
    (samples, next)
}

/// Size of the 3D scene targets at `scale` (never zero).
fn scaled_size(size: (u32, u32), scale: f32) -> (u32, u32) {
    if scale >= 1.0 {
        return size;
    }
    (
        ((size.0 as f32 * scale).round() as u32).max(1),
        ((size.1 as f32 * scale).round() as u32).max(1),
    )
}

/// Per-bubble random numbers `(h1, h2, h3, index)` for the shader: the same
/// `fract(sin(n * 12.9898 + 4.1414) * 43758.5453)` hash the background has
/// always used, evaluated once on the CPU in f64 so every GPU gets the same
/// bubbles.
fn bubble_params() -> [[f32; 4]; BUBBLE_COUNT as usize] {
    let hash = |n: f64| {
        let x = (n * 12.9898 + 4.1414).sin() * 43758.5453;
        (x - x.floor()) as f32
    };
    let mut out = [[0.0; 4]; BUBBLE_COUNT as usize];
    for (k, o) in out.iter_mut().enumerate() {
        let fk = k as f64;
        *o = [hash(fk), hash(fk + 17.0), hash(fk + 41.0), k as f32];
    }
    out
}

/// The render pipelines that depend on the sample count.
struct Pipelines {
    bg: wgpu::RenderPipeline,
    bubbles: wgpu::RenderPipeline,
    shadow: wgpu::RenderPipeline,
    toy: wgpu::RenderPipeline,
}

/// Fullscreen upscale pass used when the scene renders below full size.
struct Blit {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Blit {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blit-pipeline-layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/blit.wgsl").into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_blit",
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs_blit",
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("blit-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
        }
    }
}

/// Render targets of the 3D scene pass, sized for the current scale.
struct Targets {
    /// Multisampled color (only with MSAA).
    msaa: Option<wgpu::TextureView>,
    depth: wgpu::TextureView,
    /// Reduced-size single-sample color the blit samples (only when the
    /// scale is below 1).
    scene: Option<wgpu::TextureView>,
    blit_bind: Option<wgpu::BindGroup>,
}

/// Per-stage times of the last frame, filled only in diagnostic mode
/// ([`Renderer::set_diag`]): the GPU is drained after each pass so every pass
/// is timed on its own.
#[derive(Debug, Clone, Copy, Default)]
pub struct PassTimes {
    /// `fill_instances` (CPU).
    pub fill: Duration,
    /// Buffer uploads plus egui texture/buffer updates (CPU).
    pub prep: Duration,
    /// The 3D scene pass (background, bubbles, shadows, toys, confetti).
    pub scene: Duration,
    /// The upscale blit (zero at full scale).
    pub blit: Duration,
    /// The egui pass (zero when nothing is drawn).
    pub egui: Duration,
}

/// Wall-clock frame-interval measurement behind the adaptive MSAA downgrade.
#[derive(Debug, Clone)]
struct FrameMeter {
    last: Option<Instant>,
    window_start: Option<Instant>,
    sum_s: f64,
    frames: u32,
    /// The current window is the settling window (first 3 s after start or
    /// after a quality change): measured but never acted upon.
    warmup: bool,
}

impl FrameMeter {
    fn new() -> Self {
        Self {
            last: None,
            window_start: None,
            sum_s: 0.0,
            frames: 0,
            warmup: true,
        }
    }

    /// Restarts measurement (quality changed).
    fn reset(&mut self) {
        *self = Self::new();
    }

    /// Records a frame at `now`. Returns the window's average frame interval
    /// (seconds) when a full, non-warm-up window just finished.
    fn tick(&mut self, now: Instant) -> Option<f64> {
        let prev = self.last.replace(now);
        let start = *self.window_start.get_or_insert(now);
        if let Some(prev) = prev {
            let dt = now.duration_since(prev).as_secs_f64();
            if dt > ADAPT_GAP_RESET_S {
                self.reset();
                self.last = Some(now);
                self.window_start = Some(now);
                return None;
            }
            self.sum_s += dt;
            self.frames += 1;
        }
        if now.duration_since(start) < ADAPT_WINDOW {
            return None;
        }
        let avg = (self.frames > 0).then(|| self.sum_s / self.frames as f64);
        let was_warmup = self.warmup;
        self.warmup = false;
        self.window_start = Some(now);
        self.sum_s = 0.0;
        self.frames = 0;
        if was_warmup {
            None
        } else {
            avg
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Globals {
    view_proj: [[f32; 4]; 4],
    camera_pos: [f32; 4],
    light_dir: [f32; 4],
    sky: [f32; 4],
    ground: [f32; 4],
    rim: [f32; 4],
    bg_top: [f32; 4],
    bg_bottom: [f32; 4],
    shadow: [f32; 4],
    params: [f32; 4],
}

struct GpuMesh {
    vb: wgpu::Buffer,
    ib: wgpu::Buffer,
    index_count: u32,
}

impl GpuMesh {
    fn upload(device: &wgpu::Device, data: &MeshData, label: &str) -> Self {
        let vb = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: bytemuck::cast_slice(&data.vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let ib = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents: bytemuck::cast_slice(&data.indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        GpuMesh {
            vb,
            ib,
            index_count: data.indices.len() as u32,
        }
    }
}

/// Everything needed to draw one frame.
pub struct FrameInput<'a> {
    /// The simulation to draw.
    pub world: &'a World,
    /// Current (cross-faded) theme colors.
    pub look: &'a SceneLook,
    /// Seconds since start (drives the background animation).
    pub time: f32,
    /// Tessellated egui output.
    pub egui_primitives: &'a [egui::ClippedPrimitive],
    /// egui texture changes for this frame.
    pub egui_textures: &'a egui::TexturesDelta,
    /// egui pixels per point.
    pub pixels_per_point: f32,
}

/// Picks the device for a surface (or offscreen when `surface` is `None`):
/// low-power adapter first, then the software fallback (WARP). With
/// `software_only` only the fallback adapter is requested (error if absent).
pub fn request_device(
    instance: &wgpu::Instance,
    surface: Option<&wgpu::Surface<'_>>,
    software_only: bool,
) -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), String> {
    let try_adapter = |fallback: bool| {
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: surface,
            force_fallback_adapter: fallback,
        }))
    };
    let adapter = if software_only {
        try_adapter(true)
            .ok_or("--software-gpu: the software (WARP) fallback adapter is not available.")?
    } else {
        try_adapter(false)
            .or_else(|| try_adapter(true))
            .ok_or("No compatible graphics adapter was found.")?
    };
    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("toybox-device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        },
        None,
    ))
    .map_err(|e| format!("Could not open the graphics device: {e}"))?;
    Ok((adapter, device, queue))
}

/// Prefers a UNORM (non-sRGB) surface format.
pub fn pick_surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    let preferred = [
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
    ];
    preferred
        .iter()
        .copied()
        .find(|f| formats.contains(f))
        .or_else(|| formats.iter().copied().find(|f| !f.is_srgb()))
        .or_else(|| formats.first().copied())
}

/// The scene + UI renderer.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    msaa_supported: bool,
    samples: u32,
    size: (u32, u32),
    camera: Camera,
    globals_buf: wgpu::Buffer,
    globals_bind: wgpu::BindGroup,
    layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: Pipelines,
    meter: FrameMeter,
    auto_enabled: bool,
    auto_downgraded: bool,
    render_scale: f32,
    blit: Blit,
    targets: Targets,
    toy_meshes: Vec<GpuMesh>,
    /// Coarser toy meshes for degraded mode, built on first use (`None`
    /// entries fall back to the full mesh).
    toy_lods: Option<Vec<Option<GpuMesh>>>,
    gem: GpuMesh,
    quad: GpuMesh,
    instance_buf: wgpu::Buffer,
    bubble_buf: wgpu::Buffer,
    shadow_buf: wgpu::Buffer,
    scratch_toys: Vec<(Toy, Instance)>,
    scratch_toy_instances: Vec<Instance>,
    scratch_shadows: Vec<Instance>,
    scratch_particles: Vec<Instance>,
    egui: egui_wgpu::Renderer,
    /// The meshes (and screen) last uploaded into egui's GPU buffers: a frame
    /// with identical UI (a static Home card) skips the upload, which is
    /// expensive on software renderers.
    egui_uploaded: Vec<egui::epaint::Mesh>,
    egui_uploaded_screen: Option<([u32; 2], u32)>,
    adapter_name: String,
    diag: bool,
    pass_times: PassTimes,
}

impl Renderer {
    /// Builds all GPU resources for a `width` x `height` target of `format`.
    pub fn new(
        adapter: &wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
        quality: Quality,
    ) -> Result<Self, String> {
        let msaa_supported = adapter
            .get_texture_format_features(format)
            .flags
            .sample_count_supported(4)
            && adapter
                .get_texture_format_features(DEPTH_FORMAT)
                .flags
                .sample_count_supported(4);
        let samples = if quality == Quality::Smooth && msaa_supported {
            4
        } else {
            1
        };

        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals-layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let globals_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals-bind"),
            layout: &bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("scene-layout"),
            bind_group_layouts: &[&bind_layout],
            push_constant_ranges: &[],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("scene-shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/scene.wgsl").into()),
        });
        let pipelines = build_pipelines(&device, &layout, &shader, format, samples);

        let mut toy_meshes = Vec::with_capacity(Toy::ALL.len());
        for toy in Toy::ALL {
            let data = load_glb(crate::assets::model_glb(toy))
                .map_err(|e| format!("model {toy:?}: {e}"))?;
            toy_meshes.push(GpuMesh::upload(&device, &data, "toy"));
        }
        let gem = GpuMesh::upload(&device, &gem_mesh(), "gem");
        let quad = GpuMesh::upload(&device, &floor_quad(), "shadow-quad");

        let instance_size = std::mem::size_of::<Instance>() as u64;
        let instance_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: instance_size * (MAX_TOYS + MAX_PARTICLES) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bubble_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("bubbles"),
            contents: bytemuck::cast_slice(&bubble_params()),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let shadow_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("shadow-instances"),
            size: instance_size * MAX_TOYS as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let egui = egui_wgpu::Renderer::new(&device, format, None, 1);
        let blit = Blit::new(&device, format);
        let targets = create_targets(
            &device,
            &blit,
            format,
            (width.max(1), height.max(1)),
            samples,
            1.0,
        );
        let info = adapter.get_info();
        Ok(Self {
            device,
            queue,
            format,
            msaa_supported,
            samples,
            size: (width.max(1), height.max(1)),
            camera: Camera::new(width, height),
            globals_buf,
            globals_bind,
            layout,
            shader,
            pipelines,
            meter: FrameMeter::new(),
            auto_enabled: true,
            auto_downgraded: false,
            render_scale: 1.0,
            blit,
            targets,
            toy_meshes,
            toy_lods: None,
            gem,
            quad,
            instance_buf,
            bubble_buf,
            shadow_buf,
            scratch_toys: Vec::with_capacity(MAX_TOYS),
            scratch_toy_instances: Vec::with_capacity(MAX_TOYS),
            scratch_shadows: Vec::with_capacity(MAX_TOYS),
            scratch_particles: Vec::with_capacity(MAX_PARTICLES),
            egui,
            egui_uploaded: Vec::new(),
            egui_uploaded_screen: None,
            adapter_name: format!(
                "adapter=\"{}\" backend={:?} type={:?}",
                info.name, info.backend, info.device_type
            ),
            diag: false,
            pass_times: PassTimes::default(),
        })
    }

    /// Diagnostic mode (self-test only): every pass is submitted on its own
    /// and the GPU drained after it, so [`Renderer::pass_times`] is exact.
    /// Slower than normal rendering.
    pub fn set_diag(&mut self, on: bool) {
        self.diag = on;
    }

    /// Per-stage times of the last frame (all zero unless diagnostic mode is on).
    pub fn pass_times(&self) -> PassTimes {
        self.pass_times
    }

    /// True when egui's GPU buffers already hold exactly `primitives` (same
    /// meshes, same screen), so uploading them again can be skipped.
    fn egui_buffers_current(
        &self,
        primitives: &[egui::ClippedPrimitive],
        screen_key: ([u32; 2], u32),
    ) -> bool {
        self.egui_uploaded_screen == Some(screen_key)
            && self.egui_uploaded.len() == primitives.len()
            && self
                .egui_uploaded
                .iter()
                .zip(primitives)
                .all(|(a, p)| matches!(&p.primitive, egui::epaint::Primitive::Mesh(m) if m == a))
    }

    /// Remembers what was just uploaded (nothing when a paint callback is
    /// involved, which can never be skipped).
    fn remember_egui_upload(
        &mut self,
        primitives: &[egui::ClippedPrimitive],
        screen_key: ([u32; 2], u32),
    ) {
        self.egui_uploaded.clear();
        self.egui_uploaded_screen = None;
        for p in primitives {
            match &p.primitive {
                egui::epaint::Primitive::Mesh(m) => self.egui_uploaded.push(m.clone()),
                egui::epaint::Primitive::Callback(_) => {
                    self.egui_uploaded.clear();
                    return;
                }
            }
        }
        self.egui_uploaded_screen = Some(screen_key);
    }

    /// Diagnostic mode: submits `encoder` (after `cmds`), waits for the GPU
    /// and returns a fresh encoder with the elapsed time since `since`.
    fn diag_flush(
        &self,
        encoder: wgpu::CommandEncoder,
        cmds: &mut Vec<wgpu::CommandBuffer>,
        since: &mut Instant,
    ) -> (wgpu::CommandEncoder, Duration) {
        self.queue
            .submit(cmds.drain(..).chain(std::iter::once(encoder.finish())));
        self.device.poll(wgpu::Maintain::Wait);
        let elapsed = since.elapsed();
        *since = Instant::now();
        (
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("frame"),
                }),
            elapsed,
        )
    }

    /// The wgpu device.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// The wgpu queue.
    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Current MSAA sample count (1 or 4).
    pub fn samples(&self) -> u32 {
        self.samples
    }

    /// Current 3D scene resolution scale (1.0 = full size; the UI is always
    /// drawn at full size).
    pub fn render_scale(&self) -> f32 {
        self.render_scale
    }

    /// "name (backend, type)" of the adapter.
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Camera matching the current target size.
    pub fn camera(&self) -> Camera {
        self.camera
    }

    /// True once the renderer switched MSAA off by itself because frames were
    /// too slow (the saved setting is unchanged).
    pub fn auto_downgraded(&self) -> bool {
        self.auto_downgraded
    }

    /// Enables/disables the adaptive MSAA downgrade (on by default; the
    /// self-test turns it off so it measures what it asks for).
    pub fn set_auto_downgrade(&mut self, enabled: bool) {
        self.auto_enabled = enabled;
        self.meter.reset();
    }

    /// Switches MSAA on/off (rebuilds pipelines and targets). After an
    /// automatic downgrade MSAA stays off for the rest of the session.
    pub fn set_quality(&mut self, quality: Quality) {
        let want_msaa = quality == Quality::Smooth && self.msaa_supported && !self.auto_downgraded;
        self.apply_samples(if want_msaa { 4 } else { 1 });
    }

    fn apply_samples(&mut self, samples: u32) {
        if samples == self.samples {
            return;
        }
        self.samples = samples;
        self.pipelines = build_pipelines(
            &self.device,
            &self.layout,
            &self.shader,
            self.format,
            samples,
        );
        self.rebuild_targets();
        // Let the new configuration settle before judging it.
        self.meter.reset();
    }

    /// Sets the 3D scene resolution scale (clamped to 0.25..=1.0). Used by
    /// the adaptive step and by the self-test to force a scale.
    pub fn set_render_scale(&mut self, scale: f32) {
        let scale = scale.clamp(0.25, 1.0);
        if (scale - self.render_scale).abs() < 1e-3 {
            return;
        }
        self.render_scale = scale;
        if scale < 1.0 && self.toy_lods.is_none() {
            let device = &self.device;
            self.toy_lods = Some(
                Toy::ALL
                    .iter()
                    .map(|&toy| {
                        let data = load_glb(crate::assets::model_glb(toy)).ok()?;
                        let lod = lod_mesh(&data, crate::model::TOY_SIZE / LOD_GRID_CELLS);
                        (lod.indices.len() >= 3).then(|| GpuMesh::upload(device, &lod, "toy-lod"))
                    })
                    .collect(),
            );
        }
        self.rebuild_targets();
        self.meter.reset();
    }

    fn rebuild_targets(&mut self) {
        self.targets = create_targets(
            &self.device,
            &self.blit,
            self.format,
            self.size,
            self.samples,
            self.render_scale,
        );
    }

    /// Feeds the adaptive-quality meter (called once per rendered frame).
    fn adapt(&mut self) {
        if !self.auto_enabled {
            return;
        }
        if let Some(avg) = self.meter.tick(Instant::now()) {
            let (samples, scale) = next_quality(self.samples, self.render_scale, avg);
            if samples != self.samples {
                self.auto_downgraded = true;
                self.apply_samples(samples);
            } else if scale != self.render_scale {
                self.set_render_scale(scale);
            }
        }
    }

    /// Resizes the internal targets and updates the camera aspect.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 || (width, height) == self.size {
            return;
        }
        self.size = (width, height);
        self.camera = Camera::new(width, height);
        self.rebuild_targets();
    }

    /// Draws one frame into `target` (which must match the configured size
    /// and format) and submits it.
    pub fn render(&mut self, target: &wgpu::TextureView, frame: &FrameInput) {
        self.adapt();
        let t_fill = Instant::now();
        frame.world.fill_instances(
            &mut self.scratch_toys,
            &mut self.scratch_shadows,
            &mut self.scratch_particles,
        );
        // Degraded mode (the automatic quality steps engaged): fewer confetti
        // and coarser toy meshes. Full quality is untouched.
        let degraded = self.render_scale < 1.0;
        if degraded {
            let n = self.scratch_particles.len();
            if n > DEGRADED_MAX_PARTICLES {
                for i in 0..DEGRADED_MAX_PARTICLES {
                    self.scratch_particles[i] =
                        self.scratch_particles[i * n / DEGRADED_MAX_PARTICLES];
                }
                self.scratch_particles.truncate(DEGRADED_MAX_PARTICLES);
            }
        }
        let fill = t_fill.elapsed();
        let t_prep = Instant::now();
        let toy_count = self.scratch_toys.len().min(MAX_TOYS);
        let particle_count = self.scratch_particles.len().min(MAX_PARTICLES);
        let shadow_count = self.scratch_shadows.len().min(MAX_TOYS);
        let instance_size = std::mem::size_of::<Instance>() as u64;

        // Upload instances: toys at [0, MAX_TOYS), particles after.
        self.scratch_toy_instances.clear();
        self.scratch_toy_instances.extend(
            self.scratch_toys
                .iter()
                .take(toy_count)
                .map(|(_, inst)| *inst),
        );
        if toy_count > 0 {
            self.queue.write_buffer(
                &self.instance_buf,
                0,
                bytemuck::cast_slice(&self.scratch_toy_instances),
            );
        }
        if particle_count > 0 {
            self.queue.write_buffer(
                &self.instance_buf,
                MAX_TOYS as u64 * instance_size,
                bytemuck::cast_slice(&self.scratch_particles[..particle_count]),
            );
        }
        if shadow_count > 0 {
            self.queue.write_buffer(
                &self.shadow_buf,
                0,
                bytemuck::cast_slice(&self.scratch_shadows[..shadow_count]),
            );
        }
        self.queue.write_buffer(
            &self.globals_buf,
            0,
            bytemuck::bytes_of(&self.globals(frame)),
        );

        // egui resources.
        for (id, delta) in &frame.egui_textures.set {
            self.egui
                .update_texture(&self.device, &self.queue, *id, delta);
        }
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.size.0, self.size.1],
            pixels_per_point: frame.pixels_per_point,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let has_ui = !frame.egui_primitives.is_empty();
        let screen_key = ([self.size.0, self.size.1], frame.pixels_per_point.to_bits());
        let mut egui_cmds =
            if has_ui && !self.egui_buffers_current(frame.egui_primitives, screen_key) {
                let cmds = self.egui.update_buffers(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    frame.egui_primitives,
                    &screen,
                );
                self.remember_egui_upload(frame.egui_primitives, screen_key);
                cmds
            } else {
                Vec::new()
            };
        let mut times = PassTimes {
            fill,
            prep: t_prep.elapsed(),
            ..PassTimes::default()
        };
        let mut since = Instant::now();
        if self.diag {
            // Pending buffer/texture uploads execute here, not inside the scene pass.
            let flushed;
            (encoder, flushed) = self.diag_flush(encoder, &mut egui_cmds, &mut since);
            times.prep += flushed;
        }

        {
            // Full scale: draw straight into the target. Reduced scale: draw
            // into the small scene texture, blitted up afterwards.
            let scene_target = self.targets.scene.as_ref().unwrap_or(target);
            let (view, resolve) = match &self.targets.msaa {
                Some(msaa) => (msaa, Some(scene_target)),
                None => (scene_target, None),
            };
            let clear = wgpu::Color {
                r: frame.look.bg_top[0] as f64,
                g: frame.look.bg_top[1] as f64,
                b: frame.look.bg_top[2] as f64,
                a: 1.0,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scene"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: resolve,
                    // The background overwrites every pixel; clearing to its
                    // color is the cheapest way to begin the pass. The MSAA
                    // surface is only a resolve source: don't store it.
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: if resolve.is_some() {
                            wgpu::StoreOp::Discard
                        } else {
                            wgpu::StoreOp::Store
                        },
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.targets.depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_bind_group(0, &self.globals_bind, &[]);

            pass.set_pipeline(&self.pipelines.bg);
            pass.draw(0..3, 0..1);
            pass.set_pipeline(&self.pipelines.bubbles);
            pass.set_vertex_buffer(0, self.bubble_buf.slice(..));
            pass.draw(0..6, 0..BUBBLE_COUNT);

            if shadow_count > 0 {
                pass.set_pipeline(&self.pipelines.shadow);
                pass.set_vertex_buffer(0, self.quad.vb.slice(..));
                pass.set_vertex_buffer(1, self.shadow_buf.slice(..));
                pass.set_index_buffer(self.quad.ib.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..self.quad.index_count, 0, 0..shadow_count as u32);
            }

            pass.set_pipeline(&self.pipelines.toy);
            pass.set_vertex_buffer(1, self.instance_buf.slice(..));
            for (i, (toy, _)) in self.scratch_toys.iter().take(toy_count).enumerate() {
                let full = &self.toy_meshes[toy.index()];
                let mesh = match (&self.toy_lods, degraded) {
                    (Some(lods), true) => lods[toy.index()].as_ref().unwrap_or(full),
                    _ => full,
                };
                pass.set_vertex_buffer(0, mesh.vb.slice(..));
                pass.set_index_buffer(mesh.ib.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, i as u32..i as u32 + 1);
            }
            if particle_count > 0 {
                let first = MAX_TOYS as u32;
                pass.set_vertex_buffer(0, self.gem.vb.slice(..));
                pass.set_index_buffer(self.gem.ib.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(
                    0..self.gem.index_count,
                    0,
                    first..first + particle_count as u32,
                );
            }
        }
        if self.diag {
            (encoder, times.scene) = self.diag_flush(encoder, &mut egui_cmds, &mut since);
        }
        if let Some(bind) = &self.targets.blit_bind {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("upscale"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    // The blit overwrites every pixel.
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.blit.pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
            drop(pass);
            if self.diag {
                (encoder, times.blit) = self.diag_flush(encoder, &mut egui_cmds, &mut since);
            }
        }
        if has_ui {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.egui.render(&mut pass, frame.egui_primitives, &screen);
        }
        if self.diag {
            (encoder, times.egui) = self.diag_flush(encoder, &mut egui_cmds, &mut since);
            self.pass_times = times;
        }
        self.queue.submit(
            egui_cmds
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        for id in &frame.egui_textures.free {
            self.egui.free_texture(id);
        }
    }

    fn globals(&self, frame: &FrameInput) -> Globals {
        let look = frame.look;
        let lin = |c: [f32; 3], w: f32| {
            let l = srgb3_to_linear(c);
            [l[0], l[1], l[2], w]
        };
        let srgb = |c: [f32; 3]| [c[0], c[1], c[2], 1.0];
        let eye = self.camera.eye();
        Globals {
            view_proj: self.camera.view_proj().to_cols_array_2d(),
            camera_pos: [eye.x, eye.y, eye.z, 1.0],
            light_dir: [0.45, 0.85, 0.55, 1.35],
            sky: lin(look.sky, 1.0),
            ground: lin(look.ground, 1.0),
            rim: lin(look.rim, 0.55),
            bg_top: srgb(look.bg_top),
            bg_bottom: srgb(look.bg_bottom),
            shadow: srgb(look.shadow),
            params: [frame.time, self.camera.aspect, 0.0, 0.0],
        }
    }
}

/// Builds the scene-pass targets for a `size` window at render `scale`.
fn create_targets(
    device: &wgpu::Device,
    blit: &Blit,
    format: wgpu::TextureFormat,
    size: (u32, u32),
    samples: u32,
    scale: f32,
) -> Targets {
    let (width, height) = scaled_size(size, scale);
    let make = |label: &str,
                format: wgpu::TextureFormat,
                sample_count: u32,
                usage: wgpu::TextureUsages| {
        device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default())
    };
    let attach = wgpu::TextureUsages::RENDER_ATTACHMENT;
    let msaa = (samples > 1).then(|| make("msaa-color", format, samples, attach));
    let depth = make("depth", DEPTH_FORMAT, samples, attach);
    let scene = (scale < 1.0).then(|| {
        make(
            "scene-color",
            format,
            1,
            attach | wgpu::TextureUsages::TEXTURE_BINDING,
        )
    });
    let blit_bind = scene.as_ref().map(|view| {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit-bind"),
            layout: &blit.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&blit.sampler),
                },
            ],
        })
    });
    Targets {
        msaa,
        depth,
        scene,
        blit_bind,
    }
}

fn build_pipelines(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    samples: u32,
) -> Pipelines {
    const VERTEX_ATTRS: [wgpu::VertexAttribute; 3] =
        wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3, 2 => Float32x3];
    const INSTANCE_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![3 => Float32x4, 4 => Float32x4, 5 => Float32x4, 6 => Float32x4, 7 => Float32x4];
    let mesh_buffers = [
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Vertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &VERTEX_ATTRS,
        },
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Instance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &INSTANCE_ATTRS,
        },
    ];
    const BUBBLE_ATTRS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x4];
    let bubble_buffers = [wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<[f32; 4]>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &BUBBLE_ATTRS,
    }];
    let multisample = wgpu::MultisampleState {
        count: samples,
        mask: !0,
        alpha_to_coverage_enabled: false,
    };
    let depth = |write: bool, compare: wgpu::CompareFunction| {
        Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: write,
            depth_compare: compare,
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        })
    };
    let pipeline = |label: &str,
                    vs: &str,
                    fs: &str,
                    buffers: &[wgpu::VertexBufferLayout],
                    blend: wgpu::BlendState,
                    depth_stencil: Option<wgpu::DepthStencilState>| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: vs,
                buffers,
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: fs,
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil,
            multisample,
            multiview: None,
        })
    };
    let bg = pipeline(
        "background",
        "vs_bg",
        "fs_bg",
        &[],
        wgpu::BlendState::REPLACE,
        depth(false, wgpu::CompareFunction::Always),
    );
    let bubbles = pipeline(
        "bubbles",
        "vs_bubble",
        "fs_bubble",
        &bubble_buffers,
        wgpu::BlendState::ALPHA_BLENDING,
        depth(false, wgpu::CompareFunction::Always),
    );
    let shadow = pipeline(
        "shadows",
        "vs_shadow",
        "fs_shadow",
        &mesh_buffers,
        wgpu::BlendState::ALPHA_BLENDING,
        depth(false, wgpu::CompareFunction::Always),
    );
    let toy = pipeline(
        "toys",
        "vs_toy",
        "fs_toy",
        &mesh_buffers,
        wgpu::BlendState::REPLACE,
        depth(true, wgpu::CompareFunction::Less),
    );
    Pipelines {
        bg,
        bubbles,
        shadow,
        toy,
    }
}

/// Offscreen target used by the self-test (RGBA8 UNORM, copyable).
pub struct Offscreen {
    /// The color texture.
    pub texture: wgpu::Texture,
    /// View of [`Offscreen::texture`].
    pub view: wgpu::TextureView,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Format of [`Offscreen`] targets.
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

impl Offscreen {
    /// Creates an offscreen color target.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            view,
            width,
            height,
        }
    }

    /// Copies the texture back to the CPU as tightly packed RGBA8 rows.
    pub fn read_rgba(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> Result<Vec<u8>, String> {
        let unpadded = self.width * 4;
        let padded = unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: padded as u64 * self.height as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("readback"),
        });
        encoder.copy_texture_to_buffer(
            self.texture.as_image_copy(),
            wgpu::ImageCopyBuffer {
                buffer: &buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let data = slice.get_mapped_range();
        let mut out = Vec::with_capacity((unpadded * self.height) as usize);
        for row in data.chunks(padded as usize) {
            out.extend_from_slice(&row[..unpadded as usize]);
        }
        drop(data);
        buffer.unmap();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_ignores_first_window_then_reports_average() {
        let t0 = Instant::now();
        let mut m = FrameMeter::new();
        let mut reports = Vec::new();
        // 30 ms frames for 9 seconds.
        for i in 0..300 {
            if let Some(avg) = m.tick(t0 + Duration::from_millis(30 * i)) {
                reports.push((i, avg));
            }
        }
        // Warm-up window (first 3 s) is silent; later windows report ~30 ms.
        assert!(reports.len() >= 1 && reports.len() <= 2, "{reports:?}");
        assert!(reports[0].0 >= 200, "{reports:?}");
        assert!((reports[0].1 - 0.030).abs() < 1e-6);
    }

    #[test]
    fn adapt_steps_msaa_first_then_scale_and_never_up() {
        let slow = ADAPT_MAX_AVG_S + 0.005;
        let fast = ADAPT_MAX_AVG_S - 0.005;
        // Fast enough: nothing changes.
        assert_eq!(next_quality(4, 1.0, fast), (4, 1.0));
        assert_eq!(next_quality(1, 0.5, fast), (1, 0.5));
        // Slow: MSAA goes first and the scale stays.
        assert_eq!(next_quality(4, 1.0, slow), (1, 1.0));
        // Then the scale steps down one at a time and stops at the floor.
        assert_eq!(next_quality(1, 1.0, slow), (1, 0.75));
        assert_eq!(next_quality(1, 0.75, slow), (1, 0.5));
        assert_eq!(next_quality(1, 0.5, slow), (1, 0.5));
        // Exactly at the limit counts as fast enough.
        assert_eq!(next_quality(1, 1.0, ADAPT_MAX_AVG_S), (1, 1.0));
    }

    #[test]
    fn scaled_size_rounds_and_never_hits_zero() {
        assert_eq!(scaled_size((1920, 1080), 1.0), (1920, 1080));
        assert_eq!(scaled_size((1920, 1080), 0.5), (960, 540));
        assert_eq!(scaled_size((1920, 1080), 0.75), (1440, 810));
        assert_eq!(scaled_size((1, 1), 0.5), (1, 1));
    }

    #[test]
    fn lod_mesh_is_smaller_and_valid() {
        for toy in Toy::ALL {
            let data = load_glb(crate::assets::model_glb(toy)).unwrap();
            let lod = lod_mesh(&data, crate::model::TOY_SIZE / LOD_GRID_CELLS);
            assert!(lod.indices.len() >= 3, "{toy:?}");
            assert!(lod.indices.len() < data.indices.len(), "{toy:?}");
            assert_eq!(lod.indices.len() % 3, 0);
            assert!(lod
                .indices
                .iter()
                .all(|&i| (i as usize) < lod.vertices.len()));
            assert!(lod
                .vertices
                .iter()
                .all(|v| v.normal.iter().all(|c| c.is_finite())));
        }
    }

    #[test]
    fn meter_restarts_after_long_gap() {
        let t0 = Instant::now();
        let mut m = FrameMeter::new();
        for i in 0..250 {
            m.tick(t0 + Duration::from_millis(16 * i));
        }
        // A 5 s pause must not look like a slow frame, and warm-up restarts.
        let resume = t0 + Duration::from_secs(10);
        assert!(m.tick(resume).is_none());
        assert!(m.warmup);
    }
}
