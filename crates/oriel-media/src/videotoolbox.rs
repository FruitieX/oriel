//! Encoding on macOS with VideoToolbox, straight from captured frames: they
//! stay in the IOSurfaces ScreenCaptureKit delivers them in.
//!
//! FFmpeg's VideoToolbox encoder returns a frame's data only when the next
//! frame is submitted, which costs a frame of latency and leaves the last
//! change before the screen goes still unsent. It also cannot change the
//! bitrate of a running encoder.

use std::{
    ffi::{c_int, c_void},
    ptr::{self, NonNull},
    time::Instant,
};

use anyhow::{Context, Result, bail};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVAttachmentMode, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetIOSurface,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress, kCVImageBufferCGColorSpaceKey,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferHeightKey,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_OneComponent8,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue,
    MTLComputeCommandEncoder, MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice,
    MTLLibrary, MTLPixelFormat, MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTPixelTransferSession, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_DataRateLimits,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxFrameDelayCount,
    kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
    kVTPixelTransferPropertyKey_RealTime, kVTProfileLevel_H264_High_AutoLevel,
    kVTProfileLevel_HEVC_Main_AutoLevel, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use oriel_proto::Codec;
use parking_lot::Mutex;

use crate::{EncodedFrame, EncoderConfig};

fn status(code: i32, what: &str) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        bail!("{what} failed ({code})")
    }
}

/// A frame in memory shared between the CPU, GPU and media engine.
#[derive(Clone)]
pub struct PixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: CoreVideo buffers are reference counted atomically, and the pixels
// are only written before a buffer is handed out.
unsafe impl Send for PixelBuffer {}
unsafe impl Sync for PixelBuffer {}

impl PixelBuffer {
    /// Wrap a packed BGRA buffer. It is labelled BT.709, whatever it was:
    /// VideoToolbox converts between the label and what the encoder is set
    /// to, and from sRGB that darkens the midtones. Clients show the values
    /// as they are, like those of the other hosts.
    pub fn new(buffer: CFRetained<CVPixelBuffer>) -> Self {
        // SAFETY: the keys and values are CoreVideo's.
        unsafe {
            buffer.remove_attachment(kCVImageBufferCGColorSpaceKey);
            for (key, value) in [
                (
                    kCVImageBufferColorPrimariesKey,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
            ] {
                buffer.set_attachment(key, value, CVAttachmentMode::ShouldPropagate);
            }
        }
        Self(buffer)
    }

    pub fn size(&self) -> (u32, u32) {
        (
            CVPixelBufferGetWidth(&self.0) as u32,
            CVPixelBufferGetHeight(&self.0) as u32,
        )
    }

    /// An IOSurface-backed BGRA buffer with this image.
    pub fn from_bgra(data: &[u8], stride: usize, (w, h): (u32, u32)) -> Result<Self> {
        let (w, h) = (w as usize, h as usize);
        if stride < w * 4 || data.len() < stride * h {
            bail!("frame buffer too small");
        }
        let attributes = buffer_attributes(kCVPixelFormatType_32BGRA, w, h);
        let mut raw = ptr::null_mut();
        // SAFETY: valid arguments; the buffer is released by `CFRetained`.
        let buffer = unsafe {
            status(
                CVPixelBufferCreate(
                    None,
                    w,
                    h,
                    kCVPixelFormatType_32BGRA,
                    Some(attributes.as_opaque()),
                    NonNull::from(&mut raw),
                ),
                "CVPixelBufferCreate",
            )?;
            CFRetained::from_raw(NonNull::new(raw).context("no pixel buffer")?)
        };
        let pixels = Locked::new(&buffer, CVPixelBufferLockFlags(0))?;
        for (y, row) in data.chunks(stride).take(h).enumerate() {
            // SAFETY: the buffer is locked and has `h` rows of at least `w`
            // pixels.
            unsafe {
                ptr::copy_nonoverlapping(row.as_ptr(), pixels.base.add(y * pixels.stride), w * 4)
            };
        }
        drop(pixels);
        Ok(Self::new(buffer))
    }

    /// Copy the pixels to `out`; returns their stride.
    pub fn read(&self, out: &mut Vec<u8>) -> Result<usize> {
        let pixels = Locked::new(&self.0, CVPixelBufferLockFlags::ReadOnly)?;
        let len = pixels.stride * self.size().1 as usize;
        out.clear();
        // SAFETY: locked, and the buffer is that large.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(pixels.base, len) });
        Ok(pixels.stride)
    }

    /// The `IOSurfaceRef` behind the buffer, while it lives.
    pub(crate) fn surface(&self) -> Result<*mut c_void> {
        // The buffer itself holds the surface.
        let surface = CVPixelBufferGetIOSurface(Some(&self.0)).context("no IOSurface")?;
        Ok(CFRetained::as_ptr(&surface).as_ptr().cast())
    }
}

struct Locked<'a> {
    buffer: &'a CVPixelBuffer,
    flags: CVPixelBufferLockFlags,
    base: *mut u8,
    stride: usize,
}

