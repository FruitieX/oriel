//! Pictures for the OpenXR compositor, which puts them in the room as flat
//! rectangles ("quad layers"). It samples them itself, once and at the last
//! moment, which keeps text sharper than drawing the rectangles into the
//! eyes' pictures would.

use std::time::Duration;

use anyhow::Result;
use ash::vk::{self, Handle};
use glam::{Quat, Vec2, Vec3};
use openxr as xr;
use wgpu::hal::{self, api::Vulkan};

use crate::xr::{Session, Xr};

/// A ring of pictures of one size; the compositor shows the last finished
/// one.
pub struct Picture {
    swapchain: xr::Swapchain<xr::Vulkan>,
    textures: Vec<wgpu::Texture>,
    pub size: (u32, u32),
    mips: u32,
    /// Asked for with smaller versions.
    smooth: bool,
    /// Something was drawn.
    ready: bool,
}

impl Picture {
    /// With `smooth`, smaller versions are kept too, which screens seen
    /// smaller than their size need not to flicker.
    pub fn new(xr: &Xr, size: (u32, u32), smooth: bool) -> Result<Self> {
        let mut mips = if smooth {
            // Down to an eighth.
            (size.0.min(size.1).max(1).ilog2() + 1).min(4)
        } else {
            1
        };
        let raw_format = match xr.format {
            wgpu::TextureFormat::Bgra8UnormSrgb => vk::Format::B8G8R8A8_SRGB,
            _ => vk::Format::R8G8B8A8_SRGB,
        };
        let create = |mips| {
            xr.session.create_swapchain(&xr::SwapchainCreateInfo {
                create_flags: xr::SwapchainCreateFlags::EMPTY,
                usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                    | xr::SwapchainUsageFlags::SAMPLED
                    | xr::SwapchainUsageFlags::TRANSFER_SRC,
                format: raw_format.as_raw() as u32,
                sample_count: 1,
                width: size.0,
                height: size.1,
                face_count: 1,
                array_size: 1,
                mip_count: mips,
            })
        };
        let swapchain = match create(mips) {
            Err(e) if mips > 1 => {
                tracing::warn!("the VR runtime takes no smaller versions of pictures: {e}");
                mips = 1;
                create(mips)?
            }
            result => result?,
        };
        let extent = wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        };
        let textures = swapchain
            .enumerate_images()?
            .into_iter()
            .map(|image| {
                // SAFETY: the image has what is described here, and belongs
                // to the swapchain, which is dropped after it (and its use).
                unsafe {
                    let hal = xr.device.as_hal::<Vulkan>().expect("made for Vulkan");
                    let texture = hal.texture_from_raw(
                        vk::Image::from_raw(image as _),
                        &hal::TextureDescriptor {
                            label: Some("vr picture"),
                            size: extent,
                            mip_level_count: mips,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: xr.format,
                            usage: wgpu::TextureUses::COLOR_TARGET
                                | wgpu::TextureUses::RESOURCE
                                | wgpu::TextureUses::COPY_SRC,
                            memory_flags: hal::MemoryFlags::empty(),
                            view_formats: vec![],
                        },
                        Some(Box::new(|| {})),
                        hal::vulkan::TextureMemory::External,
                    );
                    drop(hal);
                    xr.device.create_texture_from_hal::<Vulkan>(
                        texture,
                        &wgpu::TextureDescriptor {
                            label: Some("vr picture"),
                            size: extent,
                            mip_level_count: mips,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format: xr.format,
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                                | wgpu::TextureUsages::TEXTURE_BINDING
                                | wgpu::TextureUsages::COPY_SRC,
                            view_formats: &[],
                        },
                        // The state the runtime hands images out in, and
                        // wants them back in.
                        wgpu::TextureUses::COLOR_TARGET,
                    )
                }
            })
            .collect();
        Ok(Self {
            swapchain,
            textures,
            size,
            mips,
            smooth,
            ready: false,
        })
    }

    pub fn smooth(&self) -> bool {
        self.smooth
    }

    /// Draw a new picture. `draw` gets the view to draw to and an encoder,
    /// and returns further command buffers to submit first.
    pub fn draw(
        &mut self,
        xr: &Xr,
        blitter: &Blitter,
        capture: Option<&mut Option<Capture>>,
        draw: impl FnOnce(&wgpu::TextureView, &mut wgpu::CommandEncoder) -> Vec<wgpu::CommandBuffer>,
    ) -> Result<()> {
        let index = self.swapchain.acquire_image()? as usize;
        self.swapchain.wait_image(xr::Duration::from_nanos(
            Duration::from_secs(1).as_nanos() as i64
        ))?;
        let texture = &self.textures[index];
        let mut encoder = xr.device.create_command_encoder(&Default::default());
        let level = |mip| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: mip,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let first = draw(&level(0), &mut encoder);
        for mip in 1..self.mips {
            blitter.blit(&xr.device, &mut encoder, &level(mip - 1), &level(mip), true);
        }
        if let Some(capture) = capture {
            *capture = Some(Capture::new(&xr.device, &mut encoder, texture));
        }
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::wgt::TextureTransition {
                texture,
                selector: None,
                state: wgpu::TextureUses::COLOR_TARGET,
            }),
        );
        xr.queue
            .submit(first.into_iter().chain(std::iter::once(encoder.finish())));
        self.swapchain.release_image()?;
        self.ready = true;
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn sub_image(&self) -> xr::SwapchainSubImage<'_, xr::Vulkan> {
        xr::SwapchainSubImage::new()
            .swapchain(&self.swapchain)
            .image_array_index(0)
            .image_rect(xr::Rect2Di {
                offset: xr::Offset2Di { x: 0, y: 0 },
                extent: xr::Extent2Di {
                    width: self.size.0 as i32,
                    height: self.size.1 as i32,
                },
            })
    }

    /// The layer that shows the picture at a place.
    pub fn layer<'a>(
        &'a self,
        space: &'a xr::Space,
        at: Place,
        alpha: Alpha,
    ) -> xr::CompositionLayerQuad<'a, xr::Vulkan> {
        let flags = match alpha {
            Alpha::Opaque => xr::CompositionLayerFlags::EMPTY,
            Alpha::Premultiplied => xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA,
        };
        xr::CompositionLayerQuad::new()
            .layer_flags(flags)
            .space(space)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(self.sub_image())
            .pose(at.pose())
            .size(xr::Extent2Df {
                width: at.size.x,
                height: at.size.y,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alpha {
    Opaque,
    Premultiplied,
}

/// Where a rectangle is: its middle, direction, and size in metres.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    pub centre: Vec3,
    pub rotation: Quat,
    pub size: Vec2,
}

impl Place {
    fn pose(&self) -> xr::Posef {
        let (q, p) = (self.rotation.normalize(), self.centre);
        xr::Posef {
            orientation: xr::Quaternionf {
                x: q.x,
                y: q.y,
                z: q.z,
                w: q.w,
            },
            position: xr::Vector3f {
                x: p.x,
                y: p.y,
                z: p.z,
            },
        }
    }

    /// The point hit by a ray, from 0 to 1 right and down.
    pub fn hit(&self, origin: Vec3, direction: Vec3) -> Option<Vec2> {
        let normal = self.rotation * Vec3::Z;
        let towards = direction.dot(normal);
        if towards > -1e-4 {
            return None;
        }
        let distance = (self.centre - origin).dot(normal) / towards;
        let local = self.rotation.inverse() * (origin + direction * distance - self.centre);
        let at = Vec2::new(local.x, -local.y) / self.size + 0.5;
        (distance > 0.0 && at.cmpge(Vec2::ZERO).all() && at.cmple(Vec2::ONE).all()).then_some(at)
    }
}

/// Copies one texture over another of any size.
pub struct Blitter {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    linear: wgpu::Sampler,
    nearest: wgpu::Sampler,
}

const BLIT: &str = r#"
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    out.uv = uv;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(source, samp, in.uv);
}
"#;

