//! macOS capture with ScreenCaptureKit. Frames arrive as IOSurface-backed
//! buffers (only when the screen changed) and go to the encoder as they are.

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGColorSpace,
    CGCompleteDisplayConfiguration, CGConfigureDisplayMirrorOfDisplay, CGConfigureOption,
    CGContext, CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayMirrorsDisplay, CGDisplayMode,
    CGDisplaySetDisplayMode, CGDisplayVendorNumber, CGError, CGEvent, CGGetOnlineDisplayList,
    CGImage, CGRestorePermanentDisplayConfiguration, kCGColorSpaceSRGB, kCGNullDirectDisplay,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_32BGRA;
use oriel_media::{HwDevice, PixelBuffer};
use oriel_proto::{CursorShape, VirtualMode};
use oriel_sck::bindings::{
    SCCaptureResolutionType, SCFrameStatus, SCStreamConfiguration, SCStreamFrameInfoStatus,
    SCStreamOutputType,
};
use parking_lot::{Condvar, Mutex};

use super::{Capturer, Geometry, virtual_display::VirtualDisplay};
use crate::{
    cursor::{self, CursorPos},
    mac,
};

/// How often to look for another cursor image or display layout.
const CURSOR_EVERY: Duration = Duration::from_millis(40);
const LAYOUT_EVERY: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Latest {
    frame: Option<PixelBuffer>,
    error: Option<String>,
}

type Shared = Arc<(Mutex<Latest>, Condvar)>;

pub struct ScreenCapturer {
    display: CGDirectDisplayID,
    /// In points.
    bounds: CGRect,
    /// In pixels.
    size: (u32, u32),
    shared: Shared,
    current: Option<PixelBuffer>,
    /// `current`'s pixels, once asked for.
    cpu: Vec<u8>,
    cpu_stride: Option<usize>,
    cursor_checked: Option<Instant>,
    cursor_id: u64,
    /// Where the pointer was when macOS hid it, and whether it moved since.
    cursor_hidden: Option<(CGPoint, bool)>,
    layout_checked: Instant,
    /// Stopped before the display goes.
    _stream: oriel_sck::Stream,
    virtual_display: Option<Arc<VirtualDisplay>>,
}

impl ScreenCapturer {
    pub fn open(target: super::Target) -> Result<Self> {
        match target {
            super::Target::Display(index) => Self::open_display(mac::display(index)?, None),
            super::Target::Virtual(mode, number) => {
                let display = virtual_display(mode, number)?;
                Self::open_display(display.id(), Some(display.clone())).inspect_err(|_| {
                    // The pipeline retries: keep the display for that, rather
                    // than adding and removing one every time.
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_secs(5));
                        drop(display);
                    });
                })
            }
        }
    }

    fn open_display(
        id: CGDirectDisplayID,
        virtual_display: Option<Arc<VirtualDisplay>>,
    ) -> Result<Self> {
        let (bounds, size) = mac::layout(id)?;
        let shared: Shared = Default::default();
        let source = oriel_sck::display(Some(id))?;
        // SAFETY: plain properties.
        let config = unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(size.0 as usize);
            config.setHeight(size.1 as usize);
            config.setCaptureResolution(SCCaptureResolutionType::Best);
            // As often as the display refreshes; the pipeline paces itself.
            config.setMinimumFrameInterval(CMTime::new(0, 1));
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setColorSpaceName(kCGColorSpaceSRGB);
            // The client draws the cursor.
            config.setShowsCursor(false);
            // Two frames are held here, the rest are for macOS to draw into.
            config.setQueueDepth(6);
            config
        };
        let (on_frame, on_stop) = (shared.clone(), shared.clone());
        let stream = oriel_sck::Stream::start(
            &source,
            &config,
            SCStreamOutputType::Screen,
            move |sample| {
                // SAFETY: a valid sample buffer from ScreenCaptureKit.
                if let Some(frame) = unsafe { complete_frame(sample) } {
                    on_frame.0.lock().frame = Some(frame);
                    on_frame.1.notify_all();
                }
            },
            move |error| {
                on_stop.0.lock().error = Some(error);
                on_stop.1.notify_all();
            },
        )?;
        tracing::info!(
            id,
            width = size.0,
            height = size.1,
            "capturing with ScreenCaptureKit"
        );
        Ok(Self {
            display: id,
            bounds,
            size,
            shared,
            current: None,
            cpu: Vec::new(),
            cpu_stride: None,
            cursor_checked: None,
            cursor_id: 0,
            cursor_hidden: None,
            layout_checked: Instant::now(),
            _stream: stream,
            virtual_display,
        })
    }

    /// Pixels per point.
    fn scale(&self) -> f64 {
        self.size.0 as f64 / self.bounds.size.width.max(1.0)
    }
}

