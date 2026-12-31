//! Virtual monitors through the SudoVDA indirect display driver
//! (https://github.com/SudoMaker/SudoVDA, as used by Apollo). The driver
//! is driven by IOCTLs on its device interface; it removes every virtual
//! monitor when it has not been pinged for its watchdog timeout (3 s by
//! default), so a thread pings it while monitors exist.

use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use oriel_proto::VirtualMode;
use parking_lot::Mutex;
use windows::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
                SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
                SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
                SetupDiGetDeviceInterfaceDetailW,
            },
            Display::{
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
                DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
                DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
                DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
                QueryDisplayConfig,
            },
        },
        Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, LUID},
        Graphics::Gdi::{
            CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
            DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
            EnumDisplaySettingsW,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::IO::DeviceIoControl,
    },
    core::{GUID, PCWSTR},
};

// CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_ANY_ACCESS)
const IOCTL_ADD: u32 = 0x22_2000;
const IOCTL_REMOVE: u32 = 0x22_2004;
const IOCTL_GET_WATCHDOG: u32 = 0x22_200C;
const IOCTL_PING: u32 = 0x22_2220;
const IOCTL_GET_PROTOCOL_VERSION: u32 = 0x22_23FC;

/// {e5bcc234-1e0c-418a-a0d4-ef8b7501414d}
const INTERFACE: GUID = GUID::from_u128(0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d);
/// The monitors oriel adds, by number; fixed ids let Windows remember where
/// the user placed them.
fn monitor_id(number: u32) -> GUID {
    GUID::from_u128(0x6f72_6965_6c00_4dee_8a3e_9b2c_11d0_e5a1 + number as u128)
}

#[repr(C)]
struct AddParams {
    width: u32,
    height: u32,
    /// Hz below 1000, else millihertz.
    refresh_rate: u32,
    monitor: GUID,
    device_name: [u8; 14],
    serial: [u8; 14],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct AddOut {
    adapter: LUID,
    target_id: u32,
}

#[repr(C)]
#[derive(Default)]
struct WatchdogOut {
    timeout: u32,
    countdown: u32,
}

#[repr(C)]
#[derive(Default, Debug)]
struct ProtocolVersion {
    major: u8,
    minor: u8,
    incremental: u8,
    test_build: u8,
}

const _: () = assert!(size_of::<AddParams>() == 56 && size_of::<AddOut>() == 12);

struct Driver(HANDLE);

// The handle is only used for synchronous IOCTLs.
unsafe impl Send for Driver {}
unsafe impl Sync for Driver {}

impl Drop for Driver {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl Driver {
    fn ioctl<I, O>(&self, code: u32, input: Option<&I>, output: Option<&mut O>) -> Result<()> {
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                self.0,
                code,
                input.map(|i| i as *const I as *const _),
                input.map_or(0, |_| size_of::<I>() as u32),
                output.map(|o| o as *mut O as *mut _),
                if size_of::<O>() > 0 {
                    size_of::<O>() as u32
                } else {
                    0
                },
                Some(&mut returned),
                None,
            )?;
        }
        Ok(())
    }

    fn ping(&self) -> Result<()> {
        self.ioctl::<(), ()>(IOCTL_PING, None, None)
    }
}

static DRIVER: Mutex<Option<Weak<Driver>>> = Mutex::new(None);