impl Blitter {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit"),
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
            label: Some("blit"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blit"),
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
                targets: &[Some(format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        Self {
            pipeline,
            layout,
            linear: sampler(wgpu::FilterMode::Linear),
            nearest: sampler(wgpu::FilterMode::Nearest),
        }
    }

    pub fn blit(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        from: &wgpu::TextureView,
        to: &wgpu::TextureView,
        linear: bool,
    ) {
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(from),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(if linear {
                        &self.linear
                    } else {
                        &self.nearest
                    }),
                },
            ],
        });
        let mut pass = clear(encoder, to, wgpu::Color::TRANSPARENT);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }
}

/// Start a pass on a cleared target.
pub fn clear<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    color: wgpu::Color,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("vr picture"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(color),
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    })
}

/// A picture read back, for tests.
pub struct Capture {
    buffer: wgpu::Buffer,
    row: u32,
    size: (u32, u32),
    bgr: bool,
}

impl Capture {
    fn new(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) -> Self {
        let size = (texture.width(), texture.height());
        let row = (size.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("capture"),
            size: (row * size.1) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(size.1),
                },
            },
            texture.size(),
        );
        Self {
            buffer,
            row,
            size,
            bgr: texture.format() == wgpu::TextureFormat::Bgra8UnormSrgb,
        }
    }

    /// As RGBA, once the commands were submitted.
    pub fn read(self, device: &wgpu::Device) -> Result<((u32, u32), Vec<u8>)> {
        let slice = self.buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        device.poll(wgpu::PollType::wait_indefinitely())?;
        let data = slice.get_mapped_range()?;
        let mut rgba = Vec::with_capacity((self.size.0 * self.size.1 * 4) as usize);
        for line in data.chunks(self.row as usize) {
            for px in line[..self.size.0 as usize * 4].chunks(4) {
                if self.bgr {
                    rgba.extend([px[2], px[1], px[0], px[3]]);
                } else {
                    rgba.extend(px);
                }
            }
        }
        Ok((self.size, rgba))
    }
}

/// An empty picture behind everything. SteamVR shows the room only where
/// such a layer of the eyes' pictures lets it through, not around quads
/// alone.
pub struct Backdrop(Picture);

impl Backdrop {
    pub fn new(xr: &Xr, blitter: &Blitter) -> Result<Self> {
        let mut picture = Picture::new(xr, (64, 64), false)?;
        picture.draw(xr, blitter, None, |view, encoder| {
            clear(encoder, view, wgpu::Color::TRANSPARENT);
            Vec::new()
        })?;
        Ok(Self(picture))
    }

    pub fn views(
        &self,
        views: &[xr::View],
    ) -> Vec<xr::CompositionLayerProjectionView<'_, xr::Vulkan>> {
        views
            .iter()
            .map(|v| {
                xr::CompositionLayerProjectionView::new()
                    .pose(v.pose)
                    .fov(v.fov)
                    .sub_image(self.0.sub_image())
            })
            .collect()
    }
}

/// A place to measure from.
pub fn local_space(session: &Session, kind: xr::ReferenceSpaceType) -> Result<xr::Space> {
    Ok(session.create_reference_space(kind, xr::Posef::IDENTITY)?)
}
