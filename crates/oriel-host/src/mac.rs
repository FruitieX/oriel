//! macOS: permissions, keeping the displays on, and what displays there are.

use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGRect,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyAllDisplayModes, CGDisplayCopyDisplayMode,
    CGDisplayIsAsleep, CGDisplayIsBuiltin, CGDisplayMode, CGDisplayVendorNumber, CGError,
    CGGetActiveDisplayList, CGMainDisplayID, CGPreflightPostEventAccess, CGRequestPostEventAccess,
    kCGDisplayShowDuplicateLowResolutionModes,
};
use oriel_proto::DisplayInfo;
use parking_lot::Mutex;

/// Connect to the window server: ScreenCaptureKit aborts a process without
/// windows that has not.
pub fn init_process() {
    CGMainDisplayID();
}

/// What macOS only lets an app do once the user allowed it in System Settings.
/// Without these, sharing starts but shows or does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Screen,
    Control,
}

impl Permission {
    /// Its name in System Settings.
    pub fn name(self) -> &'static str {
        match self {
            Self::Screen => "Screen & System Audio Recording",
            Self::Control => "Accessibility",
        }
    }

    pub fn purpose(self) -> &'static str {
        match self {
            Self::Screen => "to show the screen",
            Self::Control => "to use the mouse and keyboard",
        }
    }

    /// Opens its list in System Settings.
    pub fn settings_url(self) -> &'static str {
        match self {
            Self::Screen => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Self::Control => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
        }
    }
}

/// The permissions this process does not have.
pub fn missing_permissions() -> Vec<Permission> {
    let mut missing = Vec::new();
    if !oriel_sck::permitted() {
        missing.push(Permission::Screen);
    }
    if !CGPreflightPostEventAccess() {
        missing.push(Permission::Control);
    }
    missing
}

/// Ask for the missing permissions. macOS shows each prompt once; after that
/// this only lists the app in System Settings.
pub fn request_permissions() {
    for permission in missing_permissions() {
        tracing::warn!(
            "macOS does not let oriel be used remotely yet: allow it under System Settings → \
             Privacy & Security → {} ({}), then start it again",
            permission.name(),
            permission.purpose()
        );
        match permission {
            Permission::Screen => oriel_sck::request_permission(),
            Permission::Control => CGRequestPostEventAccess(),
        };
    }
}

/// What to tell a client whose session will not fully work.
pub fn missing_permissions_notice() -> Option<String> {
    let missing: Vec<String> = missing_permissions()
        .iter()
        .map(|p| format!("{} ({})", p.name(), p.purpose()))
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "This Mac does not let oriel be used remotely yet. On the Mac, allow oriel under \
             System Settings → Privacy & Security → {}, then start it again",
            missing.join(" and ")
        )
    })
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: &CFString,
        level: u32,
        name: &CFString,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionDeclareUserActivity(name: &CFString, kind: u32, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// Keeps the displays on, and the Mac awake, while it lives.
pub struct KeepAwake {
    assertions: Vec<u32>,
    stop: Arc<AtomicBool>,
}

/// Switch the displays on, as a key press would.
pub fn wake_displays() {
    const ACTIVE_LOCAL: u32 = 0;
    let name = CFString::from_static_str("oriel: remote session");
    let mut activity = 0;
    // SAFETY: a plain call with valid arguments. The activity runs out by
    // itself.
    unsafe { IOPMAssertionDeclareUserActivity(&name, ACTIVE_LOCAL, &mut activity) };
}

/// Switch the displays on, and keep them on: macOS draws nothing while they
/// sleep. Also keep the Mac from sleeping when its lid is closed, which
/// would drop the session: macOS honours that only on power, so on battery
/// a closed Mac still sleeps (in a bag, say).
pub fn keep_awake() -> KeepAwake {
    const LEVEL_ON: u32 = 255;
    wake_displays();
    let name = CFString::from_static_str("oriel: remote session");
    let ids = ["PreventUserIdleDisplaySleep", "PreventSystemSleep"]
        .into_iter()
        .filter_map(|kind| {
            let kind = CFString::from_str(kind);
            let mut id = 0;
            // SAFETY: a plain call with valid arguments.
            let held = unsafe { IOPMAssertionCreateWithName(&kind, LEVEL_ON, &name, &mut id) == 0 };
            if !held {
                tracing::warn!(%kind, "macOS did not take a power assertion");
            }
            held.then_some(id)
        })
        .collect();
    // With the lid closed macOS still switches every display off now and
    // then ("DarkWake"), the extra one too, and stays so until there is user
    // activity: declare some when that happens.
    let stop = Arc::new(AtomicBool::new(false));
    let watch = stop.clone();
    let _ = std::thread::Builder::new()
        .name("oriel-keep-awake".into())
        .spawn(move || {
            let mut woken: Option<Instant> = None;
            while !watch.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                let dark = displays().into_iter().all(|id| CGDisplayIsAsleep(id));
                if dark && woken.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    tracing::info!("the displays are off; waking them");
                    wake_displays();
                    woken = Some(Instant::now());
                }
            }
        });
    KeepAwake {
        assertions: ids,
        stop,
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for &id in &self.assertions {
            // SAFETY: created in `keep_awake`.
            unsafe { IOPMAssertionRelease(id) };
        }
    }
}

