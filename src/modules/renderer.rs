//! wgpu host: one device, one surface per output, two texture slots
//! (outgoing / incoming). Idle means no renders happen at all.
//! Stills are uploaded as an Rgba8UnormSrgb texture (gamma-encoded sampling,
//! identical to before). Video frames arrive as NV12 (BT.709 limited range)
//! and are uploaded as two planes (R8 luma + Rg8 chroma) sampled by the shader
//! and converted to linear sRGB before the srgb target encodes them.

use crate::modules::decode_image::{DecodedImage, Nv12Color, PixelData};
use std::ffi::c_void;
use std::time::{Duration, Instant};

const SLOW_RENDER_WARN_US: u64 = 100_000;
const RECONFIGURE_BASE_BACKOFF_MS: u64 = 250;

/// Explicit swapchain recovery state per output surface: avoids both retry
/// storms on consecutive `Outdated`/`Lost` errors and the permanent-freeze bug
/// of a one-shot boolean latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwapchainState {
    Ready,
    Cooldown { next_allowed: Instant, streak: u32 },
}

fn decide_outdated_reconfigure(state: SwapchainState, now: Instant) -> (bool, SwapchainState) {
    match state {
        SwapchainState::Ready => (
            true,
            SwapchainState::Cooldown {
                next_allowed: now + Duration::from_millis(RECONFIGURE_BASE_BACKOFF_MS),
                streak: 1,
            },
        ),
        SwapchainState::Cooldown { next_allowed, streak } if now >= next_allowed => {
            let shift = streak.min(3);
            let backoff_ms = RECONFIGURE_BASE_BACKOFF_MS << shift;
            (
                true,
                SwapchainState::Cooldown {
                    next_allowed: now + Duration::from_millis(backoff_ms),
                    streak: streak.saturating_add(1),
                },
            )
        }
        SwapchainState::Cooldown { .. } => (false, state),
    }
}

pub const EFFECT_FADE: u32 = 0;

/// Per-frame shader parameters. Geometry matches awww v0.12.1 transitions:
/// angle_deg/wave_scale drive wipe+wave, center drives grow+outer.
#[derive(Clone, Copy, Debug)]
pub struct RenderParams {
    pub progress: f32,
    pub effect: u32,
    pub angle_deg: f32,
    pub wave_scale: [f32; 2],
    pub center: [f32; 2],
}