impl<'a> Locked<'a> {
    fn new(buffer: &'a CVPixelBuffer, flags: CVPixelBufferLockFlags) -> Result<Self> {
        // SAFETY: unlocked again when dropped.
        status(
            unsafe { CVPixelBufferLockBaseAddress(buffer, flags) },
            "CVPixelBufferLockBaseAddress",
        )?;
        let locked = Self {
            buffer,
            flags,
            base: CVPixelBufferGetBaseAddress(buffer).cast(),
            stride: CVPixelBufferGetBytesPerRow(buffer),
        };
        if locked.base.is_null() {
            bail!("the pixel buffer has no address");
        }
        Ok(locked)
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: locked in `new` with the same flags.
        unsafe { CVPixelBufferUnlockBaseAddress(self.buffer, self.flags) };
    }
}

fn buffer_attributes(
    format: u32,
    width: usize,
    height: usize,
) -> CFRetained<CFDictionary<CFString, CFType>> {
    let format = CFNumber::new_i32(format as i32);
    let width = CFNumber::new_i32(width as i32);
    let height = CFNumber::new_i32(height as i32);
    let surface = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: CoreVideo's constants.
    let keys = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferWidthKey,
            kCVPixelBufferHeightKey,
            kCVPixelBufferIOSurfacePropertiesKey,
        ]
    };
    CFDictionary::from_slices(
        &keys,
        &[
            format.as_ref(),
            width.as_ref(),
            height.as_ref(),
            surface.as_opaque().as_ref(),
        ],
    )
}

/// Set a property; not every encoder has all of them.
unsafe fn set(session: &CFType, key: &CFString, value: &CFType) -> bool {
    let code = unsafe { VTSessionSetProperty(session, key, Some(value)) };
    if code != 0 {
        tracing::debug!(%key, code, "VideoToolbox property not set");
    }
    code == 0
}

/// What VideoToolbox's callback leaves for the caller.
#[derive(Default)]
struct Output {
    frame: Option<(Vec<u8>, bool)>,
    error: Option<String>,
}

pub struct VtEncoder {
    session: CFRetained<VTCompressionSession>,
    /// Boxed: the callback has its address.
    output: Box<Mutex<Output>>,
    codec: Codec,
    start: Instant,
    last_pts: i64,
    size: (u32, u32),
    low_latency: bool,
    force_key: CFRetained<CFDictionary<CFString, CFType>>,
    /// Frames are passed as pixel buffers.
    pub zero_copy: bool,
}

// SAFETY: the session is used from one thread at a time, and the callback
// only touches the mutex.
unsafe impl Send for VtEncoder {}

impl VtEncoder {
    /// FFmpeg's names for these encoders, which `--encoder` takes.
    pub fn name_for(codec: Codec) -> Option<&'static str> {
        match codec {
            Codec::H264 => Some("h264_videotoolbox"),
            Codec::Hevc => Some("hevc_videotoolbox"),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        Self::name_for(self.codec).unwrap_or("videotoolbox")
    }

