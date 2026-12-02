//! Zero-copy encoder input on Linux: the compositor renders each captured
//! frame into a DMA-BUF, which VAAPI imports, converts to NV12 and encodes
//! (or PyroWave samples) without it passing through the CPU.
//!
//! Which memory layouts (DRM format modifiers) work depends on the GPU and
//! on both drivers, and VAAPI cannot be asked. So [`dmabuf_modifiers`] takes
//! Vulkan's list and tries each one on a small test image; only layouts that
//! come out right are offered to the compositor.

use std::{
    ffi::{CStr, CString, c_int},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    path::PathBuf,
    ptr,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use ash::vk;

use crate::{
    encoder::{alloc_frame, hw_frames},
    ff,
    util::{check, is_eagain},
};

/// `DRM_FORMAT_XRGB8888`: BGRX bytes in memory.
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

/// A captured frame in GPU memory: packed BGRX in a single plane.
#[derive(Debug)]
pub struct CapturedDmabuf {
    /// Unique per buffer (not per frame), so importers can cache it.
    pub id: u64,
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

impl CapturedDmabuf {
    /// Wrap a duplicate of `fd`.
    pub fn new(
        fd: BorrowedFd<'_>,
        (width, height): (u32, u32),
        offset: u32,
        stride: u32,
        modifier: u64,
    ) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            fd: fd.try_clone_to_owned()?,
            width,
            height,
            offset,
            stride,
            modifier,
        })
    }

    /// Wait until the compositor's rendering has finished: Vulkan does not
    /// honour the buffer's implicit fence by itself.
    pub fn wait_rendered(&self, timeout: Duration) -> Result<()> {
        // A DMA-BUF polls readable once its write fences have signalled.
        #[repr(C)]
        struct PollFd {
            fd: c_int,
            events: i16,
            revents: i16,
        }
        unsafe extern "C" {
            fn poll(fds: *mut PollFd, count: std::ffi::c_ulong, timeout_ms: c_int) -> c_int;
        }
        const POLLIN: i16 = 1;
        let mut p = PollFd {
            fd: self.fd.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        match unsafe { poll(&mut p, 1, timeout.as_millis() as c_int) } {
            0 => bail!("the compositor did not finish rendering a frame"),
            // Interrupted: at worst the frame is slightly torn.
            _ => Ok(()),
        }
    }
}

/// The GPU that captured frames are encoded on.
struct Gpu {
    render_node: PathBuf,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
    modifiers: Vec<u64>,
}

fn gpu() -> Option<&'static Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    GPU.get_or_init(|| {
        let started = std::time::Instant::now();
        match probe() {
            Ok(gpu) => {
                tracing::info!(
                    node = %gpu.render_node.display(),
                    modifiers = gpu.modifiers.len(),
                    took = ?started.elapsed(),
                    "captured frames can stay on the GPU"
                );
                Some(gpu)
            }
            Err(e) => {
                tracing::info!("captured frames go through the CPU: {e:#}");
                None
            }
        }
    })
    .as_ref()
}

/// The layouts of BGRX frames that can be encoded without a copy through
/// the CPU; empty if none can. The first call tries them out.
pub fn dmabuf_modifiers() -> &'static [u64] {
    if std::env::var_os("ORIEL_NO_ZERO_COPY").is_some() {
        return &[];
    }
    gpu().map(|g| g.modifiers.as_slice()).unwrap_or_default()
}

/// Vulkan device and driver UUIDs of the GPU the frames are encoded on.
pub(crate) fn gpu_uuids() -> Result<([u8; 16], [u8; 16])> {
    let gpu = gpu().context("no GPU takes captured frames")?;
    Ok((gpu.device_uuid, gpu.driver_uuid))
}

/// The machine's render nodes (`ORIEL_RENDER_NODE` overrides).
fn render_nodes() -> Vec<PathBuf> {
    if let Some(node) = std::env::var_os("ORIEL_RENDER_NODE") {
        return vec![node.into()];
    }
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .map(|e| e.path())
        .collect();
    nodes.sort();
    nodes
}