/// The driver, opened on first use (with its watchdog ping thread).
fn driver() -> Result<Arc<Driver>> {
    let mut current = DRIVER.lock();
    if let Some(d) = current.as_ref().and_then(Weak::upgrade) {
        return Ok(d);
    }
    let driver = Arc::new(Driver(open_device()?));
    let mut version = ProtocolVersion::default();
    driver
        .ioctl::<(), _>(IOCTL_GET_PROTOCOL_VERSION, None, Some(&mut version))
        .context("query the SudoVDA protocol version")?;
    // Written against protocol 0.2; minor versions only add IOCTLs.
    if version.major != 0 || version.minor < 2 {
        bail!("unsupported SudoVDA driver protocol {version:?}");
    }
    let mut watchdog = WatchdogOut::default();
    driver.ioctl::<(), _>(IOCTL_GET_WATCHDOG, None, Some(&mut watchdog))?;
    if watchdog.timeout > 0 {
        let interval = Duration::from_millis(watchdog.timeout as u64 * 1000 / 3);
        let weak = Arc::downgrade(&driver);
        std::thread::Builder::new()
            .name("oriel-sudovda".into())
            .spawn(move || {
                while let Some(d) = weak.upgrade() {
                    if let Err(e) = d.ping() {
                        tracing::warn!("SudoVDA ping failed: {e:#}");
                    }
                    drop(d);
                    std::thread::sleep(interval);
                }
            })?;
    }
    *current = Some(Arc::downgrade(&driver));
    Ok(driver)
}