    pub fn open(config: &EncoderConfig) -> Result<Self> {
        // The low-latency rate control (a frame's data is out before the next
        // one is in) does not exist for every codec and Mac.
        Self::open_with(config, true).or_else(|e| {
            tracing::debug!("no low-latency rate control: {e:#}");
            Self::open_with(config, false)
        })
    }

    fn open_with(config: &EncoderConfig, low_latency: bool) -> Result<Self> {
        let codec_type = match config.codec {
            Codec::H264 => kCMVideoCodecType_H264,
            Codec::Hevc => kCMVideoCodecType_HEVC,
            other => bail!("VideoToolbox does not encode {}", other.name()),
        };
        let yes: &CFType = CFBoolean::new(true).as_ref();
        let no: &CFType = CFBoolean::new(false).as_ref();
        let (w, h) = (config.width as usize, config.height as usize);
        let output = Box::new(Mutex::new(Output::default()));
        // SAFETY: the arguments are valid, and `output` outlives the session
        // (see `Drop`).
        unsafe {
            let hardware = kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder;
            let spec = if low_latency {
                CFDictionary::from_slices(
                    &[
                        hardware,
                        kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                    ],
                    &[yes, yes],
                )
            } else {
                CFDictionary::from_slices(&[hardware], &[yes])
            };
            let source = buffer_attributes(kCVPixelFormatType_32BGRA, w, h);
            let mut raw = ptr::null_mut();
            status(
                VTCompressionSession::create(
                    None,
                    w as i32,
                    h as i32,
                    codec_type,
                    Some(spec.as_opaque()),
                    Some(source.as_opaque()),
                    None,
                    Some(on_output),
                    ptr::from_ref(&*output).cast_mut().cast(),
                    NonNull::from(&mut raw),
                ),
                "VTCompressionSessionCreate",
            )?;
            let session = CFRetained::from_raw(NonNull::new(raw).context("no session")?);
            let encoder = Self {
                session,
                output,
                codec: config.codec,
                start: Instant::now(),
                last_pts: -1,
                size: (config.width, config.height),
                low_latency,
                force_key: CFDictionary::from_slices(
                    &[kVTEncodeFrameOptionKey_ForceKeyFrame],
                    &[yes],
                ),
                zero_copy: matches!(config.device, crate::HwDevice::CoreVideo),
            };

            let fps = config.fps.max(1) as i32;
            let profile = match config.codec {
                Codec::H264 => kVTProfileLevel_H264_High_AutoLevel,
                _ => kVTProfileLevel_HEVC_Main_AutoLevel,
            };
            let session: &CFType = encoder.session.as_ref();
            set(session, kVTCompressionPropertyKey_RealTime, yes);
            set(session, kVTCompressionPropertyKey_AllowFrameReordering, no);
            set(
                session,
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                yes,
            );
            set(session, kVTCompressionPropertyKey_ProfileLevel, profile);
            let number = CFNumber::new_i32(0);
            set(
                session,
                kVTCompressionPropertyKey_MaxFrameDelayCount,
                number.as_ref(),
            );
            let number = CFNumber::new_i32(fps);
            set(
                session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                number.as_ref(),
            );
            // Keyframes only on demand (stream start, loss recovery).
            let number = CFNumber::new_i32(i32::MAX);
            set(
                session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                number.as_ref(),
            );
            set(
                session,
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            );
            set(
                session,
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            );
            set(
                session,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );
            if !encoder.set_bitrate(config.bitrate_kbps) {
                bail!("cannot set the bitrate");
            }
            status(
                encoder.session.prepare_to_encode_frames(),
                "VTCompressionSessionPrepareToEncodeFrames",
            )?;
            tracing::info!(
                encoder = encoder.name(),
                width = config.width,
                height = config.height,
                fps = config.fps,
                kbps = config.bitrate_kbps,
                zero_copy = encoder.zero_copy,
                low_latency,
                "opened video encoder"
            );
            Ok(encoder)
        }
    }