impl RenderParams {
    pub fn static_frame() -> Self {
        RenderParams { progress: 1.0, effect: EFFECT_FADE, angle_deg: 45.0, wave_scale: [20.0, 20.0], center: [0.5, 0.5] }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Uniforms {
    progress: f32,
    effect: u32,
    hex_rings: f32,
    angle_deg: f32,
    out_size: [f32; 2],
    a_size: [f32; 2],
    b_size: [f32; 2],
    wave_scale: [f32; 2],
    center: [f32; 2],
    // x = slot A color mode, y = slot B color mode (0 = RGBA, 1..6 = NV12 matrix/range)
    color_mode: [u32; 2],
}

struct Slot {
    surface: wgpu::Surface<'static>,
    width: u32,
    height: u32,
    format: Option<wgpu::TextureFormat>,
    alpha_mode: wgpu::CompositeAlphaMode,
    present_mode: wgpu::PresentMode,
    swapchain_state: SwapchainState,
    uniform_buffer: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
}

/// Per-render outcome so the main loop can keep IPC responsive and avoid
/// blocking or retry storms on the swapchain.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderReport {
    /// Slots that acquired a texture and presented a frame (presented count).
    pub frames: u32,
    /// Slots skipped because `get_current_texture` returned Timeout.
    pub skipped_timeout: u32,
    /// Slots skipped because `get_current_texture` returned Outdated/Lost.
    pub skipped_outdated: u32,
    /// Slots skipped because `get_current_texture` returned another error.
    pub skipped_other: u32,
    /// Surfaces reconfigured during this call.
    pub reconfigures: u32,
    /// Wall-clock duration of `render_all` in microseconds.
    pub elapsed_us: u64,
}

fn debug_enabled() -> bool {
    std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1")
}

fn present_mode_for(caps: &wgpu::SurfaceCapabilities) -> wgpu::PresentMode {
    // Prefer a non-blocking, compositor-paced present mode: Mailbox never
    // blocks on vsync, then Immediate, then Fifo only as a last resort.
    for mode in [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate, wgpu::PresentMode::Fifo] {
        if caps.present_modes.contains(&mode) {
            return mode;
        }
    }
    caps.present_modes.first().copied().unwrap_or(wgpu::PresentMode::Fifo)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageSlot {
    A,
    B,
}

/// Explicit GPU texture ownership for a wallpaper slot: either a single
/// RGBA8 sRGB still or an NV12 (R8 luma + Rg8 chroma) video pair.
enum SlotTextures {
    Rgba(wgpu::Texture),
    Nv12 { y: wgpu::Texture, uv: wgpu::Texture, color: Nv12Color },
}

struct TextureSlot {
    width: u32,
    height: u32,
    textures: SlotTextures,
}

impl TextureSlot {
    fn color_mode(&self) -> u32 {
        match &self.textures {
            SlotTextures::Rgba(_) => 0,
            SlotTextures::Nv12 { color, .. } => *color as u32,
        }
    }

    /// Primary and chroma textures bound to the shader layout. For RGBA stills
    /// the primary texture is also bound as a harmless dummy chroma view
    /// (never sampled because `u.is_nv12` is 0.0 for that slot).
    fn bind_textures(&self) -> (&wgpu::Texture, &wgpu::Texture) {
        match &self.textures {
            SlotTextures::Rgba(rgba) => (rgba, rgba),
            SlotTextures::Nv12 { y, uv, .. } => (y, uv),
        }
    }
}

pub struct Renderer {
    instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::Adapter,
    pipeline: Option<wgpu::RenderPipeline>,
    shader: wgpu::ShaderModule,
    pipeline_layout: wgpu::PipelineLayout,
    sampler: wgpu::Sampler,
    slots: Vec<Slot>,
    surfaces_raw: Vec<(usize, usize)>, // (display_ptr, surface_ptr) per slot index
    tex_a: Option<TextureSlot>,
    tex_b: Option<TextureSlot>,
    texture_layout: wgpu::BindGroupLayout,
    debug: bool,
    pub reconfigure_count: u64,
}

const RGBA_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const LUMA_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R8Unorm;
const CHROMA_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg8Unorm;

/// Validate RGBA8 frame buffer length before GPU upload.
fn rgba_bytes(img: &DecodedImage) -> Option<&[u8]> {
    let (w, h) = (img.width.max(1) as usize, img.height.max(1) as usize);
    let expected = w.checked_mul(h)?.checked_mul(4)?;
    let bytes = img.rgba()?;
    bytes.get(..expected)
}

/// Validate both NV12 planes (Y luma + interleaved UV chroma) before GPU upload
/// so a short or malformed frame is rejected atomically without partial writes.
fn nv12_plane_slices(img: &DecodedImage) -> Option<(&[u8], &[u8])> {
    let (w, h) = (img.width.max(1) as usize, img.height.max(1) as usize);
    let PixelData::Nv12(bytes, _) = &img.data else { return None };
    let y_len = w.checked_mul(h)?;
    let (cw, ch) = ((w / 2).max(1), (h / 2).max(1));
    let uv_len = cw.checked_mul(ch)?.checked_mul(2)?;
    let y_bytes = bytes.get(..y_len)?;
    let uv_bytes = bytes.get(y_len..y_len.checked_add(uv_len)?)?;
    Some((y_bytes, uv_bytes))
}

fn frame_planes_valid(img: &DecodedImage) -> bool {
    match &img.data {
        PixelData::Rgba(_) => rgba_bytes(img).is_some(),
        PixelData::Nv12(_, _) => nv12_plane_slices(img).is_some(),
    }
}

/// Write an RGBA8 still into an Rgba8UnormSrgb texture; returns false if the
/// pixel buffer is shorter than `w*h*4` or not RGBA.
fn write_rgba_texture(queue: &wgpu::Queue, texture: &wgpu::Texture, img: &DecodedImage) -> bool {
    let Some(bytes) = rgba_bytes(img) else {
        eprintln!("hyperemia: skipping malformed RGBA frame for {} ({}x{})", img.path, img.width, img.height);
        return false;
    };
    let (w, h) = (img.width.max(1), img.height.max(1));
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        bytes,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    true
}

/// Upload an NV12 frame into its Y (R8) and UV (Rg8) plane textures; returns
/// false without uploading either plane if the buffer is malformed/short.
fn write_nv12_planes(queue: &wgpu::Queue, y: &wgpu::Texture, uv: &wgpu::Texture, img: &DecodedImage) -> bool {
    let Some((y_bytes, uv_bytes)) = nv12_plane_slices(img) else {
        eprintln!("hyperemia: skipping malformed NV12 frame for {} ({}x{})", img.path, img.width, img.height);
        return false;
    };
    let (w, h) = (img.width.max(1), img.height.max(1));
    // Y plane: w*h bytes, one byte per pixel.
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture: y, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        y_bytes,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w), rows_per_image: Some(h) },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    // UV plane: interleaved U/V pairs, one RG8 texel per 2x2 block.
    let (cw, ch) = ((w / 2).max(1), (h / 2).max(1));
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture: uv, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        uv_bytes,
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(cw * 2), rows_per_image: Some(ch) },
        wgpu::Extent3d { width: cw, height: ch, depth_or_array_layers: 1 },
    );
    true
}