/// The first render node with a VAAPI driver.
fn vaapi_node() -> Result<&'static PathBuf> {
    static NODE: OnceLock<Option<PathBuf>> = OnceLock::new();
    NODE.get_or_init(|| {
        render_nodes().into_iter().find(|node| {
            open_vaapi(node)
                .map(|mut device| unsafe { ff::av_buffer_unref(&mut device) })
                .inspect_err(|e| tracing::debug!(node = %node.display(), "no VAAPI: {e:#}"))
                .is_ok()
        })
    })
    .as_ref()
    .context("no GPU with a VAAPI driver")
}

/// Open the VAAPI device frames are encoded on.
pub(crate) fn vaapi_device() -> Result<*mut ff::AVBufferRef> {
    open_vaapi(vaapi_node()?)
}

fn open_vaapi(node: &std::path::Path) -> Result<*mut ff::AVBufferRef> {
    use std::os::unix::ffi::OsStrExt;
    if !crate::util::vaapi_libraries() {
        anyhow::bail!("VAAPI is not installed");
    }
    let path = CString::new(node.as_os_str().as_bytes())?;
    let mut device = ptr::null_mut();
    check(
        unsafe {
            ff::av_hwdevice_ctx_create(
                &mut device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                path.as_ptr(),
                ptr::null_mut(),
                0,
            )
        },
        "create VAAPI device",
    )?;
    Ok(device)
}

/// Makes VAAPI surfaces of DMA-BUFs.
struct Importer {
    frames: *mut ff::AVBufferRef,
}

impl Importer {
    unsafe fn new(device: *mut ff::AVBufferRef, w: c_int, h: c_int) -> Result<Self> {
        let frames = unsafe {
            hw_frames(
                device,
                ff::AVPixelFormat::AV_PIX_FMT_VAAPI,
                ff::AVPixelFormat::AV_PIX_FMT_BGR0,
                w,
                h,
                0,
            )?
        };
        Ok(Self { frames })
    }

    /// A VAAPI frame sharing `buf`'s memory.
    unsafe fn import(&self, buf: &CapturedDmabuf) -> Result<*mut ff::AVFrame> {
        unsafe {
            // Reference counted, as FFmpeg keeps the source with the mapping.
            let desc_buf = ff::av_buffer_allocz(size_of::<ff::AVDRMFrameDescriptor>() as _);
            if desc_buf.is_null() {
                bail!("out of memory");
            }
            let desc = &mut *((*desc_buf).data as *mut ff::AVDRMFrameDescriptor);
            desc.nb_objects = 1;
            desc.objects[0].fd = buf.fd.as_raw_fd();
            desc.objects[0].size = (buf.offset as u64 + buf.stride as u64 * buf.height as u64) as _;
            // The real size, when the kernel tells (tiled layouts are padded).
            if let Some(size) = dmabuf_size(&buf.fd) {
                desc.objects[0].size = size as _;
            }
            desc.objects[0].format_modifier = buf.modifier;
            desc.nb_layers = 1;
            desc.layers[0].format = XRGB8888;
            desc.layers[0].nb_planes = 1;
            desc.layers[0].planes[0].object_index = 0;
            desc.layers[0].planes[0].offset = buf.offset as _;
            desc.layers[0].planes[0].pitch = buf.stride as _;

            let mut src = ff::av_frame_alloc();
            (*src).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
            (*src).width = buf.width as c_int;
            (*src).height = buf.height as c_int;
            (*src).buf[0] = desc_buf;
            (*src).data[0] = (*desc_buf).data;
            let mut dst = ff::av_frame_alloc();
            (*dst).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int;
            (*dst).hw_frames_ctx = ff::av_buffer_ref(self.frames);
            let ret = ff::av_hwframe_map(dst, src, ff::AV_HWFRAME_MAP_READ as c_int);
            ff::av_frame_free(&mut src);
            if ret < 0 {
                ff::av_frame_free(&mut dst);
                check(ret, "import a DMA-BUF into VAAPI")?;
            }
            (*dst).width = buf.width as c_int;
            (*dst).height = buf.height as c_int;
            (*dst).colorspace = ff::AVColorSpace::AVCOL_SPC_RGB;
            (*dst).color_range = ff::AVColorRange::AVCOL_RANGE_JPEG;
            (*dst).color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            (*dst).color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            Ok(dst)
        }
    }
}

impl Drop for Importer {
    fn drop(&mut self) {
        unsafe { ff::av_buffer_unref(&mut self.frames) };
    }
}