    /// Applies from the next frame on.
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let bits = kbps.max(1000) as i64 * 1000;
        let session: &CFType = self.session.as_ref();
        let average = CFNumber::new_i64(bits);
        // SAFETY: the values have the types the properties take.
        unsafe {
            if !self.low_latency {
                // Otherwise single frames may take several times their share.
                let bytes = CFNumber::new_i64(bits / 8 / 4);
                let seconds = CFNumber::new_f64(0.25);
                let limits = CFArray::from_objects(&[&*bytes, &*seconds]);
                set(
                    session,
                    kVTCompressionPropertyKey_DataRateLimits,
                    limits.as_opaque().as_ref(),
                );
            }
            set(
                session,
                kVTCompressionPropertyKey_AverageBitRate,
                average.as_ref(),
            )
        }
    }

    pub fn encode_bgra(
        &mut self,
        data: &[u8],
        stride: usize,
        keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        let buffer = PixelBuffer::from_bgra(data, stride, self.size)?;
        self.encode(&buffer, keyframe)
    }

    /// Encode one frame and wait for it. `None` if the encoder dropped it to
    /// keep to the bitrate.
    pub fn encode(&mut self, buffer: &PixelBuffer, keyframe: bool) -> Result<Option<EncodedFrame>> {
        if buffer.size() != self.size {
            bail!("captured frame changed size");
        }
        let started = Instant::now();
        let pts = (self.start.elapsed().as_micros() as i64).max(self.last_pts + 1);
        self.last_pts = pts;
        *self.output.lock() = Output::default();
        // SAFETY: the buffer is retained by the session while it is used.
        unsafe {
            status(
                self.session.encode_frame(
                    &buffer.0,
                    CMTime::new(pts, 1_000_000),
                    kCMTimeInvalid,
                    keyframe.then(|| self.force_key.as_opaque()),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                "VTCompressionSessionEncodeFrame",
            )?;
            status(
                self.session.complete_frames(kCMTimeInvalid),
                "VTCompressionSessionCompleteFrames",
            )?;
        }
        let output = std::mem::take(&mut *self.output.lock());
        if let Some(e) = output.error {
            bail!("{e}");
        }
        Ok(output.frame.map(|(data, keyframe)| EncodedFrame {
            data,
            keyframe,
            encode_us: started.elapsed().as_micros() as u32,
        }))
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // No callbacks come after this, so `output` can go.
        unsafe { self.session.invalidate() };
    }
}

unsafe extern "C-unwind" fn on_output(
    output: *mut c_void,
    _frame: *mut c_void,
    code: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `output` is the encoder's, which outlives the session.
    let output = unsafe { &*output.cast::<Mutex<Output>>() };
    let result = if code != 0 {
        Err(anyhow::anyhow!("VideoToolbox failed ({code})"))
    } else if flags.contains(VTEncodeInfoFlags::FrameDropped) {
        return;
    } else {
        // SAFETY: a valid sample buffer (or null) for the callback's duration.
        match unsafe { sample.as_ref() } {
            Some(sample) => unsafe { annex_b(sample) },
            None => return,
        }
    };
    let mut output = output.lock();
    match result {
        Ok(frame) => output.frame = Some(frame),
        Err(e) => output.error = Some(format!("{e:#}")),
    }
}

/// The encoded frame with start codes, led by the parameter sets if it is a
/// keyframe (which is also returned).
unsafe fn annex_b(sample: &CMSampleBuffer) -> Result<(Vec<u8>, bool)> {
    unsafe {
        let keyframe = sample
            .sample_attachments_array(false)
            .and_then(|array| {
                let array = CFRetained::cast_unchecked::<CFArray<CFDictionary>>(array);
                let first = array.get(0)?;
                let first = CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(first);
                let not_sync = first.get(kCMSampleAttachmentKey_NotSync)?;
                Some(!not_sync.downcast_ref::<CFBoolean>()?.as_bool())
            })
            .unwrap_or(true);
        let format = sample.format_description().context("no format")?;
        let (mut out, mut length_size) = (Vec::new(), 4);
        for (i, set) in parameter_sets(&format)?.into_iter().enumerate() {
            if i == 0 {
                length_size = set.1;
            }
            if keyframe {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(set.0);
            }
        }

        let block = sample.data_buffer().context("no data")?;
        let mut data = vec![0u8; block.data_length()];
        status(
            block.copy_data_bytes(
                0,
                data.len(),
                NonNull::new(data.as_mut_ptr().cast()).context("no data")?,
            ),
            "CMBlockBufferCopyDataBytes",
        )?;
        append_nals(&mut out, &data, length_size)?;
        Ok((out, keyframe))
    }
}

