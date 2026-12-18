//! PyroWave (https://github.com/Themaister/pyrowave): an intra-only GPU
//! wavelet codec for very high bandwidth links, loaded at runtime from its
//! C API library. Hosts and clients without the library simply do not
//! offer the codec.

use std::{
    ffi::{c_int, c_void},
    path::PathBuf,
    ptr,
    sync::OnceLock,
    time::Instant,
};

use anyhow::{Result, anyhow, bail};

use crate::{DecodedFrame, EncodedFrame, PlaneFormat, decoder::ColorMatrix, ff, util::check};

type Handle = *mut c_void;

#[repr(C)]
struct CreateInfo {
    device: Handle,
    width: c_int,
    height: c_int,
    chroma: c_int,
}

#[repr(C)]
struct DecoderCreateInfo {
    device: Handle,
    width: c_int,
    height: c_int,
    chroma: c_int,
    fragment_path: bool,
}

#[repr(C)]
struct CpuBuffer {
    data: [*mut c_void; 3],
    row_stride_in_bytes: [usize; 3],
    plane_size_in_bytes: [usize; 3],
    width: c_int,
    height: c_int,
    format: c_int,
}

#[repr(C)]
struct RateControl {
    maximum_bitstream_size: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Packet {
    offset: usize,
    size: usize,
}

const CHROMA_420: c_int = 0;
const CHROMA_444: c_int = 1;
const FORMAT_YUV420P: c_int = 1;
const FORMAT_YUV444P: c_int = 2;

fn chroma(full: bool) -> c_int {
    if full { CHROMA_444 } else { CHROMA_420 }
}

/// Create an encoder on `device`; 4:2:0 needs an even size.
fn create_encoder(device: Handle, width: u32, height: u32, full_chroma: bool) -> Result<Handle> {
    if !full_chroma && (!width.is_multiple_of(2) || !height.is_multiple_of(2)) {
        bail!("PyroWave 4:2:0 needs an even size ({width}x{height})");
    }
    let api = api()?;
    let mut encoder = ptr::null_mut();
    let info = CreateInfo {
        device,
        width: width as c_int,
        height: height as c_int,
        chroma: chroma(full_chroma),
    };
    pw(
        unsafe { (api.encoder_create)(&info, &mut encoder) },
        "create PyroWave encoder",
    )?;
    Ok(encoder)
}
const SUCCESS: c_int = 0;

struct Api {
    _lib: libloading::Library,
    path: PathBuf,
    create_default_device: unsafe extern "C" fn(*mut Handle) -> c_int,
    device_destroy: unsafe extern "C" fn(Handle),
    encoder_create: unsafe extern "C" fn(*const CreateInfo, *mut Handle) -> c_int,
    encoder_encode_cpu: unsafe extern "C" fn(Handle, *const CpuBuffer, *const RateControl) -> c_int,
    encoder_compute_num_packets: unsafe extern "C" fn(Handle, usize, *mut usize) -> c_int,
    encoder_packetize:
        unsafe extern "C" fn(Handle, *mut Packet, usize, *mut usize, *mut c_void, usize) -> c_int,
    encoder_destroy: unsafe extern "C" fn(Handle),
    decoder_create: unsafe extern "C" fn(*const DecoderCreateInfo, *mut Handle) -> c_int,
    decoder_push_packet: unsafe extern "C" fn(Handle, *const c_void, usize) -> c_int,
    decoder_decode_is_ready: unsafe extern "C" fn(Handle, bool) -> bool,
    // Vulkan library only (the Metal port decodes into textures).
    #[cfg(not(target_os = "macos"))]
    decoder_decode_cpu_buffer_synchronous: unsafe extern "C" fn(Handle, *const CpuBuffer) -> c_int,
    decoder_destroy: unsafe extern "C" fn(Handle),
    // GPU interop (used by the Windows zero-copy path).
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    create_device_by_compat: unsafe extern "C" fn(
        u32,
        u32,
        *const [u8; 16],
        *const [u8; 16],
        *const [u8; 8],
        i32,
        *mut Handle,
    ) -> c_int,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    image_create: unsafe extern "C" fn(*const gpu::ImageCreateInfo, *mut Handle) -> c_int,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    image_destroy: unsafe extern "C" fn(Handle),
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    image_get_image_view: unsafe extern "C" fn(Handle, u32, u32, *mut gpu::ImageView) -> c_int,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    sync_object_create: unsafe extern "C" fn(*const gpu::SyncCreateInfo, *mut Handle) -> c_int,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    sync_object_get_semaphore: unsafe extern "C" fn(Handle) -> u64,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    sync_object_destroy: unsafe extern "C" fn(Handle),
    #[cfg(not(target_os = "macos"))]
    decoder_decode_gpu_buffer: unsafe extern "C" fn(
        Handle,
        *const gpu::SyncOp,
        *const gpu::SyncOp,
        *const gpu::GpuBuffers,
    ) -> c_int,
    #[cfg(not(target_os = "macos"))]
    sync_object_cpu_wait: unsafe extern "C" fn(Handle, u64, u64) -> c_int,
    /// Metal port: encode from IOSurfaces (one NV12 one, or a plane each).
    #[cfg(target_os = "macos")]
    encoder_encode_gpu:
        unsafe extern "C" fn(Handle, *const [*mut c_void; 3], *const RateControl) -> c_int,
    /// Metal port: decode into three `id<MTLTexture>` planes, recorded into
    /// an `id<MTLCommandBuffer>` the caller commits.
    #[cfg(target_os = "macos")]
    decoder_decode_gpu_buffer:
        unsafe extern "C" fn(Handle, *mut c_void, *const [*mut c_void; 3]) -> c_int,
    #[allow(dead_code)]
    #[cfg(not(target_os = "macos"))]
    encoder_encode_gpu_scaled: unsafe extern "C" fn(
        Handle,
        *const gpu::SyncOp,
        *const gpu::SyncOp,
        *const gpu::ScaledEncodeInfo,
        *const RateControl,
    ) -> c_int,
}

fn library_candidates() -> Vec<PathBuf> {
    let name = if cfg!(windows) {
        "libpyrowave-shared-1.dll"
    } else if cfg!(target_os = "macos") {
        // PyroWave's native Metal port.
        "libpyrowave-metal.1.dylib"
    } else {
        "libpyrowave-shared.so.1"
    };
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("ORIEL_PYROWAVE_LIB") {
        out.push(PathBuf::from(p));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        out.push(dir.join(name));
    }
    // Let the system loader search (LD_LIBRARY_PATH etc.).
    out.push(PathBuf::from(name));
    out
}

fn load() -> Result<Api, String> {
    let mut errors = Vec::new();
    for path in library_candidates() {
        let lib = match unsafe { libloading::Library::new(&path) } {
            Ok(l) => l,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        macro_rules! sym {
            ($name:literal) => {
                *unsafe { lib.get(concat!($name, "\0").as_bytes()) }
                    .map_err(|e| format!("{}: {e}", $name))?
            };
        }
        return Ok(Api {
            create_default_device: sym!("pyrowave_create_default_device"),
            device_destroy: sym!("pyrowave_device_destroy"),
            encoder_create: sym!("pyrowave_encoder_create"),
            encoder_encode_cpu: sym!("pyrowave_encoder_encode_cpu"),
            encoder_compute_num_packets: sym!("pyrowave_encoder_compute_num_packets"),
            encoder_packetize: sym!("pyrowave_encoder_packetize"),
            encoder_destroy: sym!("pyrowave_encoder_destroy"),
            decoder_create: sym!("pyrowave_decoder_create"),
            decoder_push_packet: sym!("pyrowave_decoder_push_packet"),
            decoder_decode_is_ready: sym!("pyrowave_decoder_decode_is_ready"),
            #[cfg(not(target_os = "macos"))]
            decoder_decode_cpu_buffer_synchronous: sym!(
                "pyrowave_decoder_decode_cpu_buffer_synchronous"
            ),
            decoder_destroy: sym!("pyrowave_decoder_destroy"),
            #[cfg(not(target_os = "macos"))]
            create_device_by_compat: sym!("pyrowave_create_device_by_compat"),
            #[cfg(not(target_os = "macos"))]
            image_create: sym!("pyrowave_image_create"),
            #[cfg(not(target_os = "macos"))]
            image_destroy: sym!("pyrowave_image_destroy"),
            #[cfg(not(target_os = "macos"))]
            image_get_image_view: sym!("pyrowave_image_get_image_view"),
            #[cfg(not(target_os = "macos"))]
            sync_object_create: sym!("pyrowave_sync_object_create"),
            #[cfg(not(target_os = "macos"))]
            sync_object_get_semaphore: sym!("pyrowave_sync_object_get_semaphore"),
            #[cfg(not(target_os = "macos"))]
            sync_object_destroy: sym!("pyrowave_sync_object_destroy"),
            #[cfg(not(target_os = "macos"))]
            encoder_encode_gpu_scaled: sym!("pyrowave_encoder_encode_gpu_scaled"),
            #[cfg(not(target_os = "macos"))]
            decoder_decode_gpu_buffer: sym!("pyrowave_decoder_decode_gpu_buffer"),
            #[cfg(not(target_os = "macos"))]
            sync_object_cpu_wait: sym!("pyrowave_sync_object_cpu_wait"),
            #[cfg(target_os = "macos")]
            encoder_encode_gpu: sym!("pyrowave_encoder_encode_gpu"),
            #[cfg(target_os = "macos")]
            decoder_decode_gpu_buffer: sym!("pyrowave_decoder_decode_gpu_buffer"),
            _lib: lib,
            path,
        });
    }
    Err(format!(
        "PyroWave library not found ({})",
        errors.join("; ")
    ))
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(|| {
        let api = load();
        if let Ok(a) = &api {
            tracing::info!(path = %a.path.display(), "loaded PyroWave");
        }
        api
    })
    .as_ref()
    .map_err(|e| anyhow!("{e}"))
}

/// Whether the PyroWave library can be loaded.
pub fn available() -> bool {
    api().is_ok()
}

fn pw(code: c_int, what: &str) -> Result<()> {
    if code == SUCCESS {
        Ok(())
    } else {
        bail!("{what} failed (PyroWave error {code})")
    }
}

struct Device(Handle);

impl Device {
    fn new() -> Result<Self> {
        let api = api()?;
        let mut device = ptr::null_mut();
        pw(
            unsafe { (api.create_default_device)(&mut device) },
            "create PyroWave device",
        )?;
        Ok(Self(device))
    }
}

#[cfg(not(target_os = "macos"))]
impl Device {
    /// A device on the GPU with this adapter LUID (for sharing textures).
    #[cfg_attr(not(windows), allow(dead_code))]
    fn on_adapter(luid: [u8; 8]) -> Result<Self> {
        let api = api()?;
        let mut device = ptr::null_mut();
        // HIGH priority puts encoding on an async compute queue, so it does
        // not wait behind a game's rendering.
        for priority in [
            gpu::QUEUE_GLOBAL_PRIORITY_HIGH,
            gpu::QUEUE_GLOBAL_PRIORITY_MEDIUM,
        ] {
            let r = unsafe {
                (api.create_device_by_compat)(
                    0,
                    0,
                    ptr::null(),
                    ptr::null(),
                    &luid,
                    priority,
                    &mut device,
                )
            };
            if r == SUCCESS {
                return Ok(Self(device));
            }
        }
        bail!("cannot create a PyroWave device on the capture GPU")
    }
}

#[cfg(not(target_os = "macos"))]
impl Device {
    /// A device on the GPU with these Vulkan device and driver UUIDs.
    fn on_uuid(device_uuid: [u8; 16], driver_uuid: [u8; 16], priority: i32) -> Result<Self> {
        let api = api()?;
        let mut device = ptr::null_mut();
        let r = unsafe {
            (api.create_device_by_compat)(
                0,
                0,
                &device_uuid,
                &driver_uuid,
                ptr::null(),
                priority,
                &mut device,
            )
        };
        pw(r, "create a PyroWave device on this GPU")?;
        Ok(Self(device))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe { (api.device_destroy)(self.0) };
        }
    }
}

/// The planar YUV format of 4:2:0 or (`full_chroma`) 4:4:4 frames.
fn yuv_format(full_chroma: bool) -> ff::AVPixelFormat {
    if full_chroma {
        ff::AVPixelFormat::AV_PIX_FMT_YUV444P
    } else {
        ff::AVPixelFormat::AV_PIX_FMT_YUV420P
    }
}

/// Allocate a YUV420P or (`full_chroma`) YUV444P frame (BT.709 full range,
/// which PyroWave's float pipeline preserves best).
unsafe fn yuv_frame(w: c_int, h: c_int, full_chroma: bool) -> Result<*mut ff::AVFrame> {
    unsafe {
        let mut frame = ff::av_frame_alloc();
        (*frame).format = yuv_format(full_chroma) as c_int;
        (*frame).width = w;
        (*frame).height = h;
        (*frame).colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
        (*frame).color_range = ff::AVColorRange::AVCOL_RANGE_JPEG;
        let ret = ff::av_frame_get_buffer(frame, 0);
        if ret < 0 {
            ff::av_frame_free(&mut frame);
            check(ret, "av_frame_get_buffer")?;
        }
        Ok(frame)
    }
}

unsafe fn cpu_buffer(frame: *mut ff::AVFrame) -> CpuBuffer {
    unsafe {
        let (w, h) = ((*frame).width, (*frame).height);
        let full = (*frame).format == ff::AVPixelFormat::AV_PIX_FMT_YUV444P as c_int;
        let chroma_rows = if full {
            h as usize
        } else {
            (h as usize).div_ceil(2)
        };
        let rows = [h as usize, chroma_rows, chroma_rows];
        let mut b = CpuBuffer {
            data: [ptr::null_mut(); 3],
            row_stride_in_bytes: [0; 3],
            plane_size_in_bytes: [0; 3],
            width: w,
            height: h,
            format: if full { FORMAT_YUV444P } else { FORMAT_YUV420P },
        };
        for (i, rows) in rows.into_iter().enumerate() {
            b.data[i] = (*frame).data[i].cast();
            b.row_stride_in_bytes[i] = (*frame).linesize[i] as usize;
            b.plane_size_in_bytes[i] = (*frame).linesize[i] as usize * rows;
        }
        b
    }
}

/// Packets inside an encoded frame: `u32` little-endian length, then bytes.
const PACKET_BOUNDARY: usize = 64 * 1024;

pub struct PyroEncoder {
    encoder: Handle,
    /// Zero-copy input from a shared D3D11 texture.
    #[cfg(windows)]
    gpu: Option<d3d11::GpuInput>,
    /// Zero-copy input from DMA-BUFs.
    #[cfg(target_os = "linux")]
    gpu: Option<dmabuf::GpuInput>,
    /// Zero-copy input from pixel buffers.
    #[cfg(target_os = "macos")]
    gpu: Option<MacInput>,
    _device: Device,
    /// Colour at full resolution (4:4:4).
    full_chroma: bool,
    sws: *mut ff::SwsContext,
    frame: *mut ff::AVFrame,
    max_bytes: usize,
    fps: u32,
    bitstream: Vec<u8>,
    packets: Vec<Packet>,
}

unsafe impl Send for PyroEncoder {}

impl PyroEncoder {
    /// An encoder taking BGRA frames from the CPU; with `full_chroma`, it
    /// keeps colour at full resolution (4:4:4).
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        full_chroma: bool,
    ) -> Result<Self> {
        let device = Device::new()?;
        let encoder = create_encoder(device.0, width, height, full_chroma)?;
        let mut enc = Self {
            encoder,
            gpu: None,
            _device: device,
            full_chroma,
            sws: ptr::null_mut(),
            frame: ptr::null_mut(),
            max_bytes: 0,
            fps: fps.max(1),
            bitstream: Vec::new(),
            packets: Vec::new(),
        };
        unsafe {
            enc.frame = yuv_frame(width as c_int, height as c_int, full_chroma)?;
            enc.sws = ff::sws_getContext(
                width as c_int,
                height as c_int,
                ff::AVPixelFormat::AV_PIX_FMT_BGRA,
                width as c_int,
                height as c_int,
                yuv_format(full_chroma),
                ff::SwsFlags::SWS_POINT as c_int,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            if enc.sws.is_null() {
                bail!("sws_getContext failed");
            }
            let coeffs = ff::sws_getCoefficients(ff::SWS_CS_ITU709);
            ff::sws_setColorspaceDetails(enc.sws, coeffs, 1, coeffs, 1, 0, 1 << 16, 1 << 16);
        }
        enc.set_bitrate(bitrate_kbps);
        Ok(enc)
    }

    /// Whether frames are passed in GPU memory.
    pub fn is_zero_copy(&self) -> bool {
        self.gpu.is_some()
    }

    /// Whether colour is encoded at full resolution (4:4:4).
    pub fn full_chroma(&self) -> bool {
        self.full_chroma
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.max_bytes = (kbps as usize * 1000 / 8 / self.fps as usize).max(16 * 1024);
        self.bitstream.resize(self.max_bytes + 64 * 1024, 0);
    }

    pub fn encode_bgra(&mut self, data: &[u8], stride: usize) -> Result<EncodedFrame> {
        let started = Instant::now();
        let api = api()?;
        if self.frame.is_null() {
            bail!("this PyroWave encoder takes GPU frames only");
        }
        unsafe {
            let h = (*self.frame).height;
            if data.len() < stride * h as usize {
                bail!("frame buffer too small");
            }
            let src = [data.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
            let src_stride = [stride as c_int, 0, 0, 0];
            ff::sws_scale(
                self.sws,
                src.as_ptr(),
                src_stride.as_ptr(),
                0,
                h,
                (*self.frame).data.as_ptr(),
                (*self.frame).linesize.as_ptr(),
            );
            let buffers = cpu_buffer(self.frame);
            let rate = RateControl {
                maximum_bitstream_size: self.max_bytes,
            };
            pw(
                (api.encoder_encode_cpu)(self.encoder, &buffers, &rate),
                "PyroWave encode",
            )?;
        }
        self.finish(started)
    }

    /// Packetize the frame just encoded.
    fn finish(&mut self, started: Instant) -> Result<EncodedFrame> {
        let api = api()?;
        unsafe {
            let mut count = 0usize;
            pw(
                (api.encoder_compute_num_packets)(self.encoder, PACKET_BOUNDARY, &mut count),
                "PyroWave packet count",
            )?;
            self.packets.resize(count, Packet::default());
            let mut written = 0usize;
            pw(
                (api.encoder_packetize)(
                    self.encoder,
                    self.packets.as_mut_ptr(),
                    PACKET_BOUNDARY,
                    &mut written,
                    self.bitstream.as_mut_ptr().cast(),
                    self.bitstream.len(),
                ),
                "PyroWave packetize",
            )?;
            let mut out = Vec::with_capacity(self.max_bytes + written * 4);
            for p in &self.packets[..written] {
                out.extend_from_slice(&(p.size as u32).to_le_bytes());
                out.extend_from_slice(&self.bitstream[p.offset..p.offset + p.size]);
            }
            Ok(EncodedFrame {
                data: out,
                keyframe: true,
                encode_us: started.elapsed().as_micros() as u32,
            })
        }
    }
}

impl Drop for PyroEncoder {
    fn drop(&mut self) {
        drop(self.gpu.take());
        unsafe {
            if let Ok(api) = api() {
                (api.encoder_destroy)(self.encoder);
            }
            ff::sws_freeContext(self.sws);
            ff::av_frame_free(&mut self.frame);
        }
    }
}

pub struct PyroDecoder {
    decoder: Handle,
    /// Plane image sets imported for GPU decoding, and the sync object
    /// signalled when a decode finishes (not on macOS).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    gpu_sets: Vec<[Handle; 3]>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    gpu_sync: Handle,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    gpu_value: u64,
    _device: Device,
    size: (u32, u32),
    /// Colour at full resolution (4:4:4).
    full_chroma: bool,
    /// Metal port: textures to decode into, read back to the CPU.
    #[cfg(target_os = "macos")]
    metal: Option<metal::Readback>,
}

/// A plane image created by the renderer with exportable memory.
pub struct ExternalPlane {
    /// An fd (Linux) or NT handle (Windows); ownership passes to PyroWave.
    pub handle: usize,
    pub width: u32,
    pub height: u32,
    /// The parameters the image was created with (minus the external
    /// memory chain).
    pub info: ash::vk::ImageCreateInfo<'static>,
}

/// Memory handle type used for [`ExternalPlane`]s on this platform.
pub const EXTERNAL_MEMORY_HANDLE: ash::vk::ExternalMemoryHandleTypeFlags = if cfg!(windows) {
    ash::vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32
} else {
    ash::vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD
};

unsafe impl Send for PyroDecoder {}

impl PyroDecoder {
    /// A decoder for frames with colour at half (4:2:0) or, with
    /// `full_chroma`, full resolution (4:4:4).
    pub fn new(width: u32, height: u32, full_chroma: bool) -> Result<Self> {
        let api = api()?;
        let device = Device::new()?;
        let mut decoder = ptr::null_mut();
        let info = DecoderCreateInfo {
            device: device.0,
            width: width as c_int,
            height: height as c_int,
            chroma: chroma(full_chroma),
            fragment_path: false,
        };
        pw(
            unsafe { (api.decoder_create)(&info, &mut decoder) },
            "create PyroWave decoder",
        )?;
        Ok(Self {
            decoder,
            gpu_sets: Vec::new(),
            gpu_sync: ptr::null_mut(),
            gpu_value: 0,
            _device: device,
            size: (width, height),
            full_chroma,
            #[cfg(target_os = "macos")]
            metal: None,
        })
    }

    #[cfg(not(target_os = "macos"))]
    /// A decoder on the display GPU (by Vulkan UUIDs) that can decode
    /// straight into the renderer's textures.
    pub fn new_on_gpu(
        width: u32,
        height: u32,
        device_uuid: [u8; 16],
        driver_uuid: [u8; 16],
        full_chroma: bool,
    ) -> Result<Self> {
        let api = api()?;
        let device = Device::on_uuid(device_uuid, driver_uuid, gpu::QUEUE_GLOBAL_PRIORITY_MEDIUM)?;
        let mut decoder = ptr::null_mut();
        let info = DecoderCreateInfo {
            device: device.0,
            width: width as c_int,
            height: height as c_int,
            chroma: chroma(full_chroma),
            fragment_path: false,
        };
        pw(
            unsafe { (api.decoder_create)(&info, &mut decoder) },
            "create PyroWave decoder",
        )?;
        // An exportable timeline semaphore we only wait on from the CPU.
        let sync_info = gpu::SyncCreateInfo {
            device: device.0,
            external_handle: if cfg!(windows) { 0 } else { usize::MAX },
            handle_type: if cfg!(windows) {
                gpu::EXTERNAL_SEMAPHORE_OPAQUE_WIN32
            } else {
                gpu::EXTERNAL_SEMAPHORE_OPAQUE_FD
            },
            semaphore_type: gpu::SEMAPHORE_TYPE_TIMELINE,
            // PyroWave's validation wants this flag when creating an
            // exportable (not imported) semaphore.
            import_flags: gpu::SEMAPHORE_IMPORT_TEMPORARY,
        };
        let mut sync = ptr::null_mut();
        let r = unsafe { (api.sync_object_create)(&sync_info, &mut sync) };
        if let Err(e) = pw(r, "create a PyroWave sync object") {
            unsafe { (api.decoder_destroy)(decoder) };
            return Err(e);
        }
        Ok(Self {
            decoder,
            gpu_sets: Vec::new(),
            gpu_sync: sync,
            gpu_value: 0,
            _device: device,
            size: (width, height),
            full_chroma,
        })
    }

    #[cfg(not(target_os = "macos"))]
    /// Import a set of Y, Cb, Cr planes to decode into; returns its index.
    pub fn import_planes(&mut self, planes: [ExternalPlane; 3]) -> Result<usize> {
        let api = api()?;
        let mut set = [ptr::null_mut(); 3];
        for (i, plane) in planes.iter().enumerate() {
            let info = gpu::ImageCreateInfo {
                device: self._device.0,
                external_handle: plane.handle,
                handle_type: EXTERNAL_MEMORY_HANDLE.as_raw(),
                image_create_info: &plane.info,
            };
            let r = unsafe { (api.image_create)(&info, &mut set[i]) };
            if let Err(e) = pw(r, "import a plane texture into PyroWave") {
                for img in &set[..i] {
                    unsafe { (api.image_destroy)(*img) };
                }
                return Err(e);
            }
        }
        self.gpu_sets.push(set);
        Ok(self.gpu_sets.len() - 1)
    }

    #[cfg(not(target_os = "macos"))]
    /// Decode a frame into plane set `set`, waiting until the GPU is done.
    /// Returns false when the frame was incomplete.
    pub fn decode_into(&mut self, data: &[u8], set: usize) -> Result<bool> {
        let api = api()?;
        self.push(data)?;
        if !unsafe { (api.decoder_decode_is_ready)(self.decoder, false) } {
            return Ok(false);
        }
        let images = self
            .gpu_sets
            .get(set)
            .ok_or_else(|| anyhow!("no plane set {set}"))?;
        // Previous contents are discarded (IGNORED: from UNDEFINED); hand
        // the planes over to the renderer's device afterwards.
        let refs = |family: u32| -> Vec<gpu::ExternalRef> {
            images
                .iter()
                .map(|&image| gpu::ExternalRef {
                    image,
                    queue_family_index: family,
                })
                .collect()
        };
        let acquire_refs = refs(gpu::QUEUE_FAMILY_IGNORED);
        let release_refs = refs(gpu::QUEUE_FAMILY_EXTERNAL);
        self.gpu_value += 1;
        unsafe {
            let mut buffers = gpu::GpuBuffers {
                planes: [gpu::ImageView::default(); 3],
            };
            for (i, &image) in images.iter().enumerate() {
                pw(
                    (api.image_get_image_view)(
                        image,
                        gpu::ASPECT_COLOR,
                        gpu::USAGE_STORAGE,
                        &mut buffers.planes[i],
                    ),
                    "PyroWave plane view",
                )?;
            }
            let acquire = gpu::SyncOp {
                images: acquire_refs.as_ptr(),
                num_images: 3,
                sync: gpu::SyncPoint {
                    semaphore: 0,
                    value: 0,
                },
            };
            let release = gpu::SyncOp {
                images: release_refs.as_ptr(),
                num_images: 3,
                sync: gpu::SyncPoint {
                    semaphore: (api.sync_object_get_semaphore)(self.gpu_sync),
                    value: self.gpu_value,
                },
            };
            pw(
                (api.decoder_decode_gpu_buffer)(self.decoder, &acquire, &release, &buffers),
                "PyroWave GPU decode",
            )?;
            pw(
                (api.sync_object_cpu_wait)(self.gpu_sync, self.gpu_value, 1_000_000_000),
                "wait for PyroWave decode",
            )?;
        }
        Ok(true)
    }

    fn push(&mut self, data: &[u8]) -> Result<()> {
        let api = api()?;
        let mut rest = data;
        while rest.len() >= 4 {
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            if rest.len() < 4 + len {
                bail!("truncated PyroWave packet");
            }
            pw(
                unsafe { (api.decoder_push_packet)(self.decoder, rest[4..].as_ptr().cast(), len) },
                "PyroWave push packet",
            )?;
            rest = &rest[4 + len..];
        }
        Ok(())
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        let api = api()?;
        self.push(data)?;
        if !unsafe { (api.decoder_decode_is_ready)(self.decoder, false) } {
            return Ok(None);
        }
        unsafe {
            let frame = yuv_frame(self.size.0 as c_int, self.size.1 as c_int, self.full_chroma)?;
            let format = if self.full_chroma {
                PlaneFormat::Yuv444p
            } else {
                PlaneFormat::Yuv420p
            };
            let decoded = DecodedFrame::from_raw(frame, format, ColorMatrix::Bt709, true);
            let buffers = cpu_buffer(frame);
            #[cfg(not(target_os = "macos"))]
            pw(
                (api.decoder_decode_cpu_buffer_synchronous)(self.decoder, &buffers),
                "PyroWave decode",
            )?;
            #[cfg(target_os = "macos")]
            {
                if self.metal.is_none() {
                    self.metal = Some(metal::Readback::new(
                        self.size.0,
                        self.size.1,
                        self.full_chroma,
                    )?);
                }
                let readback = self.metal.as_ref().unwrap();
                let decoder = self.decoder;
                readback.run(|command_buffer, planes| {
                    pw(
                        (api.decoder_decode_gpu_buffer)(decoder, command_buffer, &planes),
                        "PyroWave decode",
                    )
                })?;
                for i in 0..3 {
                    readback.copy_out(i, buffers.data[i].cast(), buffers.row_stride_in_bytes[i]);
                }
            }
            Ok(Some(decoded))
        }
    }
}

impl Drop for PyroDecoder {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            unsafe {
                (api.decoder_destroy)(self.decoder);
                #[cfg(not(target_os = "macos"))]
                for set in self.gpu_sets.drain(..) {
                    for image in set {
                        (api.image_destroy)(image);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                if !self.gpu_sync.is_null() {
                    (api.sync_object_destroy)(self.gpu_sync);
                }
            }
        }
    }
}

/// C API types for GPU interop.
mod gpu {
    #![allow(dead_code)]
    use super::Handle;

    pub const QUEUE_GLOBAL_PRIORITY_MEDIUM: i32 = 256;
    pub const QUEUE_GLOBAL_PRIORITY_HIGH: i32 = 512;
    pub const QUEUE_FAMILY_EXTERNAL: u32 = !1;
    pub const QUEUE_FAMILY_IGNORED: u32 = !0;
    pub const ASPECT_COLOR: u32 = 1;
    pub const USAGE_SAMPLED: u32 = 4;
    pub const USAGE_STORAGE: u32 = 8;
    pub const EXTERNAL_SEMAPHORE_OPAQUE_FD: u32 = 0x1;
    pub const EXTERNAL_SEMAPHORE_OPAQUE_WIN32: u32 = 0x2;
    pub const COLOR_SPACE_SRGB_NONLINEAR: i32 = 0;
    pub const FORMAT_R8_UNORM: i32 = 9;
    pub const FORMAT_B8G8R8A8_UNORM: i32 = 44;
    pub const EXTERNAL_MEMORY_D3D11_TEXTURE: u32 = 0x8;
    pub const EXTERNAL_SEMAPHORE_D3D12_FENCE: u32 = 0x8;
    pub const SEMAPHORE_TYPE_TIMELINE: i32 = 1;
    pub const SEMAPHORE_IMPORT_TEMPORARY: u32 = 1;

    #[repr(C)]
    pub struct ImageCreateInfo {
        pub device: Handle,
        pub external_handle: usize,
        pub handle_type: u32,
        pub image_create_info: *const ash::vk::ImageCreateInfo<'static>,
    }

    #[repr(C)]
    pub struct SyncCreateInfo {
        pub device: Handle,
        pub external_handle: usize,
        pub handle_type: u32,
        pub semaphore_type: i32,
        pub import_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct ImageView {
        pub image: u64,
        pub width: u32,
        pub height: u32,
        pub image_format: i32,
        pub view_format: i32,
        pub mip_level: u32,
        pub layer: u32,
        pub aspect: u32,
        pub swizzle: i32,
        pub layout: i32,
    }

    #[repr(C)]
    pub struct ExternalRef {
        pub image: Handle,
        pub queue_family_index: u32,
    }

    #[repr(C)]
    pub struct SyncPoint {
        pub semaphore: u64,
        pub value: u64,
    }

    #[repr(C)]
    pub struct SyncOp {
        pub images: *const ExternalRef,
        pub num_images: usize,
        pub sync: SyncPoint,
    }

    #[repr(C)]
    pub struct GpuBuffers {
        pub planes: [ImageView; 3],
    }

    #[repr(C)]
    pub struct ScaledEncodeInfo {
        pub view: ImageView,
        pub input_color_space: i32,
        pub output_color_space: i32,
        pub intermediate_plane_format: i32,
        pub ycbcr_chroma_midpoint: f32,
        pub force_linear_filtering: bool,
        pub skip_dither: bool,
        pub crop_rect: *const ash::vk::Rect2D,
        pub ycbcr_range: i32,
        pub ycbcr_range_bit_depth: u32,
    }
}

/// Convert an imported BGRA image to YUV and encode it, once `acquire` has
/// signalled (a null semaphore: right away).
#[cfg(any(windows, target_os = "linux"))]
fn encode_image(
    encoder: Handle,
    image: Handle,
    acquire: gpu::SyncPoint,
    rate: &RateControl,
) -> Result<()> {
    let api = api()?;
    let refs = [gpu::ExternalRef {
        image,
        queue_family_index: gpu::QUEUE_FAMILY_EXTERNAL,
    }];
    let acquire = gpu::SyncOp {
        images: refs.as_ptr(),
        num_images: 1,
        sync: acquire,
    };
    // Released when the encoder is done; packetizing waits for that before
    // the next frame is drawn.
    let release = gpu::SyncOp {
        images: refs.as_ptr(),
        num_images: 1,
        sync: gpu::SyncPoint {
            semaphore: 0,
            value: 0,
        },
    };
    let mut view = gpu::ImageView::default();
    // SAFETY: live PyroWave objects, and structures that outlive the calls.
    unsafe {
        pw(
            (api.image_get_image_view)(image, gpu::ASPECT_COLOR, gpu::USAGE_SAMPLED, &mut view),
            "PyroWave image view",
        )?;
        let info = gpu::ScaledEncodeInfo {
            view,
            input_color_space: gpu::COLOR_SPACE_SRGB_NONLINEAR,
            output_color_space: gpu::COLOR_SPACE_SRGB_NONLINEAR,
            intermediate_plane_format: gpu::FORMAT_R8_UNORM,
            ycbcr_chroma_midpoint: 0.5,
            // Same size in and out: no filtering needed.
            force_linear_filtering: true,
            skip_dither: false,
            crop_rect: ptr::null(),
            ycbcr_range: 0, // full range, BT.709
            ycbcr_range_bit_depth: 0,
        };
        pw(
            (api.encoder_encode_gpu_scaled)(encoder, &acquire, &release, &info, rate),
            "PyroWave GPU encode",
        )
    }
}

/// Linux zero-copy input: captured DMA-BUFs are imported into PyroWave's
/// Vulkan device, which samples them directly.
#[cfg(target_os = "linux")]
mod dmabuf {
    use std::{ffi::c_void, os::fd::IntoRawFd, ptr};

    use anyhow::Result;
    use ash::vk;

    use super::{Handle, api, gpu, pw};
    use crate::CapturedDmabuf;

    /// Imported images kept: more than a compositor's buffer pool.
    const CACHED: usize = 16;

    pub struct GpuInput {
        device: Handle,
        size: (u32, u32),
        /// By [`CapturedDmabuf::id`], most recently used last.
        images: Vec<(u64, Handle)>,
    }

    impl GpuInput {
        pub fn new(device: Handle, size: (u32, u32)) -> Self {
            Self {
                device,
                size,
                images: Vec::new(),
            }
        }

        pub fn encode(
            &mut self,
            encoder: Handle,
            buf: &CapturedDmabuf,
            rate: &super::RateControl,
        ) -> Result<()> {
            // The caller has waited for the compositor (`wait_rendered`).
            let ready = gpu::SyncPoint {
                semaphore: 0,
                value: 0,
            };
            super::encode_image(encoder, self.image(buf)?, ready, rate)
        }

        fn image(&mut self, buf: &CapturedDmabuf) -> Result<Handle> {
            if let Some(i) = self.images.iter().position(|(id, _)| *id == buf.id) {
                let entry = self.images.remove(i);
                self.images.push(entry);
                return Ok(entry.1);
            }
            if (buf.width, buf.height) != self.size {
                anyhow::bail!("captured frame changed size");
            }
            let image = import(self.device, buf)?;
            if self.images.len() >= CACHED {
                let (_, old) = self.images.remove(0);
                unsafe { (api()?.image_destroy)(old) };
            }
            self.images.push((buf.id, image));
            Ok(image)
        }
    }

    fn import(device: Handle, buf: &CapturedDmabuf) -> Result<Handle> {
        let planes = [vk::SubresourceLayout {
            offset: buf.offset as u64,
            row_pitch: buf.stride as u64,
            ..Default::default()
        }];
        let mut layout = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(buf.modifier)
            .plane_layouts(&planes);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: buf.width,
                height: buf.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut layout);
        let info = gpu::ImageCreateInfo {
            device,
            // PyroWave takes ownership of the duplicate.
            external_handle: buf.fd.try_clone()?.into_raw_fd() as usize,
            handle_type: vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT.as_raw(),
            image_create_info: ptr::from_ref(&image_info).cast(),
        };
        let mut image: *mut c_void = ptr::null_mut();
        // SAFETY: the structures outlive the call.
        pw(
            unsafe { (api()?.image_create)(&info, &mut image) },
            "import a captured frame into PyroWave",
        )?;
        Ok(image)
    }

    impl Drop for GpuInput {
        fn drop(&mut self) {
            if let Ok(api) = api() {
                for (_, image) in self.images.drain(..) {
                    unsafe { (api.image_destroy)(image) };
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl PyroEncoder {
    /// Zero-copy encoder for captured DMA-BUFs.
    pub fn new_dmabuf(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        full_chroma: bool,
    ) -> Result<Self> {
        let (device_uuid, driver_uuid) = crate::dmabuf::gpu_uuids()?;
        // HIGH priority: encoding does not wait behind a game's rendering.
        // It can need privileges, so fall back to normal.
        let device = Device::on_uuid(device_uuid, driver_uuid, gpu::QUEUE_GLOBAL_PRIORITY_HIGH)
            .or_else(|_| {
                Device::on_uuid(device_uuid, driver_uuid, gpu::QUEUE_GLOBAL_PRIORITY_MEDIUM)
            })?;
        // PyroWave converts the captured BGRA itself, to either subsampling.
        let encoder = create_encoder(device.0, width, height, full_chroma)?;
        let mut enc = Self {
            encoder,
            gpu: Some(dmabuf::GpuInput::new(device.0, (width, height))),
            _device: device,
            full_chroma,
            sws: ptr::null_mut(),
            frame: ptr::null_mut(),
            max_bytes: 0,
            fps: fps.max(1),
            bitstream: Vec::new(),
            packets: Vec::new(),
        };
        enc.set_bitrate(bitrate_kbps);
        Ok(enc)
    }

    pub fn encode_dmabuf(&mut self, buf: &crate::CapturedDmabuf) -> Result<EncodedFrame> {
        let started = Instant::now();
        let rate = RateControl {
            maximum_bitstream_size: self.max_bytes,
        };
        self.gpu
            .as_mut()
            .ok_or_else(|| anyhow!("not a DMA-BUF encoder"))?
            .encode(self.encoder, buf, &rate)?;
        self.finish(started)
    }
}

/// Windows zero-copy input: the captured frame is copied (on the GPU) into
/// a texture shared with PyroWave's Vulkan device, which converts and
/// encodes it without touching the CPU.
#[cfg(windows)]
mod d3d11 {
    use std::ffi::c_void;

    use anyhow::{Context, Result};
    use windows::{
        Win32::{
            Foundation::GENERIC_ALL,
            Graphics::{
                Direct3D11::{
                    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
                    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Device5,
                    ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
                },
                Dxgi::{
                    Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                    IDXGIDevice, IDXGIResource1,
                },
            },
        },
        core::Interface,
    };

    use super::{Handle, api, gpu, pw};

    pub struct GpuInput {
        pub texture: ID3D11Texture2D,
        context: ID3D11DeviceContext4,
        fence: ID3D11Fence,
        fence_value: u64,
        image: Handle,
        sync: Handle,
    }

    // D3D11 devices with multithread protection and PyroWave objects are
    // used from the pipeline thread only.
    unsafe impl Send for GpuInput {}

    /// The adapter LUID of a D3D11 device.
    pub fn adapter_luid(device: &ID3D11Device) -> Result<[u8; 8]> {
        let desc = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
        let luid = desc.AdapterLuid;
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
        out[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
        Ok(out)
    }

    impl GpuInput {
        pub fn new(device: &ID3D11Device, pyro_device: Handle, (w, h): (u32, u32)) -> Result<Self> {
            let api = api()?;
            unsafe {
                let device5: ID3D11Device5 = device.cast()?;
                let context: ID3D11DeviceContext4 = device.GetImmediateContext()?.cast()?;

                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0
                        | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                        as u32,
                };
                let mut texture = None;
                device.CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture = texture.context("CreateTexture2D returned nothing")?;
                let handle = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                    None,
                    GENERIC_ALL.0,
                    None,
                )?;

                let image_info = ash::vk::ImageCreateInfo::default()
                    .image_type(ash::vk::ImageType::TYPE_2D)
                    .format(ash::vk::Format::B8G8R8A8_UNORM)
                    .extent(ash::vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(ash::vk::SampleCountFlags::TYPE_1)
                    .tiling(ash::vk::ImageTiling::OPTIMAL)
                    .usage(
                        ash::vk::ImageUsageFlags::SAMPLED | ash::vk::ImageUsageFlags::TRANSFER_SRC,
                    )
                    .sharing_mode(ash::vk::SharingMode::EXCLUSIVE);
                let info = gpu::ImageCreateInfo {
                    device: pyro_device,
                    // PyroWave takes ownership of the handle.
                    external_handle: handle.0 as usize,
                    handle_type: gpu::EXTERNAL_MEMORY_D3D11_TEXTURE,
                    image_create_info: &image_info as *const _ as *const _,
                };
                let mut image = std::ptr::null_mut();
                pw(
                    (api.image_create)(&info, &mut image),
                    "import the shared texture into Vulkan",
                )?;

                let fence: ID3D11Fence = {
                    let mut f: Option<ID3D11Fence> = None;
                    device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut f)?;
                    f.context("CreateFence returned nothing")?
                };
                let fence_handle = fence.CreateSharedHandle(None, GENERIC_ALL.0, None)?;
                let sync_info = gpu::SyncCreateInfo {
                    device: pyro_device,
                    external_handle: fence_handle.0 as usize,
                    handle_type: gpu::EXTERNAL_SEMAPHORE_D3D12_FENCE,
                    semaphore_type: gpu::SEMAPHORE_TYPE_TIMELINE,
                    import_flags: 0,
                };
                let mut sync = std::ptr::null_mut();
                let r = (api.sync_object_create)(&sync_info, &mut sync);
                if let Err(e) = pw(r, "import the D3D11 fence into Vulkan") {
                    (api.image_destroy)(image);
                    return Err(e);
                }
                Ok(Self {
                    texture,
                    context,
                    fence,
                    fence_value: 0,
                    image,
                    sync,
                })
            }
        }

        /// The texture is filled: have Vulkan wait for the copy on the GPU
        /// and encode.
        pub fn encode(&mut self, encoder: Handle, rate: &super::RateControl) -> Result<()> {
            let api = api()?;
            unsafe {
                self.fence_value += 1;
                self.context.Signal(&self.fence, self.fence_value)?;
                self.context.Flush();
                let sync = gpu::SyncPoint {
                    semaphore: (api.sync_object_get_semaphore)(self.sync),
                    value: self.fence_value,
                };
                super::encode_image(encoder, self.image, sync, rate)
            }
        }

        pub fn texture_ptr(&self) -> *mut c_void {
            self.texture.as_raw()
        }
    }

    impl Drop for GpuInput {
        fn drop(&mut self) {
            if let Ok(api) = api() {
                unsafe {
                    (api.sync_object_destroy)(self.sync);
                    (api.image_destroy)(self.image);
                }
            }
        }
    }
}

#[cfg(windows)]
impl PyroEncoder {
    /// Zero-copy encoder for frames on `device` (an `ID3D11Device*`).
    pub fn new_d3d11(
        device: *mut c_void,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        full_chroma: bool,
    ) -> Result<Self> {
        use windows::{Win32::Graphics::Direct3D11::ID3D11Device, core::Interface};
        let d3d = unsafe { ID3D11Device::from_raw_borrowed(&device) }
            .ok_or_else(|| anyhow!("null D3D11 device"))?;
        let luid = d3d11::adapter_luid(d3d)?;
        let device = Device::on_adapter(luid)?;
        let gpu = d3d11::GpuInput::new(d3d, device.0, (width, height))?;
        // PyroWave converts the shared BGRA texture itself, to either
        // subsampling.
        let encoder = create_encoder(device.0, width, height, full_chroma)?;
        let mut enc = Self {
            encoder,
            gpu: Some(gpu),
            _device: device,
            full_chroma,
            sws: ptr::null_mut(),
            frame: ptr::null_mut(),
            max_bytes: 0,
            fps: fps.max(1),
            bitstream: Vec::new(),
            packets: Vec::new(),
        };
        enc.set_bitrate(bitrate_kbps);
        Ok(enc)
    }

    /// `copy` fills the shared texture (an `ID3D11Texture2D*`, slice 0).
    pub fn encode_d3d11(
        &mut self,
        copy: &mut dyn FnMut(*mut c_void, u32) -> Result<()>,
    ) -> Result<EncodedFrame> {
        let started = Instant::now();
        let gpu = self
            .gpu
            .as_mut()
            .ok_or_else(|| anyhow!("not a D3D11 encoder"))?;
        copy(gpu.texture_ptr(), 0)?;
        let rate = RateControl {
            maximum_bitstream_size: self.max_bytes,
        };
        gpu.encode(self.encoder, &rate)?;
        self.finish(started)
    }
}

#[cfg(target_os = "macos")]
impl PyroEncoder {
    /// Zero-copy encoder for captured pixel buffers.
    pub fn new_pixel_buffers(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        full_chroma: bool,
    ) -> Result<Self> {
        let converter = if full_chroma {
            MacInput::Planes(crate::videotoolbox::Yuv444Converter::new(width, height)?)
        } else {
            MacInput::Nv12(crate::videotoolbox::Nv12Converter::new(width, height)?)
        };
        let mut enc = Self::new(width, height, fps, bitrate_kbps, full_chroma)?;
        enc.gpu = Some(converter);
        Ok(enc)
    }

    pub fn encode_pixel_buffer(&mut self, buf: &crate::PixelBuffer) -> Result<EncodedFrame> {
        // The encode runs on a plain thread, which has no autorelease pool
        // to drain what Metal autoreleases (command buffers and the like).
        objc2::rc::autoreleasepool(|_| self.encode_pixel_buffer_inner(buf))
    }

    fn encode_pixel_buffer_inner(&mut self, buf: &crate::PixelBuffer) -> Result<EncodedFrame> {
        let started = Instant::now();
        // Kept until `finish` has waited for the GPU.
        let input = match self
            .gpu
            .as_ref()
            .ok_or_else(|| anyhow!("not an encoder for pixel buffers"))?
        {
            MacInput::Nv12(c) => vec![c.convert(buf)?],
            MacInput::Planes(c) => c.convert(buf)?.into(),
        };
        let mut planes = [ptr::null_mut(); 3];
        for (plane, buffer) in planes.iter_mut().zip(&input) {
            *plane = buffer.surface()?;
        }
        let rate = RateControl {
            maximum_bitstream_size: self.max_bytes,
        };
        // SAFETY: a live encoder, and an IOSurface that outlives the encode.
        pw(
            unsafe { (api()?.encoder_encode_gpu)(self.encoder, &planes, &rate) },
            "PyroWave GPU encode",
        )?;
        self.finish(started)
    }
}

/// How captured pixel buffers become PyroWave's input on a Mac: one NV12
/// surface (4:2:0), or three single-plane ones (4:4:4).
#[cfg(target_os = "macos")]
enum MacInput {
    Nv12(crate::videotoolbox::Nv12Converter),
    Planes(crate::videotoolbox::Yuv444Converter),
}

/// PyroWave's Metal port decodes into textures only: decode into shared
/// (CPU-visible) R8 planes and copy them out for the usual upload.
#[cfg(target_os = "macos")]
mod metal {
    use std::{ffi::c_void, ptr::NonNull};

    use anyhow::{Context, Result, bail};
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_metal::{
        MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandQueue, MTLCreateSystemDefaultDevice,
        MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
        MTLTextureDescriptor, MTLTextureUsage,
    };

    pub struct Readback {
        queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
        planes: [Retained<ProtocolObject<dyn MTLTexture>>; 3],
        sizes: [(usize, usize); 3],
    }

    impl Readback {
        /// Planes for a `width` x `height` 4:2:0 or (`full_chroma`) 4:4:4
        /// frame, on the system's default GPU (which PyroWave's default
        /// device also uses).
        pub fn new(width: u32, height: u32, full_chroma: bool) -> Result<Self> {
            let device = MTLCreateSystemDefaultDevice().context("no Metal device")?;
            let queue = device.newCommandQueue().context("create a Metal queue")?;
            let (w, h) = (width as usize, height as usize);
            let chroma = if full_chroma {
                (w, h)
            } else {
                (w.div_ceil(2), h.div_ceil(2))
            };
            let sizes = [(w, h), chroma, chroma];
            let plane = |(w, h): (usize, usize)| -> Result<_> {
                // SAFETY: a plain descriptor for a 2D texture.
                let desc = unsafe {
                    MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                        MTLPixelFormat::R8Unorm,
                        w,
                        h,
                        false,
                    )
                };
                desc.setUsage(MTLTextureUsage::ShaderWrite | MTLTextureUsage::ShaderRead);
                desc.setStorageMode(MTLStorageMode::Shared);
                device
                    .newTextureWithDescriptor(&desc)
                    .context("create a Metal plane texture")
            };
            Ok(Self {
                queue,
                planes: [plane(sizes[0])?, plane(sizes[1])?, plane(sizes[2])?],
                sizes,
            })
        }

        /// Record the decode with `decode(command_buffer, planes)`, run it
        /// and wait until the GPU has finished.
        pub fn run(
            &self,
            decode: impl FnOnce(*mut c_void, [*mut c_void; 3]) -> Result<()>,
        ) -> Result<()> {
            // Decoding runs on a plain thread, with no autorelease pool to
            // drain the command buffer otherwise.
            objc2::rc::autoreleasepool(|_| self.run_inner(decode))
        }

        fn run_inner(
            &self,
            decode: impl FnOnce(*mut c_void, [*mut c_void; 3]) -> Result<()>,
        ) -> Result<()> {
            let command_buffer = self
                .queue
                .commandBuffer()
                .context("create a Metal command buffer")?;
            let raw = |t: &Retained<ProtocolObject<dyn MTLTexture>>| -> *mut c_void {
                Retained::as_ptr(t).cast_mut().cast()
            };
            decode(
                Retained::as_ptr(&command_buffer).cast_mut().cast(),
                [
                    raw(&self.planes[0]),
                    raw(&self.planes[1]),
                    raw(&self.planes[2]),
                ],
            )?;
            command_buffer.commit();
            command_buffer.waitUntilCompleted();
            if command_buffer.status() != MTLCommandBufferStatus::Completed {
                bail!(
                    "PyroWave's Metal decode failed: {:?}",
                    command_buffer.error()
                );
            }
            Ok(())
        }

        /// Copy plane `i` to `dst`, rows `stride` bytes apart.
        pub fn copy_out(&self, i: usize, dst: *mut u8, stride: usize) {
            let (w, h) = self.sizes[i];
            let Some(dst) = NonNull::new(dst.cast::<c_void>()) else {
                return;
            };
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: w,
                    height: h,
                    depth: 1,
                },
            };
            // SAFETY: `dst` holds `h` rows of `stride` >= `w` bytes, and the
            // GPU has finished with the texture (see `run`).
            unsafe {
                self.planes[i].getBytes_bytesPerRow_fromRegion_mipmapLevel(dst, stride, region, 0)
            };
        }
    }
}