/// The picture in a sample, if it is a new one.
unsafe fn complete_frame(sample: &CMSampleBuffer) -> Option<PixelBuffer> {
    unsafe {
        let attachments = sample.sample_attachments_array(false)?;
        let attachments = CFRetained::cast_unchecked::<CFArray<CFDictionary>>(attachments);
        let info = attachments.get(0)?;
        let info = CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info);
        // NSString and CFString are the same.
        let key = &*std::ptr::from_ref(SCStreamFrameInfoStatus).cast::<CFString>();
        let status = info.get(key)?;
        let status = status.downcast_ref::<CFNumber>()?.as_isize()?;
        if status != SCFrameStatus::Complete.0 {
            return None;
        }
        Some(PixelBuffer::new(sample.image_buffer()?))
    }
}

impl Capturer for ScreenCapturer {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn geometry(&self) -> Geometry {
        Geometry {
            left: self.bounds.origin.x as i32,
            top: self.bounds.origin.y as i32,
            width: self.size.0,
            height: self.size.1,
            session: 0,
        }
    }

    fn keep_alive(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.virtual_display.clone().map(|d| d as _)
    }

    fn hw_device(&self) -> HwDevice {
        HwDevice::CoreVideo
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<bool> {
        if self.layout_checked.elapsed() >= LAYOUT_EVERY {
            self.layout_checked = Instant::now();
            // The stream would go on at the old size, scaled.
            if mac::layout(self.display)? != (self.bounds, self.size) {
                bail!("the display's mode or place changed");
            }
        }
        let (latest, arrived) = &*self.shared;
        let mut latest = latest.lock();
        if latest.frame.is_none() && latest.error.is_none() {
            arrived.wait_for(&mut latest, timeout);
        }
        if let Some(e) = &latest.error {
            bail!("macOS stopped the capture: {e}");
        }
        let Some(frame) = latest.frame.take() else {
            return Ok(false);
        };
        if frame.size() != self.size {
            bail!("captured frames changed size");
        }
        self.current = Some(frame);
        self.cpu_stride = None;
        Ok(true)
    }

    fn pixel_buffer(&mut self) -> Result<&PixelBuffer> {
        self.current.as_ref().context("no frame yet")
    }

    fn cpu_frame(&mut self) -> Result<(&[u8], usize)> {
        let frame = self.current.as_ref().context("no frame yet")?;
        let stride = match self.cpu_stride {
            Some(stride) => stride,
            None => *self.cpu_stride.insert(frame.read(&mut self.cpu)?),
        };
        Ok((&self.cpu, stride))
    }

    fn cursor(&mut self) -> CursorPos {
        let event = CGEvent::new(None);
        let at = CGEvent::location(event.as_deref());
        let (x, y) = (
            (at.x - self.bounds.origin.x) * self.scale(),
            (at.y - self.bounds.origin.y) * self.scale(),
        );
        let here = x >= 0.0 && y >= 0.0 && x < self.size.0 as f64 && y < self.size.1 as f64;
        // macOS hides the pointer while typing until the mouse moves, but
        // moves that are injected do not count: the pointer would stay hidden
        // for the client. Moved since it was hidden, it shows again; one
        // hidden and left alone (a video playing) stays hidden.
        // SAFETY: a plain query.
        let shown = unsafe { CGCursorIsVisible() } != 0;
        let visible = if shown {
            self.cursor_hidden = None;
            true
        } else {
            let (from, moved) = self.cursor_hidden.get_or_insert((at, false));
            *moved |= (at.x - from.x).abs() >= 1.0 || (at.y - from.y).abs() >= 1.0;
            *moved
        };
        CursorPos {
            visible: here && visible,
            // macOS does not tell whether a game has taken the mouse; the
            // client can be set to captured mode.
            captured: false,
            x: x as i32,
            y: y as i32,
        }
    }

    fn cursor_shape(&mut self) -> Option<CursorShape> {
        if self
            .cursor_checked
            .is_some_and(|at| at.elapsed() < CURSOR_EVERY)
        {
            return None;
        }
        self.cursor_checked = Some(Instant::now());
        let scale = self.scale();
        // Newer versions of macOS may not tell; an arrow is better than none.
        let shape = autoreleasepool(|_| system_cursor(scale))
            .or_else(|| (self.cursor_id == 0).then(cursor::arrow))?;
        if shape.id == self.cursor_id {
            return None;
        }
        self.cursor_id = shape.id;
        Some(shape)
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGCursorIsVisible() -> std::ffi::c_int;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: Option<&CGColorSpace>,
        bitmap_info: u32,
    ) -> *mut CGContext;
}

/// The cursor now shown, at `scale` pixels per point.
fn system_cursor(scale: f64) -> Option<CursorShape> {
    const PREMULTIPLIED_LAST: u32 = 1;
    const BYTE_ORDER_32_BIG: u32 = 4 << 12;
    #[allow(deprecated)] // there is no other way to get it
    let cursor = NSCursor::currentSystemCursor()?;
    let (image, hotspot) = (cursor.image(), cursor.hotSpot());
    let points = image.size();
    let (w, h) = (
        (points.width * scale).round() as usize,
        (points.height * scale).round() as usize,
    );
    if !(1..=512).contains(&w) || !(1..=512).contains(&h) {
        return None;
    }
    let mut rect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: w as f64,
            height: h as f64,
        },
    };
    let mut rgba = vec![0u8; w * h * 4];
    // SAFETY: the context draws into `rgba`, which outlives it and has the
    // size given.
    unsafe {
        // The representation best for this size.
        let image = image.CGImageForProposedRect_context_hints(&mut rect, None, None)?;
        let image: &CGImage = &image;
        rect.origin = CGPoint { x: 0.0, y: 0.0 };
        rect.size = CGSize {
            width: w as f64,
            height: h as f64,
        };
        let space = CGColorSpace::with_name(Some(kCGColorSpaceSRGB))?;
        let context = CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            w,
            h,
            8,
            w * 4,
            Some(&space),
            PREMULTIPLIED_LAST | BYTE_ORDER_32_BIG,
        );
        let context = CFRetained::from_raw(std::ptr::NonNull::new(context)?);
        CGContext::draw_image(Some(&context), rect, Some(image));
    }
    unpremultiply(&mut rgba);
    Some(cursor::make_shape(
        w as u32,
        h as u32,
        ((hotspot.x * scale).round() as u32).min(w as u32 - 1),
        ((hotspot.y * scale).round() as u32).min(h as u32 - 1),
        rgba,
    ))
}