fn create_texture(device: &wgpu::Device, label: &str, width: u32, height: u32, format: wgpu::TextureFormat) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn make_slot_texture(device: &wgpu::Device, queue: &wgpu::Queue, img: &DecodedImage) -> Option<TextureSlot> {
    if !frame_planes_valid(img) {
        eprintln!("hyperemia: rejecting malformed initial frame for {} ({}x{})", img.path, img.width, img.height);
        return None;
    }
    let (w, h) = (img.width.max(1), img.height.max(1));
    let textures = match &img.data {
        PixelData::Rgba(_) => {
            let texture = create_texture(device, "hyperemia-image", w, h, RGBA_FORMAT);
            if !write_rgba_texture(queue, &texture, img) {
                return None;
            }
            SlotTextures::Rgba(texture)
        }
        PixelData::Nv12(_, color) => {
            let y = create_texture(device, "hyperemia-y", w, h, LUMA_FORMAT);
            let uv = create_texture(device, "hyperemia-uv", (w / 2).max(1), (h / 2).max(1), CHROMA_FORMAT);
            if !write_nv12_planes(queue, &y, &uv, img) {
                return None;
            }
            SlotTextures::Nv12 { y, uv, color: *color }
        }
    };
    Some(TextureSlot { width: w, height: h, textures })
}