/// The size of the memory behind a DMA-BUF.
fn dmabuf_size(fd: &OwnedFd) -> Option<u64> {
    use std::io::Seek;
    // Seeking to the end is how the kernel tells; the fd stays open.
    let mut file =
        std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) });
    let size = file.seek(std::io::SeekFrom::End(0)).ok()?;
    let _ = file.seek(std::io::SeekFrom::Start(0));
    (size > 0).then_some(size)
}

/// Converts captured frames to limited-range BT.709 NV12 surfaces on the
/// GPU (VAAPI video processing).
pub(crate) struct Nv12Converter {
    importer: Importer,
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
}

impl Nv12Converter {
    pub(crate) unsafe fn new(device: *mut ff::AVBufferRef, w: c_int, h: c_int) -> Result<Self> {
        unsafe {
            let importer = Importer::new(device, w, h)?;
            let mut conv = Self {
                importer,
                graph: ff::avfilter_graph_alloc(),
                src: ptr::null_mut(),
                sink: ptr::null_mut(),
            };
            if conv.graph.is_null() {
                bail!("out of memory");
            }
            let filter = |name: &CStr| -> Result<*const ff::AVFilter> {
                let f = ff::avfilter_get_by_name(name.as_ptr());
                if f.is_null() {
                    bail!("FFmpeg has no {name:?} filter");
                }
                Ok(f)
            };

            conv.src =
                ff::avfilter_graph_alloc_filter(conv.graph, filter(c"buffer")?, c"in".as_ptr());
            let params = ff::av_buffersrc_parameters_alloc();
            if conv.src.is_null() || params.is_null() {
                bail!("out of memory");
            }
            (*params).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int;
            (*params).width = w;
            (*params).height = h;
            (*params).time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            (*params).hw_frames_ctx = conv.importer.frames;
            (*params).color_space = ff::AVColorSpace::AVCOL_SPC_RGB;
            (*params).color_range = ff::AVColorRange::AVCOL_RANGE_JPEG;
            let ret = ff::av_buffersrc_parameters_set(conv.src, params);
            ff::av_free(params.cast());
            check(ret, "av_buffersrc_parameters_set")?;
            check(
                ff::avfilter_init_dict(conv.src, ptr::null_mut()),
                "init the filter source",
            )?;

            let mut scale = ptr::null_mut();
            check(
                ff::avfilter_graph_create_filter(
                    &mut scale,
                    filter(c"scale_vaapi")?,
                    c"convert".as_ptr(),
                    c"format=nv12:out_color_matrix=bt709:out_color_primaries=bt709:\
                      out_color_transfer=bt709:out_range=limited"
                        .as_ptr(),
                    ptr::null_mut(),
                    conv.graph,
                ),
                "create the VAAPI conversion",
            )?;
            check(
                ff::avfilter_graph_create_filter(
                    &mut conv.sink,
                    filter(c"buffersink")?,
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    conv.graph,
                ),
                "create the filter sink",
            )?;
            check(ff::avfilter_link(conv.src, 0, scale, 0), "avfilter_link")?;
            check(ff::avfilter_link(scale, 0, conv.sink, 0), "avfilter_link")?;
            check(
                ff::avfilter_graph_config(conv.graph, ptr::null_mut()),
                "configure the VAAPI conversion",
            )?;
            Ok(conv)
        }
    }

    /// The frames context of the surfaces [`Self::convert`] returns
    /// (borrowed).
    pub(crate) fn output_frames(&self) -> *mut ff::AVBufferRef {
        unsafe { ff::av_buffersink_get_hw_frames_ctx(self.sink) }
    }

    /// An NV12 VAAPI frame, owned by the caller.
    pub(crate) unsafe fn convert(
        &self,
        buf: &CapturedDmabuf,
        pts: i64,
    ) -> Result<*mut ff::AVFrame> {
        unsafe {
            let mut frame = self.importer.import(buf)?;
            (*frame).pts = pts;
            // Takes over the frame's references.
            let ret = ff::av_buffersrc_add_frame_flags(self.src, frame, 0);
            ff::av_frame_free(&mut frame);
            check(ret, "convert a captured frame")?;
            let mut out = ff::av_frame_alloc();
            let ret = ff::av_buffersink_get_frame(self.sink, out);
            if ret < 0 {
                ff::av_frame_free(&mut out);
                if is_eagain(ret) {
                    bail!("the VAAPI conversion returned no frame");
                }
                check(ret, "convert a captured frame")?;
            }
            Ok(out)
        }
    }
}