/// Replace each NAL unit's length prefix with a start code.
fn append_nals(out: &mut Vec<u8>, mut data: &[u8], length_size: usize) -> Result<()> {
    if !(1..=4).contains(&length_size) {
        bail!("unsupported NAL length size {length_size}");
    }
    out.reserve(data.len() + 16);
    while data.len() > length_size {
        let (prefix, rest) = data.split_at(length_size);
        let len = prefix.iter().fold(0usize, |n, &b| n << 8 | b as usize);
        if len > rest.len() {
            bail!("truncated NAL unit");
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&rest[..len]);
        data = &rest[len..];
    }
    Ok(())
}

/// The stream's parameter sets (VPS, SPS, PPS), each with the size of the
/// length prefixes in the data.
unsafe fn parameter_sets(format: &CMFormatDescription) -> Result<Vec<(&[u8], usize)>> {
    let get = unsafe {
        if format.media_sub_type() == kCMVideoCodecType_H264 {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex
        } else {
            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex
        }
    };
    let mut sets = Vec::new();
    let mut count = 1;
    while sets.len() < count {
        let (mut data, mut size, mut length_size) = (ptr::null(), 0usize, 4 as c_int);
        // SAFETY: the pointers are to locals; the set lives as long as the
        // format description.
        unsafe {
            status(
                get(
                    format,
                    sets.len(),
                    &mut data,
                    &mut size,
                    &mut count,
                    &mut length_size,
                ),
                "get a parameter set",
            )?;
            sets.push((std::slice::from_raw_parts(data, size), length_size as usize));
        }
    }
    Ok(sets)
}

/// Converts captured frames to full-range BT.709 NV12 on the GPU, which
/// PyroWave's Metal encoder takes.
pub(crate) struct Nv12Converter {
    session: CFRetained<VTPixelTransferSession>,
    pool: CFRetained<CVPixelBufferPool>,
}

// SAFETY: used from one thread at a time.
unsafe impl Send for Nv12Converter {}

impl Nv12Converter {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self> {
        // SAFETY: valid arguments; both objects are released by `CFRetained`.
        unsafe {
            let mut raw = ptr::null_mut();
            status(
                VTPixelTransferSession::create(None, NonNull::from(&mut raw)),
                "VTPixelTransferSessionCreate",
            )?;
            let session = CFRetained::from_raw(NonNull::new(raw).context("no session")?);
            let as_type: &CFType = session.as_ref();
            set(
                as_type,
                kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );
            set(
                as_type,
                kVTPixelTransferPropertyKey_RealTime,
                CFBoolean::new(true).as_ref(),
            );
            let attributes = buffer_attributes(
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                width as usize,
                height as usize,
            );
            let mut raw = ptr::null_mut();
            status(
                CVPixelBufferPool::create(
                    None,
                    None,
                    Some(attributes.as_opaque()),
                    NonNull::from(&mut raw),
                ),
                "CVPixelBufferPoolCreate",
            )?;
            let pool = CFRetained::from_raw(NonNull::new(raw).context("no pool")?);
            Ok(Self { session, pool })
        }
    }

