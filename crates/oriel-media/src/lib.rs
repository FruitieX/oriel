//! Video encoding and decoding on top of FFmpeg (raw `ffmpeg-sys-next`).
//!
//! The encoder takes either CPU BGRA frames or, without a copy, the
//! platform's GPU frames: D3D11 textures on Windows (NVENC, AMF) and DMA-BUFs
//! on Linux (VAAPI) and CoreVideo pixel buffers on macOS (VideoToolbox). The decoder prefers the platform's hardware
//! decoder and hands out CPU-side YUV frames. Android has no FFmpeg: it
//! decodes with MediaCodec (see `android`) and cannot encode.

#[cfg(not(target_os = "android"))]
pub use ffmpeg_sys_next as ff;

mod formats;
pub use formats::{ColorMatrix, PlaneFormat};

#[cfg(not(target_os = "android"))]
mod decoder;
#[cfg(target_os = "linux")]
mod dmabuf;
#[cfg(not(target_os = "android"))]
mod encoder;
#[cfg(not(target_os = "android"))]
pub mod pyrowave;
#[cfg(not(target_os = "android"))]
mod util;
#[cfg(target_os = "linux")]
mod v4l2;
#[cfg(target_os = "macos")]
mod videotoolbox;

#[cfg(not(target_os = "android"))]
pub use decoder::{DecodedFrame, Decoder, Frame};
#[cfg(target_os = "linux")]
pub use decoder::{DmabufFrame, DmabufPlane};
#[cfg(target_os = "linux")]
pub use dmabuf::{CapturedDmabuf, DmabufReader, dmabuf_modifiers};
#[cfg(not(target_os = "android"))]
pub use encoder::{
    EncodedFrame, Encoder, EncoderConfig, EncoderInput, HwDevice, available_codecs,
    available_encoders,
};
#[cfg(not(target_os = "android"))]
pub use pyrowave::{
    EXTERNAL_MEMORY_HANDLE as PYROWAVE_EXTERNAL_MEMORY, ExternalPlane, PyroDecoder,
    available as pyrowave_available,
};

#[cfg(target_os = "macos")]
pub use videotoolbox::PixelBuffer;

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::{
    DecodedFrame, Decoder, EXTERNAL_MEMORY_HANDLE as PYROWAVE_EXTERNAL_MEMORY, EncodedFrame,
    Encoder, EncoderConfig, EncoderInput, ExternalPlane, Frame, HwDevice, PyroDecoder,
    available as pyrowave_available, available_codecs, share,
};

/// Route FFmpeg's log output through `tracing` at a quiet level.
pub fn init_logging() {
    #[cfg(not(target_os = "android"))]
    unsafe {
        ff::av_log_set_level(ff::AV_LOG_ERROR)
    };
}
