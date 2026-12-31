//! The window's wgpu renderer: the video, letterboxed, with the egui overlay
//! on top.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use winit::window::Window;

use crate::video::VideoPainter;

/// Pixel rectangle (physical pixels) where the video is drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub struct Renderer {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    present_modes: Vec<wgpu::PresentMode>,
    pub video: VideoPainter,
    #[cfg(zero_copy)]
    pub interop: Option<std::sync::Arc<crate::interop::VkInterop>>,
    pub egui: egui_wgpu::Renderer,
    pub adapter_info: String,
    /// Copy the next presented frame to this path (debugging aid).
    pub screenshot: Option<std::path::PathBuf>,
}

fn presentation(modes: &[wgpu::PresentMode], low_latency: bool) -> wgpu::PresentMode {
    use wgpu::PresentMode::{Fifo, Immediate, Mailbox};
    let order = if low_latency {
        [Immediate, Mailbox]
    } else {
        [Mailbox, Immediate]
    };
    order
        .into_iter()
        .find(|mode| modes.contains(mode))
        .unwrap_or(Fifo)
}

impl Renderer {
    pub fn new(window: Arc<Window>, low_latency: bool) -> Result<Self> {
        // Prefer Vulkan (zero-copy PyroWave needs it), then anything.
        let mut found = None;
        // The Android emulator's Vulkan crashes the emulator on wgpu's
        // shaders; its OpenGL ES works.
        let order: &[wgpu::Backends] = if crate::android_emulator() {
            &[wgpu::Backends::GL]
        } else {
            &[wgpu::Backends::VULKAN, wgpu::Backends::all()]
        };
        for &backends in order {
            let mut desc =
                wgpu::InstanceDescriptor::new_with_display_handle(Box::new(window.clone()))
                    .with_env();
            if std::env::var_os("WGPU_BACKEND").is_none() {
                desc.backends = backends;
            }
            let instance = wgpu::Instance::new(desc);
            let Ok(surface) = instance.create_surface(window.clone()) else {
                continue;
            };
            if let Ok(adapter) =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                    ..Default::default()
                }))
            {
                found = Some((instance, surface, adapter));
                break;
            }
        }
        let (_instance, surface, adapter) = found.context("no compatible GPU adapter")?;
        let info = adapter.get_info();
        let adapter_info = format!("{} ({:?})", info.name, info.backend);
        // DMA-BUF import lets VAAPI frames be drawn without copies.
        let required_features = adapter.features() & wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
        let (device, queue) = pollster::block_on(
            adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("oriel"),
                required_features,
                // No compute: what OpenGL ES (the Android emulator) offers,
                // with the adapter's real texture size for 4K video.
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits())
                    .using_alignment(adapter.limits()),
                ..Default::default()
            }),
        )?;

        // A failed surface reconfigure (seen on Android when the GPU is
        // busy) is retried on the next frame; in release builds log GPU
        // errors instead of ending the app. Debug builds keep panicking.
        if !cfg!(debug_assertions) {
            device.on_uncaptured_error(std::sync::Arc::new(|e: wgpu::Error| {
                tracing::error!("GPU error: {e}");
            }));
        }
        #[cfg(zero_copy)]
        let interop = crate::interop::VkInterop::new(&adapter, &device);
        let caps = surface.get_capabilities(&adapter);
        // Plain 8-bit formats: the shader outputs gamma-encoded values.
        let preferred = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ];
        tracing::debug!(formats = ?caps.formats, "surface formats");
        let format = preferred
            .into_iter()
            .find(|f| caps.formats.contains(f))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| anyhow!("surface has no formats"))?;
        let present_mode = presentation(&caps.present_modes, low_latency);
        let usage = if caps.usages.contains(wgpu::TextureUsages::COPY_SRC) {
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
        } else {
            wgpu::TextureUsages::RENDER_ATTACHMENT
        };
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            // macOS keeps both of two drawables while a window comes back
            // (from another Space): asking for the next one then blocks the
            // main thread for its whole one-second timeout. A third avoids
            // that; with Immediate presentation it adds no queueing.
            desired_maximum_frame_latency: if cfg!(target_os = "macos") { 2 } else { 1 },
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            color_space: Default::default(),
        };
        surface.configure(&device, &config);
        tracing::info!(adapter = %adapter_info, ?format, ?present_mode, "renderer ready");

        let video = VideoPainter::new(&device, &queue, format);
        let egui = egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
        Ok(Self {
            device,
            queue,
            surface,
            config,
            present_modes: caps.present_modes,
            video,
            #[cfg(zero_copy)]
            interop,
            egui,
            adapter_info,
            screenshot: None,
        })
    }

    pub fn set_low_latency(&mut self, enabled: bool) {
        let mode = presentation(&self.present_modes, enabled);
        if self.config.present_mode != mode {
            self.config.present_mode = mode;
            self.surface.configure(&self.device, &self.config);
            tracing::info!(?mode, "changed presentation mode");
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn render(
        &mut self,
        viewport: Option<Viewport>,
        egui_ctx: &egui::Context,
        mut output: egui::FullOutput,
    ) -> Result<()> {
        // egui sends each texture change once; apply them even when this
        // frame cannot be drawn (occluded windows, startup), or later frames
        // refer to textures that never arrived.
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.egui
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let result = self.draw(viewport, egui_ctx, &output);
        for id in &output.textures_delta.free {
            self.egui.free_texture(id);
        }
        output.textures_delta.clear();
        result
    }

    /// Hand the uploads queued so far to the GPU without drawing. wgpu
    /// keeps each upload's staging copy until the next submit, so frames
    /// uploaded while nothing can be drawn (a hidden window that was not
    /// reported as occluded) piled up without bound: gigabytes an hour.
    fn flush(&self) {
        self.queue.submit(std::iter::empty());
    }

    fn draw(
        &mut self,
        viewport: Option<Viewport>,
        egui_ctx: &egui::Context,
        output: &egui::FullOutput,
    ) -> Result<()> {
        let asked = std::time::Instant::now();
        let current = self.surface.get_current_texture();
        // macOS holds this up (up to a second) while the window cannot be
        // seen, e.g. during a switch between Spaces.
        if asked.elapsed() > std::time::Duration::from_millis(50) {
            tracing::warn!(
                ms = asked.elapsed().as_millis() as u64,
                "waited for a window buffer"
            );
        }
        let texture = match current {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                self.flush();
                return Ok(());
            }
            other => {
                // Occluded is routine (a hidden window).
                if matches!(other, wgpu::CurrentSurfaceTexture::Occluded) {
                    tracing::trace!("skipping a frame: {other:?}");
                } else {
                    tracing::debug!("skipping a frame: {other:?}");
                }
                self.flush();
                return Ok(());
            }
        };
        let view = texture.texture.create_view(&Default::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            // The picture may extend past the window (zoomed in): draw the
            // part inside it.
            let shown = viewport.and_then(|vp| {
                let (sw, sh) = (self.config.width as f32, self.config.height as f32);
                let (x0, y0) = (vp.x.max(0.0), vp.y.max(0.0));
                let (x1, y1) = ((vp.x + vp.w).min(sw), (vp.y + vp.h).min(sh));
                (x1 - x0 >= 1.0 && y1 - y0 >= 1.0 && vp.w > 0.0 && vp.h > 0.0).then(|| {
                    let uv = [
                        (x0 - vp.x) / vp.w,
                        (y0 - vp.y) / vp.h,
                        (x1 - x0) / vp.w,
                        (y1 - y0) / vp.h,
                    ];
                    (
                        Viewport {
                            x: x0,
                            y: y0,
                            w: x1 - x0,
                            h: y1 - y0,
                        },
                        uv,
                    )
                })
            });
            if let Some((vp, uv)) = shown {
                pass.set_viewport(vp.x, vp.y, vp.w, vp.h, 0.0, 1.0);
                // The painter's triangle reaches past the viewport, and some
                // phones' GPUs draw that part too: the picture's last row,
                // smeared below it down to the triangle's slanted edge.
                let (x, y) = (vp.x.round() as u32, vp.y.round() as u32);
                pass.set_scissor_rect(
                    x,
                    y,
                    (vp.x + vp.w).round() as u32 - x,
                    (vp.y + vp.h).round() as u32 - y,
                );
                self.video.draw(&mut pass, uv);
            }
        }

        let pixels_per_point = output.pixels_per_point;
        let primitives = egui_ctx.tessellate(output.shapes.clone(), pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };
        let extra = self.egui.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &primitives,
            &screen,
        );
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            self.egui.render(&mut pass, &primitives, &screen);
        }

        let readback = self.screenshot.take().and_then(|path| {
            if !self.config.usage.contains(wgpu::TextureUsages::COPY_SRC) {
                tracing::warn!("surface does not support readback; no screenshot");
                return None;
            }
            let (w, h) = (texture.texture.width(), texture.texture.height());
            let row = (w * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("screenshot"),
                size: (row * h) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                texture.texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(h),
                    },
                },
                texture.texture.size(),
            );
            Some((path, buffer, row, w, h))
        });

        self.queue
            .submit(extra.into_iter().chain(std::iter::once(encoder.finish())));
        self.queue.present(texture);

        if let Some((path, buffer, row, w, h)) = readback {
            self.save_screenshot(&path, &buffer, row, w, h)?;
        }
        Ok(())
    }

    fn save_screenshot(
        &self,
        path: &std::path::Path,
        buffer: &wgpu::Buffer,
        row: u32,
        w: u32,
        h: u32,
    ) -> Result<()> {
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        let data = slice.get_mapped_range()?;
        let bgr = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            let line = &data[(y * row) as usize..(y * row + w * 4) as usize];
            for px in line.chunks(4) {
                if bgr {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                } else {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
        }
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        let mut png = png::Encoder::new(file, w, h);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header()?.write_image_data(&rgba)?;
        tracing::info!(path = %path.display(), "saved screenshot");
        Ok(())
    }
}