fn open_device() -> Result<HANDLE> {
    unsafe {
        let set = SetupDiGetClassDevsW(
            Some(&INTERFACE),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .context("the SudoVDA driver is not installed")?;
        let mut found = None;
        for i in 0.. {
            let mut data = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, None, &INTERFACE, i, &mut data).is_err() {
                break;
            }
            let mut size = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(set, &data, None, 0, Some(&mut size), None);
            // u32 storage keeps the detail struct aligned.
            let mut buf = vec![0u32; (size as usize).div_ceil(4).max(2)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &data, Some(detail), size, None, None).is_err()
            {
                continue;
            }
            let path = PCWSTR((*detail).DevicePath.as_ptr());
            if let Ok(h) = CreateFileW(
                path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            ) {
                found = Some(h);
                break;
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        found.context("the SudoVDA driver is not installed (no device)")
    }
}

/// Whether the driver is installed and usable.
pub fn available() -> bool {
    driver().is_ok()
}

/// A session streams the first virtual monitor already.
pub fn in_use() -> bool {
    state(0).monitor().is_some()
}

/// A virtual monitor; removed when dropped.
pub struct VirtualMonitor {
    driver: Arc<Driver>,
    number: u32,
    /// The mode it is in. Not public: claims change it in place.
    mode: Mutex<VirtualMode>,
    /// None when adding it again failed; `acquire` then retries.
    attached: Mutex<Option<Attached>>,
    generation: AtomicU32,
}

/// The monitor as Windows knows it; changes when it is added again.
#[derive(Clone, Copy)]
struct Attached {
    out: AddOut,
    /// GDI name, e.g. `\\.\DISPLAY5`.
    device_name: [u16; 32],
}

impl VirtualMonitor {
    pub fn device_name(&self) -> Option<[u16; 32]> {
        self.attached.lock().map(|a| a.device_name)
    }

    /// Changes whenever the monitor is removed and added again, which ends
    /// captures of it (Windows Graphics Capture does not say so).
    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    /// Put the monitor in `mode`. Windows only accepts the driver's own
    /// modes (16:9) and those derived from the mode the monitor was added
    /// with, so for any other the monitor is added again.
    fn resize(&self, mode: VirtualMode) -> Result<()> {
        let mut attached = self.attached.lock();
        if let Some(a) = *attached {
            if apply_mode(&a.device_name, mode) {
                *self.mode.lock() = mode;
                apply_scale(&a.out);
                return Ok(());
            }
            tracing::info!(?mode, "adding the virtual monitor again for this mode");
        }
        self.generation.fetch_add(1, Ordering::Release);
        let old = attached.take();
        // Already gone when adding it failed before.
        if let Err(e) = remove(&self.driver, self.number) {
            tracing::debug!("{e:#}");
        }
        // Windows detaches it a moment later; until then the new one could
        // be mistaken for it.
        if let Some(old) = old {
            for _ in 0..40 {
                if gdi_name(&old.out).is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        *attached = Some(add(&self.driver, mode, self.number)?);
        *self.mode.lock() = mode;
        Ok(())
    }
}

fn remove(driver: &Driver, number: u32) -> Result<()> {
    driver
        .ioctl::<_, ()>(IOCTL_REMOVE, Some(&monitor_id(number)), None)
        .context("remove the virtual monitor")
}

impl Drop for VirtualMonitor {
    fn drop(&mut self) {
        if let Err(e) = remove(&self.driver, self.number) {
            tracing::warn!("{e:#}");
        } else {
            tracing::info!("removed the virtual monitor");
        }
    }
}

/// A virtual monitor and the modes sessions asked it for. The host has one
/// of each number: 0 for sessions that stream one display, the others for
/// those that stream more.
struct State {
    monitor: Option<Weak<VirtualMonitor>>,
    /// Oldest first; the newest one is in force. A session that streams
    /// the monitor as another one made it has none.
    claims: Vec<(u64, VirtualMode)>,
    next_claim: u64,
}

static STATES: [Mutex<State>; oriel_proto::MAX_SURFACES as usize] = [const {
    Mutex::new(State {
        monitor: None,
        claims: Vec::new(),
        next_claim: 0,
    })
}; _];

fn state(number: u32) -> parking_lot::MutexGuard<'static, State> {
    STATES[number as usize % STATES.len()].lock()
}

impl State {
    fn monitor(&self) -> Option<Arc<VirtualMonitor>> {
        self.monitor.as_ref().and_then(Weak::upgrade)
    }

    /// Put the monitor (if there is one) in the newest claim's mode. The
    /// sessions capturing it lose their capture and reopen at the new size.
    fn apply(&self) {
        let (Some(monitor), Some(&(_, mode))) = (self.monitor(), self.claims.last()) else {
            return;
        };
        if *monitor.mode.lock() != mode {
            tracing::info!(?mode, "resizing the virtual monitor");
            if let Err(e) = monitor.resize(mode) {
                tracing::warn!(?mode, "cannot resize the virtual monitor: {e:#}");
            }
        }
    }
}

/// A session's wish for the virtual monitor's mode. The newest one is in
/// force; dropping it hands the monitor back to the one before, like a
/// physical display's mode claims.
pub struct Claim {
    number: u32,
    id: u64,
}

impl Claim {
    /// Ask for another mode; this claim becomes the newest.
    pub fn set(&mut self, mode: VirtualMode) {
        let mut state = state(self.number);
        state.claims.retain(|(id, _)| *id != self.id);
        state.claims.push((self.id, mode));
        state.apply();
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut state = state(self.number);
        let newest = state.claims.last().is_some_and(|(id, _)| *id == self.id);
        state.claims.retain(|(id, _)| *id != self.id);
        if newest {
            state.apply();
        }
    }
}

/// Claim the virtual monitor's mode. Without `resize` only a session that
/// will create the monitor claims it; one that finds it in use streams it
/// as it is (`None`).
pub fn claim(mode: VirtualMode, number: u32, resize: bool) -> Option<Claim> {
    let mut state = state(number);
    if !resize && state.monitor().is_some() {
        return None;
    }
    let id = state.next_claim;
    state.next_claim += 1;
    state.claims.push((id, mode));
    state.apply();
    Some(Claim { number, id })
}

/// The host's virtual monitor, created if there is none: in the newest
/// claim's mode, or `mode` without one. Sessions share it (another client
/// may be streaming it already), and an existing monitor keeps its mode:
/// only claims resize it, never a capturer that reopens.
pub fn acquire(mode: VirtualMode, number: u32) -> Result<Arc<VirtualMonitor>> {
    let mut state = state(number);
    if let Some(m) = state.monitor() {
        if m.device_name().is_none() {
            m.resize(state.claims.last().map_or(mode, |&(_, m)| m))?;
        }
        let actual = *m.mode.lock();
        if actual != mode {
            tracing::info!(
                ?mode,
                ?actual,
                "another client sized the virtual monitor; capturing it as it is"
            );
        }
        return Ok(m);
    }
    let mode = state.claims.last().map_or(mode, |&(_, m)| m);
    let driver = driver()?;
    let attached = add(&driver, mode, number)?;
    let monitor = Arc::new(VirtualMonitor {
        driver,
        number,
        mode: Mutex::new(mode),
        attached: Mutex::new(Some(attached)),
        generation: AtomicU32::new(0),
    });
    state.monitor = Some(Arc::downgrade(&monitor));
    Ok(monitor)
}

/// Add the monitor and wait for Windows to attach it.
fn add(driver: &Driver, mode: VirtualMode, number: u32) -> Result<Attached> {
    let mut params = AddParams {
        width: mode.width,
        height: mode.height,
        refresh_rate: mode.refresh_hz,
        monitor: monitor_id(number),
        device_name: [0; 14],
        serial: [0; 14],
    };
    params.device_name[..5].copy_from_slice(b"oriel");
    params.serial[..5].copy_from_slice(b"oriel");
    if number > 0 {
        let digit = b'1' + number as u8;
        params.device_name[5..7].copy_from_slice(&[b' ', digit]);
        params.serial[5] = digit;
    }
    let mut out = AddOut::default();
    driver
        .ioctl(IOCTL_ADD, Some(&params), Some(&mut out))
        .context("add a virtual monitor")?;
    // Windows takes a moment to attach the new monitor.
    let mut device_name = None;
    for delay in [20, 40, 80, 160, 320, 640, 1000] {
        std::thread::sleep(Duration::from_millis(delay));
        device_name = gdi_name(&out);
        if device_name.is_some() {
            break;
        }
    }
    let device_name = device_name.context("the virtual monitor did not appear")?;
    apply_mode(&device_name, mode);
    apply_scale(&out);
    tracing::info!(
        ?mode,
        name = %String::from_utf16_lossy(&device_name).trim_end_matches('\0'),
        "created a virtual monitor"
    );
    Ok(Attached { out, device_name })
}

/// The scale clients asked for; `None` until one did.
static SCALE: Mutex<Option<Option<u32>>> = Mutex::new(None);

/// Set the virtual monitors' scale, now and when they are added.
pub fn set_scale(percent: Option<u32>) {
    *SCALE.lock() = Some(percent);
    for state in &STATES {
        // Holding the state: nothing adds the monitor meanwhile.
        let state = state.lock();
        let attached = state.monitor().and_then(|m| *m.attached.lock());
        if let Some(a) = attached {
            apply_scale(&a.out);
        }
    }
}

/// The scales Windows offers, in per cent.
const SCALES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// What the display settings use, undocumented: steps in [`SCALES`] from
/// the one Windows recommends for the monitor.
#[repr(C)]
#[derive(Default)]
struct GetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min: i32,
    current: i32,
    max: i32,
}

#[repr(C)]
#[derive(Default)]
struct SetScale {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    steps: i32,
}

const _: () = assert!(size_of::<GetScale>() == 32 && size_of::<SetScale>() == 24);

/// The steps from the recommended scale to the one nearest `percent`, when
/// the lowest (100 %) is `min` steps from it.
fn scale_steps(percent: Option<u32>, min: i32, max: i32) -> i32 {
    let Some(percent) = percent else { return 0 };
    let nearest = SCALES
        .iter()
        .enumerate()
        .min_by_key(|(_, s)| s.abs_diff(percent))
        .map_or(0, |(i, _)| i as i32);
    (nearest + min).clamp(min, max.max(min))
}

fn apply_scale(out: &AddOut) {
    let Some(percent) = *SCALE.lock() else { return };
    let Some((adapter, id)) = source(out) else {
        return;
    };
    let header = |kind: i32, size: usize| DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(kind),
        size: size as u32,
        adapterId: adapter,
        id,
    };
    let mut now = GetScale {
        header: header(-3, size_of::<GetScale>()),
        ..Default::default()
    };
    // SAFETY: both structures start with a header that tells their size.
    unsafe {
        let error = DisplayConfigGetDeviceInfo(&mut now.header);
        if error != 0 {
            tracing::warn!(error, "cannot read the virtual monitor's scale");
            return;
        }
        let steps = scale_steps(percent, now.min, now.max);
        if steps == now.current {
            return;
        }
        let set = SetScale {
            header: header(-4, size_of::<SetScale>()),
            steps,
        };
        let error = DisplayConfigSetDeviceInfo(&set.header);
        if error != 0 {
            tracing::warn!(error, ?percent, "cannot set the virtual monitor's scale");
        } else {
            let scale = SCALES.get((steps - now.min) as usize);
            tracing::info!(?percent, ?scale, "set the virtual monitor's scale");
        }
    }
}

/// The GDI device name of the monitor the driver reported.
fn gdi_name(out: &AddOut) -> Option<[u16; 32]> {
    let (adapter, id) = source(out)?;
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    name.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
    name.header.adapterId = adapter;
    name.header.id = id;
    // SAFETY: the header tells the structure's size.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    Some(name.viewGdiDeviceName)
}

/// What Windows shows on that monitor: its adapter and id.
fn source(out: &AddOut) -> Option<(LUID, u32)> {
    unsafe {
        let (mut paths, mut modes) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes).is_err() {
            return None;
        }
        let mut path_info = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
        let mut mode_info = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_info.as_mut_ptr(),
            &mut modes,
            mode_info.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return None;
        }
        let path = path_info[..paths as usize].iter().find(|p| {
            p.targetInfo.id == out.target_id
                && p.targetInfo.adapterId.LowPart == out.adapter.LowPart
                && p.targetInfo.adapterId.HighPart == out.adapter.HighPart
        })?;
        Some((path.sourceInfo.adapterId, path.sourceInfo.id))
    }
}

