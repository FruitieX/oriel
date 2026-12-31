//! Draws video: YUV planes (uploaded, or on the GPU already) to RGB.

use oriel_media::{ColorMatrix, DecodedFrame, PlaneFormat};

use crate::decode::Picture;

const SHADER: &str = r#"
struct Params {
    // kr, kb, full_range, nv12
    m: vec4<f32>,
    // srgb_target
    o: vec4<f32>,
    // The part of the picture shown: origin and size in texture coordinates.
    uv: vec4<f32>,
};
@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    out.uv = params.uv.xy + uv * params.uv.zw;
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    var y = textureSample(tex_y, samp, in.uv).r;
    let c = textureSample(tex_u, samp, in.uv);
    let v = textureSample(tex_v, samp, in.uv).r;
    var cb = c.r;
    var cr = select(v, c.g, params.m.w > 0.5);
    if (params.m.z > 0.5) {
        cb = cb - 0.5;
        cr = cr - 0.5;
    } else {
        y = (y - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (cb - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (cr - 128.0 / 255.0) * (255.0 / 224.0);
    }
    let kr = params.m.x;
    let kb = params.m.y;
    let kg = 1.0 - kr - kb;
    let r = y + 2.0 * (1.0 - kr) * cr;
    let b = y + 2.0 * (1.0 - kb) * cb;
    let g = y - (2.0 * kb * (1.0 - kb) * cb + 2.0 * kr * (1.0 - kr) * cr) / kg;
    var rgb = clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
    if (params.o.x > 0.5) {
        rgb = srgb_to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

struct VideoTextures {
    format: PlaneFormat,
    size: (u32, u32),
    planes: Vec<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Current {
    Cpu((u32, u32)),
    #[cfg_attr(not(zero_copy), allow(dead_code))]
    Gpu(usize, (u32, u32)),
}

/// The picture of one surface, and what it takes to draw it.
pub struct VideoPainter {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    dummy: wgpu::Texture,
    video: Option<VideoTextures>,
    /// Bind groups for zero-copy plane sets, by set identity.
    #[cfg(zero_copy)]
    gpu_sets: std::collections::HashMap<
        usize,
        (std::sync::Weak<crate::interop::PlaneSet>, wgpu::BindGroup),
    >,
    /// The picture to draw: CPU-uploaded planes, or a GPU plane set.
    current: Option<Current>,
    /// Recently shown GPU pictures, kept until the GPU is surely done
    /// sampling them (a VAAPI surface is reused once released).
    #[cfg(zero_copy)]
    shown: std::collections::VecDeque<crate::decode::GpuPicture>,
    srgb_target: bool,
}

impl VideoPainter {
    /// Draws into targets of `format`.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv params"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dummy = plane_texture(device, wgpu::TextureFormat::R8Unorm, 1, 1);
        Self {
            device: device.clone(),
            queue: queue.clone(),
            pipeline,
            layout,
            sampler,
            params,
            dummy,
            video: None,
            #[cfg(zero_copy)]
            gpu_sets: Default::default(),
            #[cfg(zero_copy)]
            shown: Default::default(),
            current: None,
            srgb_target: format.is_srgb(),
        }
    }

    /// Size of the picture, once there is one.
    pub fn size(&self) -> Option<(u32, u32)> {
        match self.current? {
            Current::Cpu(size) | Current::Gpu(_, size) => Some(size),
        }
    }

    /// Take a new picture to draw from now on.
    pub fn show(&mut self, picture: Picture) {
        match picture {
            Picture::Cpu(frame) => self.upload(&frame),
            #[cfg(zero_copy)]
            Picture::Gpu(picture) => self.show_gpu(picture),
        }
    }

    /// Draw the part of the picture at `uv` (origin and size, 0 to 1) over
    /// the pass's whole viewport. The last call before submitting decides
    /// the part.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, uv: [f32; 4]) {
        let bind_group = match self.current {
            Some(Current::Cpu(_)) => self.video.as_ref().map(|v| &v.bind_group),
            #[cfg(zero_copy)]
            Some(Current::Gpu(key, _)) => self.gpu_sets.get(&key).map(|(_, b)| b),
            _ => None,
        };
        let Some(bind_group) = bind_group else {
            return;
        };
        let bytes: Vec<u8> = uv.iter().flat_map(|f| f.to_le_bytes()).collect();
        self.queue.write_buffer(&self.params, 32, &bytes);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Show a zero-copy plane set.
    #[cfg(zero_copy)]
    fn show_gpu(&mut self, picture: crate::decode::GpuPicture) {
        let set = &picture.set;
        let key = std::sync::Arc::as_ptr(set) as usize;
        self.gpu_sets.retain(|_, (weak, _)| weak.strong_count() > 0);
        if !self.gpu_sets.contains_key(&key) {
            let views: Vec<_> = set
                .textures
                .iter()
                .map(|t| t.create_view(&Default::default()))
                .collect();
            let dummy = self.dummy.create_view(&Default::default());
            let bind_group =
                self.bind_planes([&views[0], &views[1], views.get(2).unwrap_or(&dummy)]);
            self.gpu_sets
                .insert(key, (std::sync::Arc::downgrade(set), bind_group));
        }
        self.write_params(picture.matrix, picture.full_range, set.nv12);
        self.current = Some(Current::Gpu(key, set.size));
        self.shown.push_back(picture);
        while self.shown.len() > 3 {
            self.shown.pop_front();
        }
    }

    fn write_params(&self, matrix: ColorMatrix, full_range: bool, nv12: bool) {
        let (kr, kb) = match matrix {
            ColorMatrix::Bt601 => (0.299f32, 0.114f32),
            ColorMatrix::Bt709 => (0.2126, 0.0722),
            ColorMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let params: [f32; 8] = [
            kr,
            kb,
            full_range as u32 as f32,
            nv12 as u32 as f32,
            self.srgb_target as u32 as f32,
            0.0,
            0.0,
            0.0,
        ];
        let bytes: Vec<u8> = params.iter().flat_map(|f| f.to_le_bytes()).collect();
        self.queue.write_buffer(&self.params, 0, &bytes);
    }

    /// Upload a decoded frame's planes.
    fn upload(&mut self, frame: &DecodedFrame) {
        let size = (frame.width(), frame.height());
        if self
            .video
            .as_ref()
            .is_none_or(|v| v.size != size || v.format != frame.format)
        {
            self.video = Some(self.create_video(frame.format, size));
        }
        let video = self.video.as_ref().unwrap();
        for (i, texture) in video.planes.iter().enumerate().take(frame.plane_count()) {
            let (data, stride) = frame.plane(i);
            let (w, h) = frame.plane_size(i);
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.write_params(
            frame.matrix,
            frame.full_range,
            frame.format == PlaneFormat::Nv12,
        );
        self.current = Some(Current::Cpu(size));
    }

    fn bind_planes(&self, views: [&wgpu::TextureView; 3]) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(views[2]),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.params.as_entire_binding(),
                },
            ],
        })
    }

    fn create_video(&self, format: PlaneFormat, (w, h): (u32, u32)) -> VideoTextures {
        let (cw, ch) = match format {
            PlaneFormat::Yuv444p => (w, h),
            _ => (w.div_ceil(2), h.div_ceil(2)),
        };
        let planes = match format {
            PlaneFormat::Nv12 => vec![
                plane_texture(&self.device, wgpu::TextureFormat::R8Unorm, w, h),
                plane_texture(&self.device, wgpu::TextureFormat::Rg8Unorm, cw, ch),
            ],
            PlaneFormat::Yuv420p | PlaneFormat::Yuv444p => vec![
                plane_texture(&self.device, wgpu::TextureFormat::R8Unorm, w, h),
                plane_texture(&self.device, wgpu::TextureFormat::R8Unorm, cw, ch),
                plane_texture(&self.device, wgpu::TextureFormat::R8Unorm, cw, ch),
            ],
        };
        let view = |t: &wgpu::Texture| t.create_view(&Default::default());
        let views: Vec<_> = planes.iter().map(view).collect();
        let dummy = view(&self.dummy);
        let bind_group = self.bind_planes([&views[0], &views[1], views.get(2).unwrap_or(&dummy)]);
        VideoTextures {
            format,
            size: (w, h),
            planes,
            bind_group,
        }
    }
}

fn plane_texture(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    w: u32,
    h: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("video plane"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}