/// Fit `video` into `window` keeping the aspect ratio. Never upscale
/// fractionally by less than one physical pixel of slack: if the video fits
/// at 1:1 it is drawn at 1:1, keeping text sharp.
pub fn letterbox(window: (u32, u32), video: (u32, u32)) -> Viewport {
    let (ww, wh) = (window.0 as f32, window.1 as f32);
    let (vw, vh) = (video.0 as f32, video.1 as f32);
    let scale = (ww / vw).min(wh / vh);
    let scale = if (scale - 1.0).abs() < 0.02 {
        1.0
    } else {
        scale
    };
    let (w, h) = ((vw * scale).round(), (vh * scale).round());
    Viewport {
        x: ((ww - w) / 2.0).floor(),
        y: ((wh - h) / 2.0).floor(),
        w,
        h,
    }
}

#[cfg(test)]
mod tests {
    use super::presentation;
    use wgpu::PresentMode::{Fifo, Immediate, Mailbox};

    #[test]
    fn immediate_when_available_and_requested() {
        let modes = [Mailbox, Fifo, Immediate];
        assert_eq!(presentation(&modes, false), Mailbox);
        assert_eq!(presentation(&modes, true), Immediate);
        assert_eq!(presentation(&[Mailbox, Fifo], true), Mailbox);
        assert_eq!(presentation(&[Fifo], true), Fifo);
    }
}