fn unpremultiply(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a != 0 && a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// The virtual displays in use, by mode and number.
type Running = ((VirtualMode, u32), Weak<VirtualDisplay>);
static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());
/// Whether the Mac's own displays mirror the first virtual one
/// (`set_mirror`).
static MIRROR: AtomicBool = AtomicBool::new(false);

/// The virtual display of this number and mode, created on first use.
fn virtual_display(mode: VirtualMode, number: u32) -> Result<Arc<VirtualDisplay>> {
    let mut running = RUNNING.lock();
    running.retain(|(_, display)| display.strong_count() > 0);
    if let Some(display) = running
        .iter()
        .find(|(key, _)| *key == (mode, number))
        .and_then(|(_, display)| display.upgrade())
    {
        return Ok(display);
    }
    let display = Arc::new(VirtualDisplay::new(mode, number)?);
    if number == 0 && MIRROR.load(Ordering::Relaxed) {
        mirror(display.id(), true);
    }
    running.push(((mode, number), Arc::downgrade(&display)));
    Ok(display)
}

/// Have the Mac's own displays mirror the virtual one (now, if there is
/// one, and whenever one is made), so the windows already open are on it,
/// at its size. The virtual display going ends it.
pub fn set_mirror(on: bool) {
    if MIRROR.swap(on, Ordering::Relaxed) == on {
        return;
    }
    // The newest: one in an earlier mode may still be going.
    let display = RUNNING
        .lock()
        .iter()
        .rev()
        .filter(|((_, number), _)| *number == 0)
        .find_map(|(_, d)| d.upgrade());
    if let Some(display) = display {
        mirror(display.id(), on);
    }
}