/// The displays in use, the main one first. Not the built-in one while the
/// lid is closed: macOS may still list it (and draw to it) for a moment
/// after waking, then switches it off again for want of an external display.
pub fn displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0; 32];
    let mut count = 0;
    // SAFETY: room for as many as it is told.
    let result = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if result != CGError::Success {
        return Vec::new();
    }
    let lid_closed = lid_closed();
    ids[..count as usize]
        .iter()
        .copied()
        .filter(|&id| !(lid_closed && CGDisplayIsBuiltin(id)))
        .collect()
}

/// Whether the lid of this Mac is closed (false for one without a lid).
/// Looked up at most four times a second: mouse moves ask too.
pub fn lid_closed() -> bool {
    static CACHED: parking_lot::Mutex<Option<(Instant, bool)>> = parking_lot::Mutex::new(None);
    let mut cached = CACHED.lock();
    match *cached {
        Some((at, closed)) if at.elapsed() < Duration::from_millis(250) => closed,
        _ => {
            let closed = read_lid_closed();
            *cached = Some((Instant::now(), closed));
            closed
        }
    }
}

fn read_lid_closed() -> bool {
    let key = CFString::from_static_str("AppleClamshellState");
    // SAFETY: the service is released again, and the property is a
    // retained CF object or null.
    unsafe {
        let service =
            IOServiceGetMatchingService(0, IOServiceMatching(c"IOPMrootDomain".as_ptr().cast()));
        if service == 0 {
            return false;
        }
        let value = IORegistryEntryCreateCFProperty(service, &key, ptr::null(), 0);
        IOObjectRelease(service);
        let Some(value) = NonNull::new(value) else {
            return false;
        };
        let value = CFRetained::<CFType>::from_raw(value);
        value.downcast_ref::<CFBoolean>().is_some_and(|b| b.value())
    }
}

/// The virtual displays there are, with the pixels they were made with.
pub static VIRTUAL_SIZES: Mutex<Vec<(CGDirectDisplayID, (u32, u32))>> = Mutex::new(Vec::new());

