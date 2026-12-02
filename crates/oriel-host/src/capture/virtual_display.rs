//! A virtual display on macOS, so that a client can be an extra one. The
//! only way without a driver is CoreGraphics' undocumented
//! `CGVirtualDisplay` (which other remote desktops and Chromium's tests
//! use). It may change or go: everything is looked up at run time, and
//! without it this host offers no virtual displays.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::{
    Encode, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject},
    sel,
};
use objc2_core_foundation::CGSize;
use objc2_core_graphics::CGDisplayCopyDisplayMode;
use objc2_foundation::{NSArray, NSString};
use oriel_proto::VirtualMode;

use crate::mac;

/// From this many pixels on the display is a Retina one (two pixels per
/// point), or everything on it would be tiny.
const RETINA_PIXELS: u32 = 2880 * 1620;

fn class(name: &std::ffi::CStr) -> Result<&'static AnyClass> {
    AnyClass::get(name).with_context(|| format!("macOS has no {name:?}"))
}

pub fn available() -> bool {
    [
        c"CGVirtualDisplay",
        c"CGVirtualDisplayDescriptor",
        c"CGVirtualDisplayMode",
        c"CGVirtualDisplaySettings",
    ]
    .into_iter()
    .all(|name| AnyClass::get(name).is_some())
}

/// The display goes when this is dropped.
pub struct VirtualDisplay {
    _display: Retained<AnyObject>,
    id: u32,
}

// SAFETY: only held, and released, which any thread may do.
unsafe impl Send for VirtualDisplay {}
unsafe impl Sync for VirtualDisplay {}

impl VirtualDisplay {
    /// `number` tells the displays of one session apart.
    pub fn new(mode: VirtualMode, number: u32) -> Result<Self> {
        let (w, h) = (mode.width, mode.height);
        let retina = w * h >= RETINA_PIXELS;
        let density = if retina { 2 } else { 1 };
        // SAFETY: the selectors are those of the classes looked up, with the
        // argument types they have (debug builds check them).
        unsafe {
            let descriptor: Retained<AnyObject> =
                msg_send![class(c"CGVirtualDisplayDescriptor")?, new];
            let name = match number {
                0 => "oriel".to_string(),
                n => format!("oriel {}", n + 1),
            };
            let name = NSString::from_str(&name);
            let _: () = msg_send![&*descriptor, setName: &*name];
            let _: () = msg_send![&*descriptor, setMaxPixelsWide: w];
            let _: () = msg_send![&*descriptor, setMaxPixelsHigh: h];
            // About 110 points per inch, as macOS likes it.
            let millimetres = |pixels: u32| (pixels / density) as f64 / 110.0 * 25.4;
            let size = CGSize {
                width: millimetres(w),
                height: millimetres(h),
            };
            let _: () = msg_send![&*descriptor, setSizeInMillimeters: size];
            // Fixed, so macOS remembers where the user arranged it.
            let _: () = msg_send![&*descriptor, setVendorID: mac::VIRTUAL_VENDOR];
            let _: () = msg_send![&*descriptor, setProductID: 0x6965u32];
            let _: () = msg_send![&*descriptor, setSerialNum: 1 + number];
            let queue = DispatchQueue::new("org.fruitiex.oriel.display", DispatchQueueAttr::SERIAL);
            let queue = &*(&raw const *queue).cast::<AnyObject>();
            if msg_send![&*descriptor, respondsToSelector: sel!(setDispatchQueue:)] {
                let _: () = msg_send![&*descriptor, setDispatchQueue: queue];
            } else {
                let _: () = msg_send![&*descriptor, setQueue: queue];
            }

            let display: Allocated<AnyObject> = msg_send![class(c"CGVirtualDisplay")?, alloc];
            let display: Option<Retained<AnyObject>> =
                msg_send![display, initWithDescriptor: &*descriptor];
            let display = display.context("macOS created no virtual display")?;

            let settings: Retained<AnyObject> = msg_send![class(c"CGVirtualDisplaySettings")?, new];
            let _: () = msg_send![&*settings, setHiDPI: retina as u32];
            let modes = NSArray::from_retained_slice(&[display_mode(
                w / density,
                h / density,
                mode.refresh_hz.max(1) as f64,
            )?]);
            let _: () = msg_send![&*settings, setModes: &*modes];
            let applied: bool = msg_send![&*display, applySettings: &*settings];
            if !applied {
                bail!("macOS refused a virtual display of {w}×{h}");
            }
            let id: u32 = msg_send![&*display, displayID];
            mac::VIRTUAL_SIZES.lock().push((id, (w, h)));
            let display = Self {
                _display: display,
                id,
            };
            // It joins the desktop a moment later, if the displays are not
            // asleep (the lid is closed), and has a mode a moment after that:
            // or never, where `mac::layout` does without.
            mac::wake_displays();
            let started = Instant::now();
            let mut seen: Option<Instant> = None;
            while CGDisplayCopyDisplayMode(id).is_none() || mac::layout(id).is_err() {
                if mac::layout(id).is_ok()
                    && seen.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1)
                {
                    break;
                }
                if started.elapsed() > Duration::from_secs(5) {
                    bail!(
                        "the virtual display did not appear (displays: {})",
                        mac::describe_displays()
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            tracing::info!(?mode, id, retina, "created a virtual display");
            tracing::debug!("displays: {}", mac::describe_displays());
            Ok(display)
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        mac::VIRTUAL_SIZES.lock().retain(|(id, _)| *id != self.id);
    }
}

/// Width and height are `unsigned int`s on some versions of macOS and
/// `NSUInteger`s on others.
unsafe fn display_mode(w: u32, h: u32, hz: f64) -> Result<Retained<AnyObject>> {
    let class = class(c"CGVirtualDisplayMode")?;
    let init = sel!(initWithWidth:height:refreshRate:);
    let method = class
        .instance_method(init)
        .context("macOS makes display modes in another way")?;
    let wide = method
        .argument_type(2)
        .is_some_and(|t| t.to_string_lossy() == usize::ENCODING.to_string());
    let mode: Option<Retained<AnyObject>> = unsafe {
        let mode: Allocated<AnyObject> = msg_send![class, alloc];
        if wide {
            msg_send![mode, initWithWidth: w as usize, height: h as usize, refreshRate: hz]
        } else {
            msg_send![mode, initWithWidth: w, height: h, refreshRate: hz]
        }
    };
    mode.context("macOS refused the display mode")
}