/// Make sure the monitor runs in `mode` (the driver prefers it, but Windows
/// may restore a remembered one). Whether it is in that mode afterwards.
fn apply_mode(device: &[u16; 32], mode: VirtualMode) -> bool {
    unsafe {
        let mut current = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let _ = EnumDisplaySettingsW(PCWSTR(device.as_ptr()), ENUM_CURRENT_SETTINGS, &mut current);
        if (
            current.dmPelsWidth,
            current.dmPelsHeight,
            current.dmDisplayFrequency,
        ) == (mode.width, mode.height, mode.refresh_hz)
        {
            return true;
        }
        let wanted = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY,
            dmPelsWidth: mode.width,
            dmPelsHeight: mode.height,
            dmDisplayFrequency: mode.refresh_hz,
            ..Default::default()
        };
        let result = ChangeDisplaySettingsExW(
            PCWSTR(device.as_ptr()),
            Some(&wanted),
            None,
            CDS_TYPE(0),
            None,
        );
        if result != DISP_CHANGE_SUCCESSFUL {
            tracing::warn!(?mode, ?result, "cannot set the virtual monitor's mode");
        }
        result == DISP_CHANGE_SUCCESSFUL
    }
}

#[cfg(test)]
mod tests {
    use super::scale_steps;

    #[test]
    fn scales_count_from_the_recommended_one() {
        // 150 % is recommended (two steps up from 100 %), up to 225 %.
        assert_eq!(scale_steps(None, -2, 3), 0);
        assert_eq!(scale_steps(Some(150), -2, 3), 0);
        assert_eq!(scale_steps(Some(100), -2, 3), -2);
        assert_eq!(scale_steps(Some(200), -2, 3), 2);
        assert_eq!(scale_steps(Some(167), -2, 3), 1);
        assert_eq!(scale_steps(Some(400), -2, 3), 3);
        // Too small for more than 100 %.
        assert_eq!(scale_steps(Some(200), 0, 0), 0);
    }
}
