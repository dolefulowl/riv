//! Rendering: one texture per photo, one rectangle per texture.

use crate::layout::Rect;
use crate::loader::Mip;

const SHADER: &str = r#"
struct Out { @builtin(position) pos: vec4f, @location(0) uv: vec2f, @location(1) a: f32 }
@vertex fn vs(@builtin(vertex_index) i: u32, @location(0) r: vec4f, @location(1) a: f32) -> Out {
    let uv = vec2f(f32(i & 1u), f32(i >> 1u));
    return Out(vec4f(r.xy + uv * r.zw, 0.0, 1.0), uv, a);
}
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@fragment fn fs(v: Out) -> @location(0) vec4f {
    return textureSample(t, s, v.uv) * vec4f(1.0, 1.0, 1.0, v.a);
}
"#;

pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub max_side: u32,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    instances: wgpu::Buffer,
    placeholder: wgpu::BindGroup,
    broken: wgpu::BindGroup,
    frame: wgpu::BindGroup,
}

pub struct Texture {
    tex: wgpu::Texture,
    bind: wgpu::BindGroup,
    pub bytes: u64,
}

/// Uploads to the GPU in parts, so that a large photo does not cause a stutter.
pub struct Upload {
    tex: Texture,
    mips: Vec<Mip>,
    mip: usize,
    row: u32,
}

pub enum Paint<'a> {
    Photo(&'a Texture),
    Loading,
    Broken,
    /// The frame around the chosen photo.
    Frame,
}

impl Upload {
    pub fn finish(self) -> Texture {
        // Freeing a hundred megabytes takes milliseconds; the frame does not wait for it.
        let mips = self.mips;
        if self.tex.bytes > 8 << 20 {
            std::thread::spawn(move || drop(mips));
        }
        self.tex
    }
}

impl Gpu {
    pub fn new(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> Gpu {
        let max_side = adapter.limits().max_texture_dimension_2d.min(16384);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits {
                max_texture_dimension_2d: max_side,
                ..Default::default()
            },
            ..Default::default()
        }))
        .expect("cannot open the GPU");
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 20,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32],
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let instances = instance_buffer(&device, 1024);
        let solid = |c: [u8; 4]| {
            let m = [Mip { w: 1, h: 1, data: c.to_vec() }];
            let t = create(&device, &layout, &sampler, &m);
            write(&queue, &t.tex, 0, 0, 1, &m[0]);
            t.bind
        };
        let placeholder = solid([38, 40, 46, 255]);
        let broken = solid([90, 36, 40, 255]);
        let frame = solid([130, 180, 255, 255]);
        Gpu { device, queue, max_side, pipeline, layout, sampler, instances, placeholder, broken, frame }
    }

    pub fn upload(&self, mips: Vec<Mip>) -> Upload {
        let tex = create(&self.device, &self.layout, &self.sampler, &mips);
        Upload { tex, mips, mip: 0, row: 0 }
    }

    /// Sends about budget bytes at most. true means the texture is complete.
    pub fn step(&self, u: &mut Upload, budget: &mut usize) -> bool {
        while let Some(m) = u.mips.get(u.mip) {
            if *budget == 0 {
                return false;
            }
            let stride = m.w as usize * 4;
            let rows = (*budget).div_ceil(stride).min((m.h - u.row) as usize) as u32;
            write(&self.queue, &u.tex.tex, u.mip as u32, u.row, rows, m);
            *budget = budget.saturating_sub(rows as usize * stride);
            u.row += rows;
            if u.row == m.h {
                (u.mip, u.row) = (u.mip + 1, 0);
            }
        }
        true
    }

    pub fn draw(&mut self, view: &wgpu::TextureView, screen: (f64, f64), items: &[(Rect, f32, Paint)]) {
        let inst: Vec<[f32; 5]> = items
            .iter()
            .map(|(r, alpha, _)| {
                // Edges are snapped to pixels: at 1:1 scale the picture stays crisp.
                let (x0, y0) = (r.x.round(), r.y.round());
                let (x1, y1) = ((r.x + r.w).round().max(x0 + 1.0), (r.y + r.h).round().max(y0 + 1.0));
                [
                    (x0 / screen.0 * 2.0 - 1.0) as f32,
                    (1.0 - y0 / screen.1 * 2.0) as f32,
                    ((x1 - x0) / screen.0 * 2.0) as f32,
                    (-(y1 - y0) / screen.1 * 2.0) as f32,
                    *alpha,
                ]
            })
            .collect();
        let bytes: &[u8] = bytemuck::cast_slice(&inst);
        if bytes.len() as u64 > self.instances.size() {
            self.instances = instance_buffer(&self.device, inst.len().next_power_of_two());
        }
        self.queue.write_buffer(&self.instances, 0, bytes);
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color { r: 0.006, g: 0.007, b: 0.009, a: 1.0 }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, self.instances.slice(..));
            for (i, (_, _, p)) in items.iter().enumerate() {
                let bind = match p {
                    Paint::Photo(t) => &t.bind,
                    Paint::Loading => &self.placeholder,
                    Paint::Broken => &self.broken,
                    Paint::Frame => &self.frame,
                };
                pass.set_bind_group(0, bind, &[]);
                pass.draw(0..4, i as u32..i as u32 + 1);
            }
        }
        self.queue.submit([enc.finish()]);
    }
}

fn instance_buffer(device: &wgpu::Device, n: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: n as u64 * 20,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn create(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    mips: &[Mip],
) -> Texture {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: mips[0].w, height: mips[0].h, depth_or_array_layers: 1 },
        mip_level_count: mips.len() as u32,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&tex.create_view(&Default::default())),
            },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
        ],
    });
    Texture { tex, bind, bytes: mips.iter().map(|m| m.data.len() as u64).sum() }
}

fn write(queue: &wgpu::Queue, tex: &wgpu::Texture, mip: u32, row: u32, rows: u32, m: &Mip) {
    let stride = m.w as usize * 4;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: mip,
            origin: wgpu::Origin3d { x: 0, y: row, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        &m.data[row as usize * stride..(row + rows) as usize * stride],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride as u32),
            rows_per_image: None,
        },
        wgpu::Extent3d { width: m.w, height: rows, depth_or_array_layers: 1 },
    );
}
