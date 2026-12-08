//! 映像タイルを wgpu で描く. 入力元のフレームがあればテクスチャとして描き、なければテストパターンを描く.

use std::collections::HashMap;

use anyhow::{Context, Result};
use bytemuck::{Pod, Zeroable};

use crate::FrameStore;

/// 描画先(ピクセル座標)に描く四角形
#[derive(Debug, Clone)]
pub struct Quad {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 映像上の位置(0〜1). 一部だけ見えているタイルでも、映像が枠に固定されて見えるようにする
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// テストパターンの色を変えるための番号
    pub id: f32,
    /// 入力元のキー. フレームがなければテストパターン
    pub source: String,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    id: f32,
    mode: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    time: f32,
    _pad: [f32; 3],
}

const MAX_QUADS: usize = 64;

const SHADER: &str = r#"
struct U { time: f32, _p0: f32, _p1: f32, _p2: f32 };
@group(0) @binding(0) var<uniform> u: U;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct VIn {
  @location(0) pos: vec2<f32>,
  @location(1) uv: vec2<f32>,
  @location(2) id: f32,
  @location(3) mode: f32,
};
struct VOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
  @location(1) @interpolate(flat) id: f32,
  @location(2) @interpolate(flat) mode: f32,
};

@vertex fn vs(v: VIn) -> VOut {
  var o: VOut;
  o.pos = vec4<f32>(v.pos, 0.0, 1.0);
  o.uv = v.uv;
  o.id = v.id;
  o.mode = v.mode;
  return o;
}

fn hue(h: f32) -> vec3<f32> {
  return clamp(abs(fract(h + vec3<f32>(0.0, 2.0 / 3.0, 1.0 / 3.0)) * 6.0 - 3.0) - 1.0,
               vec3<f32>(0.0), vec3<f32>(1.0));
}

fn pattern(uv: vec2<f32>, id: f32) -> vec3<f32> {
  let band = floor(fract(uv.x + id * 0.17) * 8.0) / 8.0;
  var c = hue(band + u.time * 0.05) * (0.45 + 0.35 * uv.y);
  let t = fract(u.time * 0.5);
  let lx = select(2.0 - t * 2.0, t * 2.0, t < 0.5);
  if (abs(uv.x - lx) < 0.004) { c = vec3<f32>(1.0); }
  return c;
}

@fragment fn fs(i: VOut) -> @location(0) vec4<f32> {
  // テクスチャは常に読む(読むかどうかを分岐させると、非一様な制御フローになる)
  let t = textureSampleLevel(tex, samp, i.uv, 0.0);
  if (i.mode > 0.5) {
    return vec4<f32>(t.rgb, 1.0);
  }
  return vec4<f32>(pattern(i.uv, i.id), 1.0);
}
"#;

/// GPU(アダプター・デバイス). 複数の描画先で共有する
pub struct Gpu {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

impl Gpu {
    /// surface に描けるアダプターでデバイスを作る
    pub fn new(instance: wgpu::Instance, surface: &wgpu::Surface<'static>) -> Result<Gpu> {
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .context("描画できる GPU が見つかりません")?;
        tracing::info!("renderer: {:?}", adapter.get_info());
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .context("GPU のデバイスを作れません")?;
        Ok(Gpu { instance, adapter, device, queue })
    }

    /// 描画先の画素形式(sRGB でない方を優先: フレームの値をそのまま出すため)
    pub fn format_for(&self, surface: &wgpu::Surface<'static>) -> wgpu::TextureFormat {
        let caps = surface.get_capabilities(&self.adapter);
        caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0])
    }

    pub fn configure(
        &self,
        surface: &wgpu::Surface<'static>,
        format: wgpu::TextureFormat,
        w: u32,
        h: u32,
        present_mode: wgpu::PresentMode,
    ) {
        surface.configure(
            &self.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: w.max(1),
                height: h.max(1),
                present_mode,
                desired_maximum_frame_latency: 1,
                alpha_mode: wgpu::CompositeAlphaMode::Auto,
                color_space: wgpu::SurfaceColorSpace::Auto,
                view_formats: vec![],
            },
        );
    }
}

struct CachedTexture {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    seq: u64,
    width: u32,
    height: u32,
}

pub struct TileRenderer {
    pipeline: wgpu::RenderPipeline,
    uniforms: wgpu::Buffer,
    uniform_group: wgpu::BindGroup,
    tex_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    dummy: wgpu::BindGroup,
    vertices: wgpu::Buffer,
    textures: HashMap<String, CachedTexture>,
    start: std::time::Instant,
}