impl Drop for Nv12Converter {
    fn drop(&mut self) {
        unsafe { ff::avfilter_graph_free(&mut self.graph) };
    }
}

/// Copies captured frames to CPU memory, for encoders that need them there.
pub struct DmabufReader {
    importer: Importer,
    device: *mut ff::AVBufferRef,
    frame: *mut ff::AVFrame,
    size: (u32, u32),
}

unsafe impl Send for DmabufReader {}

impl DmabufReader {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let mut device = vaapi_device()?;
        let (w, h) = (width as c_int, height as c_int);
        unsafe {
            let importer = match Importer::new(device, w, h) {
                Ok(i) => i,
                Err(e) => {
                    ff::av_buffer_unref(&mut device);
                    return Err(e);
                }
            };
            let mut reader = Self {
                importer,
                device,
                frame: ptr::null_mut(),
                size: (width, height),
            };
            reader.frame = alloc_frame(ff::AVPixelFormat::AV_PIX_FMT_BGR0, w, h)?;
            Ok(reader)
        }
    }

    /// The frame's BGRX pixels and their stride.
    pub fn read(&mut self, buf: &CapturedDmabuf) -> Result<(&[u8], usize)> {
        if (buf.width, buf.height) != self.size {
            bail!("captured frame changed size");
        }
        unsafe {
            let mut hw = self.importer.import(buf)?;
            let ret = ff::av_hwframe_transfer_data(self.frame, hw, 0);
            ff::av_frame_free(&mut hw);
            check(ret, "read back a captured frame")?;
            let stride = (*self.frame).linesize[0] as usize;
            let data =
                std::slice::from_raw_parts((*self.frame).data[0], stride * self.size.1 as usize);
            Ok((data, stride))
        }
    }
}

impl Drop for DmabufReader {
    fn drop(&mut self) {
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

/// Find the GPU and the layouts that survive the trip into VAAPI.
fn probe() -> Result<Gpu> {
    let mut device = vaapi_device()?;
    let result = (|| {
        let node = vaapi_node()?.clone();
        let vulkan = Vulkan::on_node(&node)?;
        // Large enough for a tiled layout to differ from a linear one.
        let (w, h) = (512u32, 256u32);
        let pattern = test_pattern(w, h);
        let converter = unsafe { Nv12Converter::new(device, w as c_int, h as c_int)? };
        let mut modifiers = Vec::new();
        for modifier in vulkan.modifiers() {
            let result = vulkan
                .image(&pattern, w, h, modifier)
                .and_then(|buf| check_conversion(&converter, &buf));
            match result {
                Ok(()) => modifiers.push(modifier),
                Err(e) => tracing::debug!("modifier {modifier:#x} unusable: {e:#}"),
            }
        }
        if modifiers.is_empty() {
            bail!("VAAPI takes none of the GPU's image layouts");
        }
        Ok(Gpu {
            render_node: node,
            device_uuid: vulkan.device_uuid,
            driver_uuid: vulkan.driver_uuid,
            modifiers,
        })
    })();
    unsafe { ff::av_buffer_unref(&mut device) };
    result
}

/// Blocks of different colours (BGRX), so a wrong layout shows.
fn test_pattern(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            out.extend_from_slice(&test_colour(x, y));
        }
    }
    out
}

fn test_colour(x: u32, y: u32) -> [u8; 4] {
    let n = (x / 32).wrapping_mul(7) ^ (y / 32).wrapping_mul(13);
    [
        (n.wrapping_mul(83) % 256) as u8,
        (n.wrapping_mul(151) % 256) as u8,
        (n.wrapping_mul(199) % 256) as u8,
        255,
    ]
}

/// Limited-range BT.709 of a BGRX colour.
fn yuv709([b, g, r, _]: [u8; 4]) -> [f32; 3] {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        16.0 + 219.0 * y,
        128.0 + 224.0 * (b - y) / 1.8556,
        128.0 + 224.0 * (r - y) / 1.5748,
    ]
}

