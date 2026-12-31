//! Screen capture backends.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use oriel_media::HwDevice;
use oriel_proto::{CursorShape, DisplayInfo};
use parking_lot::Mutex;

use crate::cursor::CursorPos;

#[cfg(target_os = "android")]
mod android;
#[cfg(windows)]
mod dxgi;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(windows)]
mod sudovda;
pub mod test_pattern;
#[cfg(target_os = "macos")]
mod virtual_display;
#[cfg(windows)]
mod wgc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceKind {
    /// The platform's real capture backend.
    #[default]
    Auto,
    /// Synthetic animated frames; input is drawn instead of injected.
    TestPattern,
}

/// Where the captured surface sits on the host's desktop, for mapping
/// absolute mouse positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Geometry {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// The GNOME session that shows it (its PipeWire node), which is the
    /// one that takes positions on it; 0 elsewhere.
    pub session: u32,
}

pub trait Capturer {
    fn size(&self) -> (u32, u32);

    fn geometry(&self) -> Geometry;

    /// Something to keep alive while capturing the same target again
    /// (a virtual monitor), so a restarted capture finds it unchanged.
    fn keep_alive(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        None
    }

    /// Device the frames live on, for zero-copy encoding.
    fn hw_device(&self) -> HwDevice {
        HwDevice::None
    }

    /// Wait up to `timeout` for the screen to change. The latest image is
    /// kept, so it can be encoded later (rate limiting, keyframe requests).
    /// Returns whether a new image arrived. Errors mean the capture must be
    /// recreated (display mode change, desktop switch, ...).
    fn next_frame(&mut self, timeout: Duration) -> Result<bool>;

    /// The latest image as BGRA in CPU memory.
    fn cpu_frame(&mut self) -> Result<(&[u8], usize)>;

    /// Copy the latest image into a BGRA `ID3D11Texture2D` array slice.
    #[cfg(windows)]
    fn copy_to_texture(&mut self, _dst: *mut std::ffi::c_void, _index: u32) -> Result<()> {
        anyhow::bail!("capture source has no GPU frames")
    }

    /// The latest image in GPU memory, ready to be read.
    #[cfg(target_os = "linux")]
    fn dmabuf(&mut self) -> Result<&oriel_media::CapturedDmabuf> {
        anyhow::bail!("capture source has no GPU frames")
    }

    /// The latest image, for encoding it where it is.
    #[cfg(target_os = "macos")]
    fn pixel_buffer(&mut self) -> Result<&oriel_media::PixelBuffer> {
        anyhow::bail!("capture source has no GPU frames")
    }

    /// The encoder keeps failing on this capturer's GPU frames. True if
    /// reopening it gives frames it may have more luck with.
    fn gpu_frames_failed(&mut self) -> bool {
        false
    }

    fn cursor(&mut self) -> CursorPos;

    /// A new cursor image, if it changed since the last call.
    fn cursor_shape(&mut self) -> Option<CursorShape>;
}

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A physical display (`None`: the primary one).
    Display(Option<u32>),
    /// A virtual monitor created for the client. The number tells those of
    /// one session apart: 0 for the main surface's, then one per added one.
    Virtual(oriel_proto::VirtualMode, u32),
}

impl Target {
    /// The virtual monitor that surface `surface` of a session streams.
    pub fn for_surface(mode: oriel_proto::VirtualMode, surface: oriel_proto::SurfaceId) -> Self {
        Target::Virtual(mode, surface.saturating_sub(oriel_proto::MAIN_SURFACE))
    }
}

/// Whether this host can stream several displays at once.
pub fn multiple_surfaces(source: SourceKind) -> bool {
    source == SourceKind::TestPattern || !cfg!(target_os = "android")
}

/// Whether this host can create virtual monitors.
pub fn virtual_display_available(source: SourceKind) -> bool {
    match source {
        #[cfg(target_os = "linux")]
        SourceKind::Auto => crate::gnome::GnomeSession::available(),
        #[cfg(windows)]
        SourceKind::Auto => sudovda::available(),
        #[cfg(target_os = "macos")]
        SourceKind::Auto => virtual_display::available(),
        SourceKind::TestPattern => true,
        #[allow(unreachable_patterns)]
        _ => false,
    }
}