impl TileRenderer {
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat) -> TileRenderer {
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tiles"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let vertices = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vertices"),
            size: (std::mem::size_of::<Vertex>() * 6 * MAX_QUADS) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let tex_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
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
        let uniform_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &uniform_layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniforms.as_entire_binding() }],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&uniform_layout), Some(&tex_layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tiles"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Float32, 3 => Float32],
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        // テストパターン用の 1x1 のテクスチャ
        let (_, dummy) = create_texture(gpu, &tex_layout, &sampler, 1, 1);
        TileRenderer {
            pipeline,
            uniforms,
            uniform_group,
            tex_layout,
            sampler,
            dummy,
            vertices,
            textures: HashMap::new(),
            start: std::time::Instant::now(),
        }
    }

    fn create_texture(&self, gpu: &Gpu, w: u32, h: u32) -> (wgpu::Texture, wgpu::BindGroup) {
        create_texture(gpu, &self.tex_layout, &self.sampler, w, h)
    }

    /// 入力元のフレームを GPU に送る(前回から変わったものだけ). 送ったらテクスチャを使う
    fn sync_texture(&mut self, gpu: &Gpu, frames: &FrameStore, source: &str) -> bool {
        let Some(f) = frames.get(source) else { return false };
        if f.width == 0 || f.height == 0 || f.rgba.len() < (f.width * f.height * 4) as usize {
            return false;
        }
        let needs_new = self.textures.get(source).is_none_or(|t| t.width != f.width || t.height != f.height);
        if needs_new {
            let (texture, bind_group) = self.create_texture(gpu, f.width, f.height);
            self.textures.insert(
                source.to_string(),
                CachedTexture { texture, bind_group, seq: 0, width: f.width, height: f.height },
            );
        }
        let t = self.textures.get_mut(source).unwrap();
        if t.seq != f.seq {
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &t.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &f.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * f.width),
                    rows_per_image: Some(f.height),
                },
                wgpu::Extent3d { width: f.width, height: f.height, depth_or_array_layers: 1 },
            );
            t.seq = f.seq;
        }
        true
    }

    /// 使われなくなった入力元のテクスチャを捨てる
    pub fn retain_sources(&mut self, alive: &[&str]) {
        self.textures.retain(|k, _| alive.contains(&k.as_str()));
    }

    /// surface に quads を描いて表示する. 描画先の大きさは size = (幅, 高さ) ピクセル. 表示できなければ false
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        surface: &wgpu::Surface<'static>,
        (w, h): (f32, f32),
        quads: &[Quad],
        frames: &FrameStore,
        clear: wgpu::Color,
    ) -> bool {
        let frame = match surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            _ => return false,
        };
        let view = frame.texture.create_view(&Default::default());

        let quads = &quads[..quads.len().min(MAX_QUADS)];
        let mut verts: Vec<Vertex> = Vec::with_capacity(quads.len() * 6);
        let mut textured = Vec::with_capacity(quads.len());
        for q in quads {
            let has_tex = self.sync_texture(gpu, frames, &q.source);
            textured.push(has_tex);
            let mode = if has_tex { 1.0 } else { 0.0 };
            let x0 = q.x / w * 2.0 - 1.0;
            let x1 = (q.x + q.w) / w * 2.0 - 1.0;
            let y0 = 1.0 - q.y / h * 2.0;
            let y1 = 1.0 - (q.y + q.h) / h * 2.0;
            let v = |x, y, u, vv| Vertex { pos: [x, y], uv: [u, vv], id: q.id, mode };
            verts.extend_from_slice(&[
                v(x0, y0, q.u0, q.v0),
                v(x1, y0, q.u1, q.v0),
                v(x0, y1, q.u0, q.v1),
                v(x0, y1, q.u0, q.v1),
                v(x1, y0, q.u1, q.v0),
                v(x1, y1, q.u1, q.v1),
            ]);
        }
        let time = self.start.elapsed().as_secs_f32();
        gpu.queue.write_buffer(&self.uniforms, 0, bytemuck::bytes_of(&Uniforms { time, _pad: [0.0; 3] }));
        if !verts.is_empty() {
            gpu.queue.write_buffer(&self.vertices, 0, bytemuck::cast_slice(&verts));
        }

        let mut enc = gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            if !verts.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.uniform_group, &[]);
                pass.set_vertex_buffer(0, self.vertices.slice(..));
                for (i, q) in quads.iter().enumerate() {
                    let group = if textured[i] { &self.textures[&q.source].bind_group } else { &self.dummy };
                    pass.set_bind_group(1, group, &[]);
                    let s = (i * 6) as u32;
                    pass.draw(s..s + 6, 0..1);
                }
            }
        }
        gpu.queue.submit([enc.finish()]);
        gpu.queue.present(frame);
        true
    }
}

fn create_texture(
    gpu: &Gpu,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    w: u32,
    h: u32,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("frame"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&Default::default());
    let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
        ],
    });
    (texture, bind_group)
}