/// Convert a test image and compare the middle of every block.
fn check_conversion(converter: &Nv12Converter, buf: &CapturedDmabuf) -> Result<()> {
    unsafe {
        let mut hw = converter.convert(buf, 0)?;
        let mut sw = ff::av_frame_alloc();
        (*sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
        let ret = ff::av_hwframe_transfer_data(sw, hw, 0);
        ff::av_frame_free(&mut hw);
        let result = check(ret, "read back the test image").and_then(|_| {
            for y in (16..buf.height as usize).step_by(32) {
                for x in (16..buf.width as usize).step_by(32) {
                    let luma = *(*sw).data[0].add(y * (*sw).linesize[0] as usize + x);
                    let uv = (*sw).data[1].add(y / 2 * (*sw).linesize[1] as usize + (x & !1));
                    let got = [luma, *uv, *uv.add(1)];
                    let want = yuv709(test_colour(x as u32, y as u32));
                    if got
                        .iter()
                        .zip(want)
                        .any(|(&got, want)| (got as f32 - want).abs() > 6.0)
                    {
                        bail!("wrong colour at {x},{y}: {got:?} instead of {want:.0?}");
                    }
                }
            }
            Ok(())
        });
        ff::av_frame_free(&mut sw);
        result
    }
}

/// A small Vulkan device that makes test images in a given layout.
pub(crate) struct Vulkan {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    device_uuid: [u8; 16],
    driver_uuid: [u8; 16],
}

impl Vulkan {
    const EXTENSIONS: [&CStr; 4] = [
        ash::ext::image_drm_format_modifier::NAME,
        ash::khr::external_memory_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
        ash::ext::queue_family_foreign::NAME,
    ];

    /// The device behind a render node.
    fn on_node(node: &std::path::Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let rdev = std::fs::metadata(node)?.rdev();
        let minor = ((rdev & 0xff) | ((rdev >> 12) & 0xffffff00)) as i64;
        unsafe {
            let entry = ash::Entry::load().context("load Vulkan")?;
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
            let instance = entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )?;
            let opened = Self::open(&instance, minor);
            match opened {
                Ok((physical, device, pool, device_uuid, driver_uuid)) => Ok(Self {
                    _entry: entry,
                    queue: device.get_device_queue(0, 0),
                    instance,
                    physical,
                    device,
                    pool,
                    device_uuid,
                    driver_uuid,
                }),
                Err(e) => {
                    instance.destroy_instance(None);
                    Err(e)
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    unsafe fn open(
        instance: &ash::Instance,
        minor: i64,
    ) -> Result<(
        vk::PhysicalDevice,
        ash::Device,
        vk::CommandPool,
        [u8; 16],
        [u8; 16],
    )> {
        unsafe {
            for physical in instance.enumerate_physical_devices()? {
                let extensions = instance.enumerate_device_extension_properties(physical)?;
                let has = |name: &CStr| {
                    extensions
                        .iter()
                        .any(|e| e.extension_name_as_c_str() == Ok(name))
                };
                if !has(ash::ext::physical_device_drm::NAME) {
                    continue;
                }
                let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut id = vk::PhysicalDeviceIDProperties::default();
                let mut props = vk::PhysicalDeviceProperties2::default()
                    .push_next(&mut drm)
                    .push_next(&mut id);
                instance.get_physical_device_properties2(physical, &mut props);
                if drm.has_render == vk::FALSE || drm.render_minor != minor {
                    continue;
                }
                if let Some(missing) = Self::EXTENSIONS.iter().find(|e| !has(e)) {
                    bail!("the Vulkan driver lacks {missing:?}");
                }
                let names = Self::EXTENSIONS.map(CStr::as_ptr);
                let priorities = [1.0];
                let queues = [vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(0)
                    .queue_priorities(&priorities)];
                let device = instance.create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .enabled_extension_names(&names),
                    None,
                )?;
                let pool = match device.create_command_pool(
                    &vk::CommandPoolCreateInfo::default().queue_family_index(0),
                    None,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        device.destroy_device(None);
                        return Err(e.into());
                    }
                };
                return Ok((physical, device, pool, id.device_uuid, id.driver_uuid));
            }
            bail!("no Vulkan driver for this GPU")
        }
    }

    /// Single-plane layouts of BGRA images that can be sampled.
    fn modifiers(&self) -> Vec<u64> {
        let format = vk::Format::B8G8R8A8_UNORM;
        let query = |props: &mut Vec<vk::DrmFormatModifierPropertiesEXT>| {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            if !props.is_empty() {
                list = list.drm_format_modifier_properties(props);
            }
            let mut out = vk::FormatProperties2::default().push_next(&mut list);
            unsafe {
                self.instance.get_physical_device_format_properties2(
                    self.physical,
                    format,
                    &mut out,
                )
            };
            list.drm_format_modifier_count as usize
        };
        let mut props = Vec::new();
        let count = query(&mut props);
        props.resize(count, Default::default());
        if count > 0 {
            query(&mut props);
        }
        let wanted = vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::TRANSFER_DST;
        props
            .into_iter()
            .filter(|p| p.drm_format_modifier_plane_count == 1)
            .filter(|p| p.drm_format_modifier_tiling_features.contains(wanted))
            .map(|p| p.drm_format_modifier)
            .collect()
    }

    fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
        let props = unsafe {
            self.instance
                .get_physical_device_memory_properties(self.physical)
        };
        (0..props.memory_type_count)
            .find(|&i| {
                bits & (1 << i) != 0
                    && props.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
            .context("no suitable Vulkan memory")
    }

    /// An image with these BGRX pixels in the given layout.
    fn image(&self, pixels: &[u8], w: u32, h: u32, modifier: u64) -> Result<CapturedDmabuf> {
        // Vulkan objects to destroy whichever way this ends.
        struct Temp<'a> {
            device: &'a ash::Device,
            image: vk::Image,
            image_memory: vk::DeviceMemory,
            buffer: vk::Buffer,
            buffer_memory: vk::DeviceMemory,
            fence: vk::Fence,
        }
        impl Drop for Temp<'_> {
            fn drop(&mut self) {
                // Destroying null handles is allowed.
                unsafe {
                    self.device.destroy_fence(self.fence, None);
                    self.device.destroy_buffer(self.buffer, None);
                    self.device.free_memory(self.buffer_memory, None);
                    self.device.destroy_image(self.image, None);
                    self.device.free_memory(self.image_memory, None);
                }
            }
        }
        let dev = &self.device;
        let mut t = Temp {
            device: dev,
            image: vk::Image::null(),
            image_memory: vk::DeviceMemory::null(),
            buffer: vk::Buffer::null(),
            buffer_memory: vk::DeviceMemory::null(),
            fence: vk::Fence::null(),
        };
        let dma_buf = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        let extent = vk::Extent3D {
            width: w,
            height: h,
            depth: 1,
        };
        unsafe {
            let list = [modifier];
            let mut modifiers =
                vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&list);
            let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(dma_buf);
            t.image = dev.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(extent)
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                    .push_next(&mut modifiers)
                    .push_next(&mut external),
                None,
            )?;
            let req = dev.get_image_memory_requirements(t.image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(dma_buf);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(t.image);
            t.image_memory =
                dev.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(self.memory_type(
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::DEVICE_LOCAL,
                        )?)
                        .push_next(&mut export)
                        .push_next(&mut dedicated),
                    None,
                )?;
            dev.bind_image_memory(t.image, t.image_memory, 0)?;

            t.buffer = dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(pixels.len() as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
            let req = dev.get_buffer_memory_requirements(t.buffer);
            t.buffer_memory = dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(self.memory_type(
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )?),
                None,
            )?;
            dev.bind_buffer_memory(t.buffer, t.buffer_memory, 0)?;
            let map = dev.map_memory(
                t.buffer_memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )?;
            ptr::copy_nonoverlapping(pixels.as_ptr(), map.cast(), pixels.len());
            dev.unmap_memory(t.buffer_memory);

            t.fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let cmd = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?;
            let recorded = self.fill(cmd[0], t.buffer, t.image, extent).and_then(|()| {
                dev.queue_submit(
                    self.queue,
                    &[vk::SubmitInfo::default().command_buffers(&cmd)],
                    t.fence,
                )?;
                dev.wait_for_fences(&[t.fence], true, 2_000_000_000)?;
                Ok(())
            });
            dev.free_command_buffers(self.pool, &cmd);
            recorded?;

            let fd_fn = ash::khr::external_memory_fd::Device::new(&self.instance, dev);
            let fd = fd_fn.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(t.image_memory)
                    .handle_type(dma_buf),
            )?;
            let fd = OwnedFd::from_raw_fd(fd);
            let layout = dev.get_image_subresource_layout(
                t.image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            );
            use std::os::fd::AsFd;
            CapturedDmabuf::new(
                fd.as_fd(),
                (w, h),
                layout.offset as u32,
                layout.row_pitch as u32,
                modifier,
            )
        }
    }

    unsafe fn fill(
        &self,
        cmd: vk::CommandBuffer,
        buffer: vk::Buffer,
        image: vk::Image,
        extent: vk::Extent3D,
    ) -> Result<()> {
        let dev = &self.device;
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        unsafe {
            dev.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(range)],
            );
            dev.cmd_copy_buffer_to_image(
                cmd,
                buffer,
                image,
                vk::ImageLayout::GENERAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(extent)],
            );
            // Hand the image to whoever imports it.
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(0)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .image(image)
                    .subresource_range(range)],
            );
            dev.end_command_buffer(cmd)?;
        }
        Ok(())
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use oriel_proto::Codec;

    use super::*;
    use crate::{ColorMatrix, Decoder, Encoder, EncoderConfig, EncoderInput, HwDevice};

    /// Every usable layout comes out of every zero-copy encoder with the
    /// right picture and colours, and reads back unchanged.
    #[test]
    fn encodes_captured_frames() {
        let modifiers = dmabuf_modifiers();
        if modifiers.is_empty() {
            eprintln!("skipping: no GPU that takes DMA-BUFs");
            return;
        }
        eprintln!("modifiers: {modifiers:x?}");
        let (w, h) = (1280u32, 720u32);
        let pattern = test_pattern(w, h);
        let vulkan = Vulkan::on_node(vaapi_node().unwrap()).unwrap();
        for &modifier in modifiers {
            let buf = vulkan.image(&pattern, w, h, modifier).unwrap();
            buf.wait_rendered(Duration::from_secs(1)).unwrap();
            let mut reader = DmabufReader::new(w, h).unwrap();
            let (data, stride) = reader.read(&buf).unwrap();
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let px = &data[y * stride + x * 4..][..3];
                    assert_eq!(px, &pattern[(y * w as usize + x) * 4..][..3], "{x},{y}");
                }
            }
            // In this order with `reader` alive, HEVC after H.264 hung the GPU
            // (see `settle_after_h264`).
            for codec in [Codec::H264, Codec::Hevc, Codec::PyroWave] {
                let mut enc = match Encoder::open(&EncoderConfig {
                    codec,
                    width: w,
                    height: h,
                    fps: 60,
                    bitrate_kbps: 100_000,
                    device: HwDevice::Dmabuf,
                    encoder: None,
                    full_chroma: false,
                    software: false,
                }) {
                    Ok(e) if !e.wants_cpu_input() => e,
                    _ => {
                        eprintln!("skipping {codec:?}: no zero-copy encoder");
                        continue;
                    }
                };
                let mut dec = Decoder::open(codec, w, h, false).unwrap();
                let mut frame = None;
                let mut times = Vec::new();
                for n in 0..10 {
                    let out = enc
                        .encode(EncoderInput::Dmabuf(&buf), n == 0)
                        .unwrap()
                        .expect("a frame for every frame");
                    times.push(out.encode_us);
                    frame = dec.decode(&out.data).unwrap();
                }
                let frame = frame.unwrap();
                eprintln!("{modifier:#x} {} µs per frame: {times:?}", enc.name());
                assert_eq!(frame.matrix, ColorMatrix::Bt709);
                let (luma, stride) = frame.plane(0);
                for y in (16..h as usize).step_by(32) {
                    for x in (16..w as usize).step_by(32) {
                        let [want, ..] = yuv709(test_colour(x as u32, y as u32));
                        let mut got = luma[y * stride + x] as f32;
                        if frame.full_range {
                            got = 16.0 + got * 219.0 / 255.0;
                        }
                        assert!(
                            (got - want).abs() < 8.0,
                            "{} at {x},{y}: {got} instead of {want}",
                            enc.name()
                        );
                    }
                }
            }
        }
    }
}