/// Every display of the Mac's own mirrors `id` (or stops mirroring it). Only for as
/// long as this process runs: macOS undoes it should oriel crash.
fn mirror(id: CGDirectDisplayID, on: bool) {
    let mut ids = [0; 32];
    let mut count = 0;
    // SAFETY: room for as many as it is told.
    if unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) }
        != CGError::Success
    {
        return;
    }
    let others: Vec<_> = ids[..count as usize]
        .iter()
        .copied()
        .filter(|&d| d != id && (on || CGDisplayMirrorsDisplay(d) == id))
        // Those a session streams besides show their own picture.
        .filter(|&d| CGDisplayVendorNumber(d) != mac::VIRTUAL_VENDOR)
        .collect();
    if others.is_empty() {
        return;
    }
    // SAFETY: the configuration is completed (or cancelled) before it goes.
    unsafe {
        let mut config = ptr::null_mut();
        if CGBeginDisplayConfiguration(&mut config) != CGError::Success {
            tracing::warn!("cannot change the display arrangement");
            return;
        }
        for &other in &others {
            let master = if on { id } else { kCGNullDirectDisplay };
            if CGConfigureDisplayMirrorOfDisplay(config, other, master) != CGError::Success {
                tracing::warn!(other, "cannot mirror a display");
                CGCancelDisplayConfiguration(config);
                return;
            }
        }
        let result = CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly);
        if result == CGError::Success {
            tracing::info!(
                id,
                ?others,
                on,
                "the Mac's displays mirror the extra display"
            );
        } else {
            tracing::warn!(
                code = result.0,
                on,
                "macOS refused to mirror the extra display"
            );
        }
    }
}

/// A display's mode, set for a session.
struct Mode {
    display: CGDirectDisplayID,
    mode: CFRetained<CGDisplayMode>,
    keep: std::sync::atomic::AtomicBool,
}

// SAFETY: display modes are immutable, and reference counted atomically.
unsafe impl Send for Mode {}

/// Switch to the mode closest to `size` pixels, until dropped (or the
/// process ends).
pub fn set_mode(index: Option<u32>, size: (u32, u32)) -> Result<super::ModeGuard> {
    let display = mac::display(index)?;
    let current = CGDisplayCopyDisplayMode(display).context("the display has no mode")?;
    let modes = mac::modes(display);
    let sizes: Vec<_> = modes.iter().map(|m| mac::pixels(m)).collect();
    let size = super::closest_mode(&sizes, size).context("the display has no other modes")?;
    // Leave a display that has this size already alone.
    if mac::pixels(&current) == size {
        return Ok(Box::new(Mode {
            display,
            mode: current,
            keep: false.into(),
        }));
    }
    let density =
        |m: &CGDisplayMode| mac::pixels(m).0 as f64 / CGDisplayMode::width(Some(m)).max(1) as f64;
    // Of the modes with this many pixels, the one that draws things at the
    // size they have now, and then the fastest.
    let mode = modes
        .into_iter()
        .filter(|m| mac::pixels(m) == size)
        .min_by(|a, b| {
            let off = |m: &CGDisplayMode| (density(m) - density(&current)).abs();
            let hz = |m: &CGDisplayMode| CGDisplayMode::refresh_rate(Some(m));
            off(a).total_cmp(&off(b)).then(hz(b).total_cmp(&hz(a)))
        })
        .context("no such mode")?;
    let guard = Mode {
        display,
        mode,
        keep: false.into(),
    };
    guard.set()?;
    Ok(Box::new(guard))
}

impl Mode {
    fn set(&self) -> Result<()> {
        // SAFETY: a mode of this display.
        let result = unsafe { CGDisplaySetDisplayMode(self.display, Some(&self.mode), None) };
        if result != CGError::Success {
            bail!("macOS refused the display mode ({})", result.0);
        }
        Ok(())
    }
}

impl super::DisplayMode for Mode {
    fn size(&self) -> (u32, u32) {
        mac::pixels(&self.mode)
    }

    fn reapply(&self) -> bool {
        let current = CGDisplayCopyDisplayMode(self.display).map(|m| mac::pixels(&m));
        current.is_some_and(|size| size != self.size()) && self.set().is_ok()
    }

    fn keep(&self) {
        self.keep.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        if !self.keep.load(std::sync::atomic::Ordering::Relaxed) {
            // The mode was only set for this process, so the user's own is
            // what macOS has stored.
            CGRestorePermanentDisplayConfiguration();
        }
    }
}