/// Whether no monitor is attached for `display` to be shown on, so that it
/// would never send a picture (Windows).
pub fn no_monitor(source: SourceKind, display: Option<u32>) -> bool {
    #[cfg(windows)]
    return source == SourceKind::Auto && dxgi::is_placeholder(display);
    #[cfg(not(windows))]
    {
        let _ = (source, display);
        false
    }
}

/// Whether streaming a virtual monitor means waiting for it: Windows takes
/// a while to attach a new one, during which an existing display can be
/// shown.
pub fn virtual_display_is_slow(source: SourceKind) -> bool {
    #[cfg(windows)]
    return source == SourceKind::Auto && !sudovda::in_use();
    #[cfg(not(windows))]
    {
        let _ = source;
        false
    }
}

/// Have the host's own displays mirror the virtual monitor (macOS), so the
/// windows already open are on it. Elsewhere the virtual monitor extends
/// the desktop.
pub fn set_mirror(source: SourceKind, on: bool) {
    #[cfg(target_os = "macos")]
    if source == SourceKind::Auto {
        macos::set_mirror(on);
    }
    let _ = (source, on);
}

/// Show text and windows on the virtual monitors at `percent` of their
/// normal size (`None`: as the system recommends), now and when one is
/// added. Windows only: macOS makes large ones Retina displays by itself.
pub fn set_scale(source: SourceKind, percent: Option<u32>) {
    #[cfg(windows)]
    if source == SourceKind::Auto {
        sudovda::set_scale(percent);
    }
    let _ = (source, percent);
}

/// A session's claim on the extra display's mode (see `claim_virtual`).
/// Windows keeps one virtual monitor of each number for all sessions: the
/// newest claim sets its mode, and dropping a claim gives it back to the one
/// before.
/// Elsewhere a virtual monitor belongs to one capture session, which opens
/// it in its target's mode, so there are no claims.
pub struct VirtualClaim {
    #[cfg(windows)]
    inner: sudovda::Claim,
}

impl VirtualClaim {
    /// Ask for another mode; this claim becomes the newest.
    pub fn set(&mut self, mode: oriel_proto::VirtualMode) {
        #[cfg(windows)]
        self.inner.set(mode);
        #[cfg(not(windows))]
        let _ = mode;
    }
}

/// Claim the extra display's mode for a session. Without `resize`, a
/// session that finds the extra display in use streams it as it is
/// (`None`); with it, the display takes `mode` until the claim is dropped or
/// a newer one replaces it.
pub fn claim_virtual(
    source: SourceKind,
    mode: oriel_proto::VirtualMode,
    number: u32,
    resize: bool,
) -> Option<VirtualClaim> {
    #[cfg(windows)]
    if source == SourceKind::Auto {
        return sudovda::claim(mode, number, resize).map(|inner| VirtualClaim { inner });
    }
    let _ = (source, mode, number, resize);
    None
}

/// Whether reopening `to` can keep what capturing `from` kept alive. On
/// Windows the virtual monitor is resized in place rather than recreated.
pub fn same_target(from: Target, to: Target) -> bool {
    #[cfg(windows)]
    if let (Target::Virtual(_, a), Target::Virtual(_, b)) = (from, to) {
        return a == b;
    }
    from == to
}

/// State shared between the test pattern source and its input sink.
pub type TestState = Arc<Mutex<test_pattern::State>>;

pub fn list_displays(source: SourceKind) -> Vec<DisplayInfo> {
    match source {
        #[cfg(windows)]
        SourceKind::Auto => dxgi::list_displays().unwrap_or_else(|e| {
            tracing::warn!("cannot enumerate displays: {e:#}");
            Vec::new()
        }),
        #[cfg(target_os = "linux")]
        SourceKind::Auto => crate::gnome::list_displays().unwrap_or_else(|e| {
            tracing::warn!("cannot enumerate displays: {e:#}");
            Vec::new()
        }),
        #[cfg(target_os = "macos")]
        SourceKind::Auto => crate::mac::list_displays(),
        #[cfg(target_os = "android")]
        SourceKind::Auto => android::display().into_iter().collect(),
        _ => test_pattern::displays(),
    }
}

/// A display mode set for the session, restored when dropped.
pub trait DisplayMode: Send {
    /// The size actually set (the closest the display supports).
    fn size(&self) -> (u32, u32);
    /// Set the mode again if Windows dropped it (a monitor that slept or
    /// reconnected comes back in its own mode). True when it did.
    fn reapply(&self) -> bool;
    /// Leave the mode in place when dropped: another one replaced it.
    fn keep(&self);
}