    pub(crate) fn convert(&self, src: &PixelBuffer) -> Result<PixelBuffer> {
        // SAFETY: as above.
        unsafe {
            let mut raw = ptr::null_mut();
            status(
                CVPixelBufferPool::create_pixel_buffer(None, &self.pool, NonNull::from(&mut raw)),
                "CVPixelBufferPoolCreatePixelBuffer",
            )?;
            let dst = CFRetained::from_raw(NonNull::new(raw).context("no pixel buffer")?);
            status(
                self.session.transfer_image(&src.0, &dst),
                "VTPixelTransferSessionTransferImage",
            )?;
            Ok(PixelBuffer(dst))
        }
    }
}

impl Drop for Nv12Converter {
    fn drop(&mut self) {
        unsafe { self.session.invalidate() };
    }
}

/// Converts captured frames to full-range BT.709 Y, Cb and Cr planes at full
/// resolution (4:4:4) with a Metal compute pass: PyroWave's Metal encoder
/// takes 4:4:4 only as three single-plane surfaces, which VideoToolbox does
/// not make.
pub(crate) struct Yuv444Converter {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLComputePipelineState>>,
    pool: CFRetained<CVPixelBufferPool>,
    size: (usize, usize),
}

// SAFETY: used from one thread at a time.
unsafe impl Send for Yuv444Converter {}

const YUV444_SHADER: &str = r"
#include <metal_stdlib>
using namespace metal;

kernel void bgra_to_yuv444(texture2d<float, access::read> src [[texture(0)]],
                           texture2d<float, access::write> y [[texture(1)]],
                           texture2d<float, access::write> cb [[texture(2)]],
                           texture2d<float, access::write> cr [[texture(3)]],
                           uint2 at [[thread_position_in_grid]]) {
    if (at.x >= y.get_width() || at.y >= y.get_height()) {
        return;
    }
    float3 c = src.read(at).rgb;
    // BT.709, full range.
    float luma = dot(c, float3(0.2126, 0.7152, 0.0722));
    y.write(float4(luma), at);
    cb.write(float4((c.b - luma) / 1.8556 + 0.5), at);
    cr.write(float4((c.r - luma) / 1.5748 + 0.5), at);
}
";