impl Renderer {
    pub fn new() -> Result<Renderer, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            ..Default::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .ok_or("no wgpu adapter found")?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("hyperemia"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .map_err(|e| format!("wgpu device: {e}"))?;

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hyperemia-effects"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(include_str!("shader.wgsl"))),
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hyperemia-textures"),
            entries: &[
                wgpu::BindGroupLayoutEntry { binding: 0, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None },
                wgpu::BindGroupLayoutEntry { binding: 1, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None },
                wgpu::BindGroupLayoutEntry { binding: 2, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None },
                wgpu::BindGroupLayoutEntry { binding: 3, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None },
                wgpu::BindGroupLayoutEntry { binding: 4, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None },
                wgpu::BindGroupLayoutEntry { binding: 5, visibility: wgpu::ShaderStages::FRAGMENT, ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("hyperemia-pipeline"),
            bind_group_layouts: &[&texture_layout],
            push_constant_ranges: &[],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("hyperemia-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Renderer {
            instance, device, queue, adapter, pipeline: None, shader, pipeline_layout, sampler,
            slots: Vec::new(), surfaces_raw: Vec::new(),
            tex_a: None, tex_b: None, texture_layout,
            debug: debug_enabled(),
            reconfigure_count: 0,
        })
    }

    pub fn attach_surface(&mut self, slot: usize, display_ptr: usize, surface_ptr: usize, width: u32, height: u32) -> Result<(), String> {
        while self.slots.len() <= slot {
            self.slots.push(Slot {
                surface: self.make_surface(display_ptr, surface_ptr)?,
                width: 0, height: 0,
                format: None,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                present_mode: wgpu::PresentMode::Fifo,
                swapchain_state: SwapchainState::Ready,
                uniform_buffer: self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("hyperemia-uniform"), size: std::mem::size_of::<Uniforms>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
                }),
                bind_group: None,
            });
            self.surfaces_raw.push((display_ptr, surface_ptr));
        }
        let w = width.max(1);
        let h = height.max(1);
        if self.slots[slot].width != w || self.slots[slot].height != h {
            let (format, alpha_mode, present_mode) = {
                let caps = self.slots[slot].surface.get_capabilities(&self.adapter);
                let format = caps.formats.iter().copied().find(|f| *f == wgpu::TextureFormat::Bgra8UnormSrgb)
                    .or_else(|| caps.formats.iter().copied().find(|f| f.is_srgb()))
                    .unwrap_or(caps.formats[0]);
                let pm = present_mode_for(&caps);
                if self.debug {
                    eprintln!("hyperemia[debug] slot={slot} caps present_modes={:?} chosen={pm:?} formats={:?} alpha={:?}", caps.present_modes, caps.formats, caps.alpha_modes);
                }
                (format, caps.alpha_modes[0], pm)
            };
            if self.pipeline.is_none() {
                self.pipeline = Some(self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("hyperemia-render"),
                    layout: Some(&self.pipeline_layout),
                    vertex: wgpu::VertexState { module: &self.shader, entry_point: Some("vs"), buffers: &[], compilation_options: Default::default() },
                    fragment: Some(wgpu::FragmentState { module: &self.shader, entry_point: Some("fs"), targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })], compilation_options: Default::default() }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                }));
            }
            let s = &mut self.slots[slot];
            s.format = Some(format);
            s.alpha_mode = alpha_mode;
            s.present_mode = present_mode;
            s.surface.configure(&self.device, &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format, width: w, height: h,
                present_mode,
                alpha_mode,
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            });
            s.width = w;
            s.height = h;
            s.swapchain_state = SwapchainState::Ready;
            s.bind_group = None;
            self.reconfigure_count += 1;
            if self.debug {
                eprintln!("hyperemia[debug] configure slot={slot} {w}x{h} present={present_mode:?} total_reconfigures={}", self.reconfigure_count);
            }
        }
        Ok(())
    }

    fn reconfigure_surface(&mut self, idx: usize) -> bool {
        let Some(format) = self.slots[idx].format else { return false };
        let alpha_mode = self.slots[idx].alpha_mode;
        let present_mode = self.slots[idx].present_mode;
        let (w, h) = (self.slots[idx].width, self.slots[idx].height);
        if w == 0 || h == 0 { return false; }
        self.slots[idx].surface.configure(&self.device, &wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format, width: w, height: h,
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        });
        self.reconfigure_count += 1;
        if self.debug {
            eprintln!("hyperemia[debug] reconfigure slot={idx} {w}x{h} present={present_mode:?} total_reconfigures={}", self.reconfigure_count);
        }
        true
    }

    fn make_surface(&self, display_ptr: usize, surface_ptr: usize) -> Result<wgpu::Surface<'static>, String> {
        use raw_window_handle::{RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle};
        let display = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(std::ptr::NonNull::new(display_ptr as *mut c_void).unwrap()));
        let window = RawWindowHandle::Wayland(WaylandWindowHandle::new(std::ptr::NonNull::new(surface_ptr as *mut c_void).unwrap()));
        // SAFETY: display_ptr/surface_ptr come from live WaylandHost objects that
        // outlive Renderer slots; in run_daemon host is declared before renderer,
        // so renderer (and its wgpu surfaces) drops first.
        unsafe {
            self.instance
                .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle { raw_display_handle: display, raw_window_handle: window })
                .map_err(|e| format!("wgpu surface: {e}"))
        }
    }

    pub fn set_images(&mut self, a: Option<&DecodedImage>, b: Option<&DecodedImage>) {
        // A malformed replacement clears the slot instead of silently keeping
        // the stale previous texture (make_slot_texture already logged why).
        self.tex_a = a.and_then(|img| make_slot_texture(&self.device, &self.queue, img));
        self.tex_b = b.and_then(|img| make_slot_texture(&self.device, &self.queue, img));
        for slot in &mut self.slots { slot.bind_group = None; }
    }

    /// Upload one frame into the existing slot textures when dimensions and
    /// pixel layout match (no bind-group recreation); recreate only on size or
    /// kind change. Returns false without mutating the slot if the frame's
    /// pixel planes are short or malformed.
    pub fn update_image(&mut self, which: ImageSlot, img: &DecodedImage) -> bool {
        if !frame_planes_valid(img) {
            eprintln!("hyperemia: rejecting malformed frame for {} ({}x{})", img.path, img.width, img.height);
            return false;
        }
        let (w, h) = (img.width.max(1), img.height.max(1));
        let target = match which {
            ImageSlot::A => &mut self.tex_a,
            ImageSlot::B => &mut self.tex_b,
        };
        let reused = match (target.as_mut(), &img.data) {
            (Some(TextureSlot { width, height, textures: SlotTextures::Nv12 { y, uv, color: slot_color } }), PixelData::Nv12(_, color))
                if *width == w && *height == h =>
            {
                if write_nv12_planes(&self.queue, y, uv, img) {
                    *slot_color = *color;
                    true
                } else {
                    return false;
                }
            }
            (Some(TextureSlot { width, height, textures: SlotTextures::Rgba(rgba) }), PixelData::Rgba(_))
                if *width == w && *height == h =>
            {
                write_rgba_texture(&self.queue, rgba, img)
            }
            _ => false,
        };
        if !reused {
            let Some(slot) = make_slot_texture(&self.device, &self.queue, img) else {
                return false;
            };
            *target = Some(slot);
            for slot in &mut self.slots { slot.bind_group = None; }
        }
        true
    }

    fn ensure_bind_group(&mut self, slot_idx: usize) {
        if self.slots[slot_idx].bind_group.is_some() { return; }
        let (Some(a), Some(b)) = (&self.tex_a, &self.tex_b) else { return };
        let uniform_buffer = &self.slots[slot_idx].uniform_buffer;
        let (a_primary, a_chroma) = a.bind_textures();
        let (b_primary, b_chroma) = b.bind_textures();
        let a_view = a_primary.create_view(&wgpu::TextureViewDescriptor::default());
        let b_view = b_primary.create_view(&wgpu::TextureViewDescriptor::default());
        let a_uv = a_chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let b_uv = b_chroma.create_view(&wgpu::TextureViewDescriptor::default());
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hyperemia-frame"),
            layout: &self.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform_buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&a_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&b_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&a_uv) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&b_uv) },
            ],
        });
        self.slots[slot_idx].bind_group = Some(bg);
    }

    pub fn render_all(&mut self, params: RenderParams) -> RenderReport {
        let start = Instant::now();
        let mut report = RenderReport::default();
        if self.tex_a.is_none() || self.tex_b.is_none() || self.pipeline.is_none() { return report; }
        let (a_size, b_size, is_nv12) = {
            let a = self.tex_a.as_ref().unwrap();
            let b = self.tex_b.as_ref().unwrap();
            (
                [a.width as f32, a.height as f32],
                [b.width as f32, b.height as f32],
                [a.color_mode(), b.color_mode()],
            )
        };
        // Batch all ready output render passes into one command buffer so
        // multi-monitor frames pay a single GPU queue submission per tick.
        let mut encoder: Option<wgpu::CommandEncoder> = None;
        let mut pending_presents: Vec<wgpu::SurfaceTexture> = Vec::with_capacity(self.slots.len());
        let mut outdated_slots: Vec<usize> = Vec::new();
        for idx in 0..self.slots.len() {
            self.ensure_bind_group(idx);
            let (w, h) = (self.slots[idx].width, self.slots[idx].height);
            if w == 0 || h == 0 { continue; }
            if self.slots[idx].bind_group.is_none() { continue; }
            self.queue.write_buffer(&self.slots[idx].uniform_buffer, 0, bytemuck_bytes(&Uniforms {
                progress: params.progress, effect: params.effect, hex_rings: 6.0, angle_deg: params.angle_deg,
                out_size: [w as f32, h as f32], a_size, b_size, wave_scale: params.wave_scale, center: params.center,
                color_mode: is_nv12,
            }));
            let frame = match self.slots[idx].surface.get_current_texture() {
                Ok(f) => {
                    self.slots[idx].swapchain_state = SwapchainState::Ready;
                    f
                }
                Err(wgpu::SurfaceError::Timeout) => {
                    // Not ready: skip this frame, never block or spin.
                    report.skipped_timeout += 1;
                    if self.debug { eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Timeout -> skip"); }
                    continue;
                }
                Err(wgpu::SurfaceError::Outdated) | Err(wgpu::SurfaceError::Lost) => {
                    // Defer swapchain reconfigure until after all acquired
                    // SurfaceTextures on other slots are submitted and dropped.
                    report.skipped_outdated += 1;
                    outdated_slots.push(idx);
                    continue;
                }
                Err(e) => {
                    report.skipped_other += 1;
                    if self.debug { eprintln!("hyperemia[debug] get_current_texture slot={idx} err={e:?} -> skip"); }
                    continue;
                }
            };
            let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let enc = encoder.get_or_insert_with(|| {
                self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("hyperemia-frame") })
            });
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("hyperemia-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store } })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(self.pipeline.as_ref().unwrap());
                pass.set_bind_group(0, self.slots[idx].bind_group.as_ref().unwrap(), &[]);
                pass.draw(0..3, 0..1);
            }
            pending_presents.push(frame);
        }
        if let Some(enc) = encoder {
            self.queue.submit(Some(enc.finish()));
            for frame in pending_presents {
                frame.present();
                report.frames += 1;
            }
            // Non-blocking poll lets wgpu reap completed GPU submissions and
            // staging buffers steadily over multi-hour video playback.
            self.device.poll(wgpu::Maintain::Poll);
        }
        let now = Instant::now();
        for idx in outdated_slots {
            let (should_reconfigure, next_state) =
                decide_outdated_reconfigure(self.slots[idx].swapchain_state, now);
            self.slots[idx].swapchain_state = next_state;
            if should_reconfigure {
                if self.debug {
                    eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Outdated/Lost -> reconfigure+skip");
                }
                if self.reconfigure_surface(idx) {
                    report.reconfigures += 1;
                }
            } else if self.debug {
                eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Outdated/Lost -> skip (cooldown)");
            }
        }
        report.elapsed_us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        if self.debug && report.elapsed_us >= SLOW_RENDER_WARN_US {
            eprintln!(
                "hyperemia[debug] slow_render ms={:.1} frames={} skipped_timeout={} skipped_outdated={} reconfigures={}",
                report.elapsed_us as f64 / 1000.0,
                report.frames,
                report.skipped_timeout,
                report.skipped_outdated,
                report.reconfigures,
            );
        }
        report
    }
}