pub type ModeGuard = Box<dyn DisplayMode>;

/// Of the sizes a display supports, the one closest to `want`: the same
/// shape first, then the nearest size.
pub fn closest_mode(modes: &[(u32, u32)], want: (u32, u32)) -> Option<(u32, u32)> {
    let ln = |a: f64, b: f64| (a / b).ln().abs();
    let cost = |&(w, h): &(u32, u32)| {
        let shape = ln(w as f64 / h as f64, want.0 as f64 / want.1 as f64);
        let area = ln((w * h) as f64, (want.0 * want.1) as f64);
        // A 2% different shape still counts as the same.
        let shape = if shape < 0.02 { 0.0 } else { 10.0 + shape };
        shape + area
    };
    modes
        .iter()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .min_by(|a, b| cost(a).total_cmp(&cost(b)))
        .copied()
}

/// Switch the host display's resolution for the session.
pub fn set_display_mode(
    source: SourceKind,
    display: Option<u32>,
    (width, height): (u32, u32),
) -> Result<ModeGuard> {
    match source {
        #[cfg(windows)]
        SourceKind::Auto => Ok(Box::new(dxgi::set_display_mode(display, width, height)?)),
        #[cfg(target_os = "macos")]
        SourceKind::Auto => macos::set_mode(display, (width, height)),
        _ => {
            let _ = (display, width, height);
            anyhow::bail!("this host cannot change its resolution")
        }
    }
}

/// How Windows hosts capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Method {
    #[default]
    Duplication,
    /// Windows Graphics Capture (see `wgc`).
    GraphicsCapture,
}

pub fn open(
    source: SourceKind,
    target: Target,
    method: Method,
    test: &TestState,
) -> Result<Box<dyn Capturer>> {
    #[cfg(not(windows))]
    let _ = method;
    match source {
        #[cfg(target_os = "android")]
        SourceKind::Auto => {
            let _ = target;
            Ok(Box::new(android::ScreenShare::open()?))
        }
        #[cfg(windows)]
        SourceKind::Auto => match (target, method) {
            (Target::Display(display), Method::Duplication) => {
                Ok(Box::new(dxgi::DxgiCapturer::open(display)?))
            }
            (Target::Display(display), Method::GraphicsCapture) => {
                Ok(Box::new(wgc::WgcCapturer::open(display)?))
            }
            (Target::Virtual(mode, number), Method::Duplication) => Ok(Box::new(
                dxgi::DxgiCapturer::open_virtual(sudovda::acquire(mode, number)?)?,
            )),
            (Target::Virtual(mode, number), Method::GraphicsCapture) => Ok(Box::new(
                wgc::WgcCapturer::open_virtual(sudovda::acquire(mode, number)?)?,
            )),
        },
        #[cfg(target_os = "linux")]
        SourceKind::Auto => {
            if !crate::gnome::GnomeSession::available() {
                anyhow::bail!("hosting on Linux needs a GNOME session for now");
            }
            Ok(Box::new(pipewire::PipeWireCapturer::open(target)?))
        }
        #[cfg(target_os = "macos")]
        SourceKind::Auto => Ok(Box::new(macos::ScreenCapturer::open(target)?)),
        _ => Ok(Box::new(test_pattern::TestPattern::new(
            target,
            test.clone(),
        )?)),
    }
}

#[cfg(test)]
mod tests {
    use super::closest_mode;

    #[test]
    fn closest_mode_keeps_the_shape() {
        let modes = [
            (3840, 2160),
            (2560, 1440),
            (1920, 1200),
            (1920, 1080),
            (1680, 1050),
            (1280, 1024),
            (1280, 720),
            (800, 600),
        ];
        assert_eq!(closest_mode(&modes, (1920, 1080)), Some((1920, 1080)));
        // Half of a 2560×1440 screen: 16:9 again.
        assert_eq!(closest_mode(&modes, (1280, 720)), Some((1280, 720)));
        // 16:10 at a size the display lacks: the nearest 16:10 one.
        assert_eq!(closest_mode(&modes, (1440, 900)), Some((1680, 1050)));
        // Tiny: the smallest of that shape.
        assert_eq!(closest_mode(&modes, (256, 144)), Some((1280, 720)));
        // No mode of that shape: the nearest size.
        assert_eq!(closest_mode(&modes, (1000, 1000)), Some((1280, 1024)));
        assert_eq!(closest_mode(&[], (1000, 1000)), None);
    }
}