impl Yuv444Converter {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self> {
        let device = MTLCreateSystemDefaultDevice().context("no Metal device")?;
        let queue = device.newCommandQueue().context("create a Metal queue")?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(YUV444_SHADER), None)
            .map_err(|e| anyhow::anyhow!("cannot build the 4:4:4 shader: {e}"))?;
        let function = library
            .newFunctionWithName(&NSString::from_str("bgra_to_yuv444"))
            .context("no 4:4:4 shader function")?;
        let pipeline = device
            .newComputePipelineStateWithFunction_error(&function)
            .map_err(|e| anyhow::anyhow!("cannot set up the 4:4:4 shader: {e}"))?;
        let (w, h) = (width as usize, height as usize);
        let attributes = buffer_attributes(kCVPixelFormatType_OneComponent8, w, h);
        let mut raw = ptr::null_mut();
        // SAFETY: valid arguments; the pool is released by `CFRetained`.
        let pool = unsafe {
            status(
                CVPixelBufferPool::create(
                    None,
                    None,
                    Some(attributes.as_opaque()),
                    NonNull::from(&mut raw),
                ),
                "CVPixelBufferPoolCreate",
            )?;
            CFRetained::from_raw(NonNull::new(raw).context("no pool")?)
        };
        Ok(Self {
            device,
            queue,
            pipeline,
            pool,
            size: (w, h),
        })
    }

    /// A texture on plane 0 of `buffer`'s surface.
    fn texture(
        &self,
        buffer: &PixelBuffer,
        format: MTLPixelFormat,
        usage: MTLTextureUsage,
    ) -> Result<Retained<ProtocolObject<dyn MTLTexture>>> {
        let surface = CVPixelBufferGetIOSurface(Some(&buffer.0)).context("no IOSurface")?;
        // SAFETY: a plain descriptor for a 2D texture.
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                self.size.0,
                self.size.1,
                false,
            )
        };
        desc.setUsage(usage);
        desc.setStorageMode(MTLStorageMode::Shared);
        self.device
            .newTextureWithDescriptor_iosurface_plane(&desc, &surface, 0)
            .context("cannot use a surface as a Metal texture")
    }

    /// Convert `src` (BGRA) into new Y, Cb and Cr buffers, waiting for the
    /// GPU to finish.
    pub(crate) fn convert(&self, src: &PixelBuffer) -> Result<[PixelBuffer; 3]> {
        let plane = || -> Result<PixelBuffer> {
            let mut raw = ptr::null_mut();
            // SAFETY: as in `new`.
            unsafe {
                status(
                    CVPixelBufferPool::create_pixel_buffer(
                        None,
                        &self.pool,
                        NonNull::from(&mut raw),
                    ),
                    "CVPixelBufferPoolCreatePixelBuffer",
                )?;
                Ok(PixelBuffer(CFRetained::from_raw(
                    NonNull::new(raw).context("no pixel buffer")?,
                )))
            }
        };
        let planes = [plane()?, plane()?, plane()?];
        let input = self.texture(src, MTLPixelFormat::BGRA8Unorm, MTLTextureUsage::ShaderRead)?;
        let outputs = planes
            .iter()
            .map(|p| self.texture(p, MTLPixelFormat::R8Unorm, MTLTextureUsage::ShaderWrite))
            .collect::<Result<Vec<_>>>()?;
        let command_buffer = self
            .queue
            .commandBuffer()
            .context("create a Metal command buffer")?;
        let encoder = command_buffer
            .computeCommandEncoder()
            .context("create a Metal compute encoder")?;
        encoder.setComputePipelineState(&self.pipeline);
        // SAFETY: the textures outlive the command buffer, which is waited for.
        unsafe {
            encoder.setTexture_atIndex(Some(&input), 0);
            for (i, t) in outputs.iter().enumerate() {
                encoder.setTexture_atIndex(Some(t), i + 1);
            }
        }
        const GROUP: usize = 16;
        encoder.dispatchThreadgroups_threadsPerThreadgroup(
            MTLSize {
                width: self.size.0.div_ceil(GROUP),
                height: self.size.1.div_ceil(GROUP),
                depth: 1,
            },
            MTLSize {
                width: GROUP,
                height: GROUP,
                depth: 1,
            },
        );
        encoder.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        if command_buffer.status() != MTLCommandBufferStatus::Completed {
            bail!("the 4:4:4 conversion failed: {:?}", command_buffer.error());
        }
        Ok(planes)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_video::kCVImageBufferTransferFunction_sRGB;

    use super::*;
    use crate::{ColorMatrix, Decoder, Encoder, EncoderInput, HwDevice};

    #[test]
    fn nal_lengths_become_start_codes() {
        let mut out = vec![9];
        append_nals(&mut out, &[0, 0, 0, 2, 1, 2, 0, 0, 0, 1, 3], 4).unwrap();
        assert_eq!(out, [9, 0, 0, 0, 1, 1, 2, 0, 0, 0, 1, 3]);
        assert!(append_nals(&mut out, &[0, 0, 0, 9, 1], 4).is_err());
    }

    /// PyroWave keeps colour at full resolution from pixel buffers too.
    #[test]
    fn pyrowave_pixel_buffers_keep_full_chroma() {
        // The library, and a GPU it runs on.
        if let Err(e) = Decoder::open(Codec::PyroWave, 256, 64, true) {
            eprintln!("skipping: {e:#}");
            return;
        }
        let (w, h) = (256u32, 64u32);
        let bgra = crate::decoder::tests::stripes(w as usize, h as usize);
        let buffer = PixelBuffer::from_bgra(&bgra, w as usize * 4, (w, h)).unwrap();
        for full_chroma in [true, false] {
            let config = EncoderConfig {
                codec: Codec::PyroWave,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 20_000,
                device: HwDevice::CoreVideo,
                encoder: None,
                full_chroma,
                software: false,
            };
            // The library loads on CI runners, but their virtual GPU has no PyroWave.
            let mut enc = match Encoder::open(&config) {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("skipping: {e:#}");
                    return;
                }
            };
            assert!(!enc.wants_cpu_input());
            assert_eq!(enc.full_chroma(), full_chroma);
            let out = enc
                .encode(EncoderInput::PixelBuffer(&buffer), true)
                .unwrap()
                .unwrap();
            let mut dec =
                Decoder::open_with(Codec::PyroWave, w, h, false, false, full_chroma).unwrap();
            let frame = dec.decode(&out.data).unwrap().unwrap();
            let spread = crate::decoder::tests::cr_spread(&frame);
            eprintln!("full_chroma {full_chroma}: Cr spread {spread:.1}");
            if full_chroma {
                assert!(spread > 100.0, "{spread}");
            } else {
                assert!(spread < 20.0, "{spread}");
            }
        }
    }

    /// Blocks of different colours come out of every encoder that takes
    /// pixel buffers with the right brightness, every frame at once.
    #[test]
    fn encodes_pixel_buffers() {
        let (w, h) = (1280u32, 720u32);
        let colour = |x: u32, y: u32| -> [u8; 4] {
            let n = (x / 40 + y / 40 * 7) as u8;
            [
                n.wrapping_mul(83),
                n.wrapping_mul(151),
                n.wrapping_mul(199),
                255,
            ]
        };
        let mut bgra = Vec::new();
        for y in 0..h {
            for x in 0..w {
                bgra.extend_from_slice(&colour(x, y));
            }
        }
        let buffer = PixelBuffer::from_bgra(&bgra, w as usize * 4, (w, h)).unwrap();
        // As ScreenCaptureKit labels its frames.
        // SAFETY: the key and value are CoreVideo's.
        unsafe {
            buffer.0.set_attachment(
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_sRGB,
                CVAttachmentMode::ShouldPropagate,
            );
        }
        let buffer = PixelBuffer::new(buffer.0);
        let mut back = Vec::new();
        let stride = buffer.read(&mut back).unwrap();
        assert_eq!(back[stride * 100..][..400], bgra[w as usize * 400..][..400]);
        for codec in [Codec::H264, Codec::Hevc, Codec::PyroWave] {
            let mut enc = match Encoder::open(&EncoderConfig {
                codec,
                width: w,
                height: h,
                fps: 60,
                bitrate_kbps: 50_000,
                device: HwDevice::CoreVideo,
                encoder: None,
                full_chroma: false,
                software: false,
            }) {
                Ok(e) if !e.wants_cpu_input() => e,
                _ => {
                    eprintln!("skipping {codec:?}: no encoder for pixel buffers here");
                    continue;
                }
            };
            let mut dec = Decoder::open(codec, w, h, false).unwrap();
            let (mut frame, mut times) = (None, Vec::new());
            for n in 0..10 {
                if n == 5 && codec != Codec::PyroWave {
                    assert!(enc.set_bitrate(30_000));
                }
                let key = n == 0 || n == 7;
                let out = enc
                    .encode(EncoderInput::PixelBuffer(&buffer), key)
                    .unwrap()
                    .expect("a frame for every frame");
                assert!(out.keyframe || !key, "keyframe request ignored");
                times.push((out.encode_us, out.data.len()));
                frame = Some(dec.decode(&out.data).unwrap().expect("decoded at once"));
            }
            eprintln!("{}: (µs, bytes) per frame {times:?}", enc.name());
            let frame = frame.unwrap();
            assert_eq!(frame.matrix, ColorMatrix::Bt709);
            let (luma, stride) = frame.plane(0);
            for y in (20..h).step_by(40) {
                for x in (20..w).step_by(40) {
                    let [b, g, r, _] = colour(x, y).map(|c| c as f32 / 255.0);
                    let want = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                    let got = luma[y as usize * stride + x as usize] as f32;
                    let got = if frame.full_range {
                        got / 255.0
                    } else {
                        (got - 16.0) / 219.0
                    };
                    assert!(
                        (got - want).abs() < 0.03,
                        "{} at {x},{y}: {got:.3} instead of {want:.3}",
                        enc.name()
                    );
                }
            }
        }
    }
}