fn bytemuck_bytes(u: &Uniforms) -> &[u8] {
    // SAFETY: Uniforms is repr(C) plain data with no padding (asserted in tests).
    unsafe { std::slice::from_raw_parts(u as *const Uniforms as *const u8, std::mem::size_of::<Uniforms>()) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn uniforms_are_64_bytes_no_padding() {
        assert_eq!(std::mem::size_of::<super::Uniforms>(), 64);
    }

    #[test]
    fn present_mode_prefers_mailbox_then_fifo() {
        let caps = wgpu::SurfaceCapabilities {
            formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
            present_modes: vec![wgpu::PresentMode::Fifo, wgpu::PresentMode::Mailbox],
            alpha_modes: vec![wgpu::CompositeAlphaMode::Opaque],
            usages: wgpu::TextureUsages::RENDER_ATTACHMENT,
        };
        assert_eq!(super::present_mode_for(&caps), wgpu::PresentMode::Mailbox);
        let caps_fifo = wgpu::SurfaceCapabilities { present_modes: vec![wgpu::PresentMode::Fifo], ..caps };
        assert_eq!(super::present_mode_for(&caps_fifo), wgpu::PresentMode::Fifo);
    }

    #[test]
    fn plane_validators_reject_short_or_wrong_variant_buffers() {
        use crate::modules::decode_image::{DecodedImage, Nv12Color, PixelData};
        let ok_rgba = DecodedImage { width: 2, height: 2, data: PixelData::Rgba(vec![9; 16]), path: "ok.png".into() };
        assert_eq!(super::rgba_bytes(&ok_rgba).map(|s| s.len()), Some(16));
        let short_rgba = DecodedImage { width: 2, height: 2, data: PixelData::Rgba(vec![9; 12]), path: "short.png".into() };
        assert!(super::rgba_bytes(&short_rgba).is_none());
        let ok_nv12 = DecodedImage { width: 4, height: 2, data: PixelData::Nv12(vec![1; 12], Nv12Color::Bt709Limited), path: "ok.mp4".into() };
        let (y, uv) = super::nv12_plane_slices(&ok_nv12).expect("valid nv12 planes");
        assert_eq!((y.len(), uv.len()), (8, 4));
        assert!(super::rgba_bytes(&ok_nv12).is_none());
        let short_y = DecodedImage { width: 4, height: 2, data: PixelData::Nv12(vec![1; 7], Nv12Color::Bt709Limited), path: "short_y.mp4".into() };
        assert!(super::nv12_plane_slices(&short_y).is_none());
        let short_uv = DecodedImage { width: 4, height: 2, data: PixelData::Nv12(vec![1; 10], Nv12Color::Bt709Limited), path: "short_uv.mp4".into() };
        assert!(super::nv12_plane_slices(&short_uv).is_none());
        assert!(super::nv12_plane_slices(&ok_rgba).is_none());
    }

    #[test]
    fn swapchain_state_recovers_after_cooldown_and_prevents_retry_storms() {
        use super::{decide_outdated_reconfigure, SwapchainState};
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let (reconf1, s1) = decide_outdated_reconfigure(SwapchainState::Ready, t0);
        assert!(reconf1, "first Outdated must reconfigure immediately");

        // Immediate retry inside cooldown must be suppressed (no retry storm).
        let (reconf_soon, s2) = decide_outdated_reconfigure(s1, t0 + Duration::from_millis(50));
        assert!(!reconf_soon);
        assert_eq!(s2, s1);

        // Once cooldown elapses, a subsequent Outdated must reconfigure again
        // (regression guard against the old one-shot boolean freeze latch).
        let t1 = t0 + Duration::from_millis(300);
        let (reconf2, s3) = decide_outdated_reconfigure(s2, t1);
        assert!(reconf2, "Outdated after cooldown must recover");
        let (reconf_backoff, _) = decide_outdated_reconfigure(s3, t1 + Duration::from_millis(300));
        assert!(!reconf_backoff, "exponential backoff must widen to 500ms on streak 2");
        let (reconf3, _) = decide_outdated_reconfigure(s3, t1 + Duration::from_millis(600));
        assert!(reconf3, "Outdated after second backoff must still recover");
    }
}