/// What macOS makes of the displays in use, for the log.
pub fn describe_displays() -> String {
    displays()
        .into_iter()
        .map(|id| {
            let b = CGDisplayBounds(id);
            format!(
                "{id}: {}×{} at {},{}, mode {:?}",
                b.size.width,
                b.size.height,
                b.origin.x,
                b.origin.y,
                CGDisplayCopyDisplayMode(id).map(|m| pixels(&m)),
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The vendor oriel's virtual displays say they are from.
pub const VIRTUAL_VENDOR: u32 = 0x6f72;

/// The displays in the order clients know them by: oriel's virtual ones
/// last, so that one that appears does not renumber the others.
fn numbered() -> Vec<CGDirectDisplayID> {
    let mut ids = displays();
    ids.sort_by_key(|id| CGDisplayVendorNumber(*id) == VIRTUAL_VENDOR);
    ids
}

/// Where the displays are on the desktop, in points.
pub fn bounds() -> Vec<CGRect> {
    displays()
        .into_iter()
        .map(|id| CGDisplayBounds(id))
        .collect()
}

/// The display a client chose by its [`DisplayInfo::id`] (`None`: the main
/// one).
pub fn display(index: Option<u32>) -> Result<CGDirectDisplayID> {
    match index {
        Some(i) => numbered().get(i as usize).copied(),
        None => displays().first().copied(),
    }
    .with_context(|| match index {
        Some(i) => format!("no display {i}"),
        None => "no displays".into(),
    })
}

/// Where a display is on the desktop, in points, and its size in pixels.
pub fn layout(id: CGDirectDisplayID) -> Result<(CGRect, (u32, u32))> {
    let size = match CGDisplayCopyDisplayMode(id) {
        Some(mode) => pixels(&mode),
        // Some Macs (virtual ones at least) have none for a virtual display.
        None if displays().contains(&id) => VIRTUAL_SIZES
            .lock()
            .iter()
            .find(|(display, _)| *display == id)
            .map(|(_, size)| *size)
            .context("the display has no mode")?,
        None => bail!("the display is gone"),
    };
    if size.0 == 0 || size.1 == 0 {
        bail!("the display has no size");
    }
    Ok((CGDisplayBounds(id), size))
}

pub fn pixels(mode: &CGDisplayMode) -> (u32, u32) {
    (
        CGDisplayMode::pixel_width(Some(mode)) as u32,
        CGDisplayMode::pixel_height(Some(mode)) as u32,
    )
}

/// Every mode the display can be set to, including those at low density.
pub fn modes(id: CGDirectDisplayID) -> Vec<CFRetained<CGDisplayMode>> {
    // SAFETY: the option is a boolean, and the array holds display modes.
    unsafe {
        let options = CFDictionary::<CFString, CFType>::from_slices(
            &[kCGDisplayShowDuplicateLowResolutionModes],
            &[CFBoolean::new(true).as_ref()],
        );
        let Some(modes) = CGDisplayCopyAllDisplayModes(id, Some(options.as_opaque())) else {
            return Vec::new();
        };
        let modes = CFRetained::cast_unchecked::<CFArray<CGDisplayMode>>(modes);
        modes
            .iter()
            .filter(|m| CGDisplayMode::is_usable_for_desktop_gui(Some(m)))
            .collect()
    }
}

pub fn list_displays() -> Vec<DisplayInfo> {
    let mut list = Vec::new();
    for (i, id) in numbered().into_iter().enumerate() {
        let Ok((_, (width, height))) = layout(id) else {
            continue;
        };
        let refresh = CGDisplayCopyDisplayMode(id)
            .map(|m| CGDisplayMode::refresh_rate(Some(&m)).round() as u32)
            .filter(|&hz| hz > 0);
        let mut sizes: Vec<_> = modes(id).iter().map(|m| pixels(m)).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        sizes.dedup();
        list.push(DisplayInfo {
            id: i as u32,
            name: if CGDisplayIsBuiltin(id) {
                "Built-in display".into()
            } else {
                format!("Display {}", i + 1)
            },
            width,
            height,
            // Built-in displays report none.
            refresh_hz: refresh.unwrap_or(60),
            primary: id == CGMainDisplayID(),
            modes: sizes,
        });
    }
    list
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn LMGetKbdType() -> u8;
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
}

/// Whether macOS takes injected keys as coming from an ISO keyboard.
pub fn iso_keyboard() -> bool {
    const ISO: u32 = u32::from_be_bytes(*b"ISO ");
    // SAFETY: plain queries of the current keyboard type.
    unsafe { KBGetLayoutType(LMGetKbdType() as i16) == ISO }
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const std::ffi::c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: &CFString,
        allocator: *const c_void,
        options: u32,
    ) -> *mut CFType;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOHIDGetModifierLockState(connection: u32, selector: i32, state: *mut bool) -> i32;
    fn IOHIDSetModifierLockState(connection: u32, selector: i32, state: bool) -> i32;
    static mach_task_self_: u32;
}

/// Press Caps Lock. An injected key event alone does not switch it.
pub fn toggle_caps_lock() -> Result<()> {
    const CAPS_LOCK: i32 = 1;
    const PARAM_CONNECT: u32 = 1;
    // SAFETY: the service and connection are released again.
    unsafe {
        let service =
            IOServiceGetMatchingService(0, IOServiceMatching(c"IOHIDSystem".as_ptr().cast()));
        if service == 0 {
            bail!("no IOHIDSystem");
        }
        let mut connection = 0;
        let opened = IOServiceOpen(service, mach_task_self_, PARAM_CONNECT, &mut connection);
        IOObjectRelease(service);
        if opened != 0 {
            bail!("cannot open IOHIDSystem ({opened:#x})");
        }
        let mut on = false;
        let mut result = IOHIDGetModifierLockState(connection, CAPS_LOCK, &mut on);
        if result == 0 {
            result = IOHIDSetModifierLockState(connection, CAPS_LOCK, !on);
        }
        IOServiceClose(connection);
        if result != 0 {
            bail!("cannot switch Caps Lock ({result:#x})");
        }
    }
    Ok(())
}
