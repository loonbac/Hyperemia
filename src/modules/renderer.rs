//! wgpu host: one device, one surface per output, two texture slots
//! (outgoing / incoming). Idle means no renders happen at all.

use crate::modules::decode_image::DecodedImage;
use std::ffi::c_void;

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
}

struct Slot {
    surface: wgpu::Surface<'static>,
    width: u32,
    height: u32,
    format: Option<wgpu::TextureFormat>,
    alpha_mode: wgpu::CompositeAlphaMode,
    present_mode: wgpu::PresentMode,
    outdated_reconfigured: bool,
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

struct TextureSlot {
    texture: wgpu::Texture,
    width: u32,
    height: u32,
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

fn write_texture(queue: &wgpu::Queue, texture: &wgpu::Texture, img: &DecodedImage) {
    let size = wgpu::Extent3d { width: img.width.max(1), height: img.height.max(1), depth_or_array_layers: 1 };
    queue.write_texture(
        wgpu::ImageCopyTexture { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
        &img.rgba,
        wgpu::ImageDataLayout { offset: 0, bytes_per_row: Some(img.width.max(1) * 4), rows_per_image: Some(img.height.max(1)) },
        size,
    );
}

fn make_texture(device: &wgpu::Device, queue: &wgpu::Queue, img: &DecodedImage) -> wgpu::Texture {
    let size = wgpu::Extent3d { width: img.width.max(1), height: img.height.max(1), depth_or_array_layers: 1 };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("hyperemia-image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    write_texture(queue, &texture, img);
    texture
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
                outdated_reconfigured: false,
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
            s.outdated_reconfigured = false;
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
        self.tex_a = a.map(|img| {
            let texture = make_texture(&self.device, &self.queue, img);
            TextureSlot { texture, width: img.width.max(1), height: img.height.max(1) }
        });
        self.tex_b = b.map(|img| {
            let texture = make_texture(&self.device, &self.queue, img);
            TextureSlot { texture, width: img.width.max(1), height: img.height.max(1) }
        });
        for slot in &mut self.slots { slot.bind_group = None; }
    }

    /// Upload one video frame into the existing texture for `which` slot when
    /// its dimensions match (no bind-group recreation); recreate only on size
    /// change. Keeps set_images intact for stills and transition setup.
    pub fn update_image(&mut self, which: ImageSlot, img: &DecodedImage) {
        let (w, h) = (img.width.max(1), img.height.max(1));
        let mut recreated = false;
        let existing_matches = match which {
            ImageSlot::A => matches!(&self.tex_a, Some(t) if t.width == w && t.height == h),
            ImageSlot::B => matches!(&self.tex_b, Some(t) if t.width == w && t.height == h),
        };
        if existing_matches {
            let ts = match which {
                ImageSlot::A => self.tex_a.as_ref(),
                ImageSlot::B => self.tex_b.as_ref(),
            };
            if let Some(ts) = ts {
                write_texture(&self.queue, &ts.texture, img);
            }
        } else {
            let texture = make_texture(&self.device, &self.queue, img);
            let slot = TextureSlot { texture, width: w, height: h };
            match which {
                ImageSlot::A => self.tex_a = Some(slot),
                ImageSlot::B => self.tex_b = Some(slot),
            }
            recreated = true;
        }
        if recreated {
            for slot in &mut self.slots { slot.bind_group = None; }
        }
    }

    fn ensure_bind_group(&mut self, slot_idx: usize) {
        if self.slots[slot_idx].bind_group.is_some() { return; }
        let (Some(a), Some(b)) = (&self.tex_a, &self.tex_b) else { return };
        let uniform_buffer = &self.slots[slot_idx].uniform_buffer;
        let a_view = a.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let b_view = b.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hyperemia-frame"),
            layout: &self.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform_buffer.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&a_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&b_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        self.slots[slot_idx].bind_group = Some(bg);
    }

    pub fn render_all(&mut self, params: RenderParams) -> RenderReport {
        let mut report = RenderReport::default();
        if self.tex_a.is_none() || self.tex_b.is_none() || self.pipeline.is_none() { return report; }
        let (a_size, b_size) = (
            [self.tex_a.as_ref().unwrap().width as f32, self.tex_a.as_ref().unwrap().height as f32],
            [self.tex_b.as_ref().unwrap().width as f32, self.tex_b.as_ref().unwrap().height as f32],
        );
        for idx in 0..self.slots.len() {
            self.ensure_bind_group(idx);
            let (w, h) = (self.slots[idx].width, self.slots[idx].height);
            if w == 0 || h == 0 { continue; }
            if self.slots[idx].bind_group.is_none() { continue; }
            self.queue.write_buffer(&self.slots[idx].uniform_buffer, 0, bytemuck_bytes(&Uniforms {
                progress: params.progress, effect: params.effect, hex_rings: 6.0, angle_deg: params.angle_deg,
                out_size: [w as f32, h as f32], a_size, b_size, wave_scale: params.wave_scale, center: params.center,
            }));
            let frame = match self.slots[idx].surface.get_current_texture() {
                Ok(f) => f,
                Err(wgpu::SurfaceError::Timeout) => {
                    // Not ready: skip this frame, never block or spin.
                    report.skipped_timeout += 1;
                    if self.debug { eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Timeout -> skip"); }
                    continue;
                }
                Err(wgpu::SurfaceError::Outdated) | Err(wgpu::SurfaceError::Lost) => {
                    // The compositor asked for a new swapchain. Reconfigure at
                    // most once per actual size/format change and skip this
                    // frame; never retry in a loop (avoids retry storms).
                    report.skipped_outdated += 1;
                    if !self.slots[idx].outdated_reconfigured {
                        self.slots[idx].outdated_reconfigured = true;
                        if self.debug { eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Outdated/Lost -> reconfigure+skip"); }
                        if self.reconfigure_surface(idx) {
                            report.reconfigures += 1;
                        }
                    } else if self.debug {
                        eprintln!("hyperemia[debug] get_current_texture slot={idx} err=Outdated/Lost -> skip (already reconfigured)");
                    }
                    continue;
                }
                Err(e) => {
                    report.skipped_other += 1;
                    if self.debug { eprintln!("hyperemia[debug] get_current_texture slot={idx} err={e:?} -> skip"); }
                    continue;
                }
            };
            let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("hyperemia-frame") });
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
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
            self.queue.submit(Some(encoder.finish()));
            frame.present();
            report.frames += 1;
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
    fn uniforms_are_56_bytes_no_padding() {
        assert_eq!(std::mem::size_of::<super::Uniforms>(), 56);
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
}
