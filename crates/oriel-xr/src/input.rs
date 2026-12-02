//! Keyboards and mice, read from the kernel (`/dev/input`): a VR program
//! gets no input from a window system. While the viewer has the headset it
//! takes them for itself, so that they do not act on whatever is behind it.

use std::{
    collections::HashMap,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use evdev::{BusType, Device, EventSummary, KeyCode, RelativeAxisCode};
use oriel_proto::{InputEvent, KEYS_HELD_INTERVAL, MouseButton, keys};
use parking_lot::Mutex;

use crate::desk::{Command, Desk, Out};

/// How often to look for devices that were connected.
const SCAN_EVERY: Duration = Duration::from_secs(2);

/// What the input thread and the frame loop share.
pub struct Shared {
    pub desk: Mutex<Desk>,
    /// Takes what is for the host.
    pub session: Mutex<Option<oriel_client::session::Session>>,
    pub commands: crossbeam_channel::Sender<Command>,
    /// The viewer has the headset's input.
    pub focused: AtomicBool,
    pub devices: Mutex<Devices>,
    stop: AtomicBool,
}

/// What is connected, for the menu.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Devices {
    pub keyboards: Vec<String>,
    pub mice: Vec<String>,
    /// There are devices this user may not read.
    pub denied: bool,
}

impl Shared {
    pub fn new(commands: crossbeam_channel::Sender<Command>) -> Arc<Self> {
        Arc::new(Self {
            desk: Default::default(),
            session: Default::default(),
            commands,
            focused: AtomicBool::new(false),
            devices: Default::default(),
            stop: AtomicBool::new(false),
        })
    }

    /// Send on what came of an input.
    pub fn dispatch(&self, out: Vec<Out>) {
        if out.is_empty() {
            return;
        }
        let session = self.session.lock();
        for out in out {
            match out {
                Out::Host(event) => {
                    if let Some(s) = &*session {
                        s.input(event);
                    }
                }
                Out::Command(c) => {
                    let _ = self.commands.send(c);
                }
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Source {
    device: Device,
    keyboard: bool,
    mouse: bool,
    /// It reports fine wheel steps; the coarse ones then repeat them.
    fine_wheel: bool,
    grabbed: bool,
}

pub fn spawn(shared: Arc<Shared>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("oriel-vr-input".into())
        .spawn(move || run(&shared))
}

fn run(shared: &Shared) {
    let usages: HashMap<u16, u16> = (0..=keys::META_RIGHT)
        // Two usages share a key; the common one wins.
        .filter(|u| *u != keys::NON_US_HASH)
        .filter_map(|usage| keys::hid_to_evdev(usage).map(|code| (code, usage)))
        .collect();
    let mut sources: HashMap<PathBuf, Source> = HashMap::new();
    let mut scanned: Option<Instant> = None;
    let mut held_sent = Instant::now();
    let mut was_focused = false;
    while !shared.stop.load(Ordering::Relaxed) {
        if scanned.is_none_or(|t| t.elapsed() >= SCAN_EVERY) {
            scanned = Some(Instant::now());
            scan(&mut sources, shared);
        }
        let focused = shared.focused.load(Ordering::Relaxed);
        if was_focused && !focused {
            let out = shared.desk.lock().reset();
            shared.dispatch(out);
        }
        was_focused = focused;
        for (path, s) in &mut sources {
            if s.grabbed != focused {
                let result = if focused {
                    s.device.grab()
                } else {
                    s.device.ungrab()
                };
                // Someone else may have it; its events still come then, if
                // at all.
                if let Err(e) = result {
                    tracing::debug!(path = %path.display(), focused, "cannot take the device: {e}");
                }
                s.grabbed = focused;
            }
        }
        let paths: Vec<PathBuf> = sources.keys().cloned().collect();
        let mut polls: Vec<libc::pollfd> = paths
            .iter()
            .map(|p| libc::pollfd {
                fd: sources[p].device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: the descriptors are open, and the array has that length.
        unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as _, 50) };
        for (path, poll) in paths.iter().zip(&polls) {
            if poll.revents == 0 {
                continue;
            }
            let Some(source) = sources.get_mut(path) else {
                continue;
            };
            if let Err(e) = read(source, focused, &usages, shared) {
                tracing::info!(path = %path.display(), "input device gone: {e}");
                sources.remove(path);
                // Whatever was held on it.
                let out = shared.desk.lock().reset();
                shared.dispatch(out);
                publish(&sources, shared, None);
            }
        }
        // Hosts that repeat held keys stop when not told so.
        if held_sent.elapsed() >= KEYS_HELD_INTERVAL {
            held_sent = Instant::now();
            let usages = shared.desk.lock().keys_down();
            if !usages.is_empty() {
                shared.dispatch(vec![Out::Host(InputEvent::KeysHeld { usages })]);
            }
        }
    }
}

fn read(
    source: &mut Source,
    focused: bool,
    usages: &HashMap<u16, u16>,
    shared: &Shared,
) -> std::io::Result<()> {
    let fine = source.fine_wheel;
    let events = match source.device.fetch_events() {
        Ok(events) => events,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
        Err(e) => return Err(e),
    };
    let (mut dx, mut dy, mut wheel_x, mut wheel_y) = (0, 0, 0, 0);
    let mut out = Vec::new();
    let mut desk = shared.desk.lock();
    for event in events {
        if !focused {
            continue;
        }
        match event.destructure() {
            EventSummary::RelativeAxis(_, axis, value) => match axis {
                RelativeAxisCode::REL_X => dx += value,
                RelativeAxisCode::REL_Y => dy += value,
                RelativeAxisCode::REL_WHEEL_HI_RES => wheel_y += value,
                RelativeAxisCode::REL_HWHEEL_HI_RES => wheel_x += value,
                RelativeAxisCode::REL_WHEEL if !fine => wheel_y += value * 120,
                RelativeAxisCode::REL_HWHEEL if !fine => wheel_x += value * 120,
                _ => {}
            },
            // 2 is the kernel's repeat; hosts have their own.
            EventSummary::Key(_, key, value @ (0 | 1)) => {
                // Clicks are where the mouse was by then.
                if (dx, dy) != (0, 0) {
                    out.extend(desk.motion(dx, dy));
                    (dx, dy) = (0, 0);
                }
                let down = value == 1;
                if let Some(button) = mouse_button(key) {
                    out.extend(desk.button(button, down));
                } else if let Some(&usage) = usages.get(&key.code()) {
                    out.extend(desk.key(usage, down));
                }
            }
            _ => {}
        }
    }
    if (dx, dy) != (0, 0) {
        out.extend(desk.motion(dx, dy));
    }
    if (wheel_x, wheel_y) != (0, 0) {
        out.extend(desk.wheel(wheel_x, wheel_y));
    }
    drop(desk);
    shared.dispatch(out);
    Ok(())
}

fn mouse_button(key: KeyCode) -> Option<MouseButton> {
    Some(match key {
        KeyCode::BTN_LEFT => MouseButton::Left,
        KeyCode::BTN_RIGHT => MouseButton::Right,
        KeyCode::BTN_MIDDLE => MouseButton::Middle,
        KeyCode::BTN_SIDE | KeyCode::BTN_BACK => MouseButton::Back,
        KeyCode::BTN_EXTRA | KeyCode::BTN_FORWARD => MouseButton::Forward,
        _ => return None,
    })
}

/// Open keyboards and mice not open yet.
fn scan(sources: &mut HashMap<PathBuf, Source>, shared: &Shared) {
    // Programs make virtual ones (Steam for its controllers); taking those
    // would take the controllers from SteamVR. For tests:
    let allow_virtual = std::env::var_os("ORIEL_VR_VIRTUAL_INPUT").is_some();
    let mut denied = false;
    let Ok(dir) = std::fs::read_dir("/dev/input") else {
        return;
    };
    for entry in dir.flatten() {
        let path = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("event") || sources.contains_key(&path)
        {
            continue;
        }
        let device = match Device::open(&path) {
            Ok(d) => d,
            Err(e) => {
                denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                continue;
            }
        };
        let has_key = |k| device.supported_keys().is_some_and(|keys| keys.contains(k));
        let has_axis = |a| {
            device
                .supported_relative_axes()
                .is_some_and(|axes| axes.contains(a))
        };
        let keyboard = has_key(KeyCode::KEY_A) && has_key(KeyCode::KEY_ENTER);
        let mouse = has_key(KeyCode::BTN_LEFT) && has_axis(RelativeAxisCode::REL_X);
        let is_virtual = device.input_id().bus_type() == BusType::BUS_VIRTUAL;
        if !(keyboard || mouse) || (is_virtual && !allow_virtual) {
            continue;
        }
        if let Err(e) = device.set_nonblocking(true) {
            tracing::debug!(path = %path.display(), "cannot use the device: {e}");
            continue;
        }
        tracing::info!(
            name = device.name().unwrap_or("?"),
            keyboard,
            mouse,
            "using input device"
        );
        let fine_wheel = has_axis(RelativeAxisCode::REL_WHEEL_HI_RES);
        sources.insert(
            path,
            Source {
                device,
                keyboard,
                mouse,
                fine_wheel,
                grabbed: false,
            },
        );
    }
    publish(sources, shared, Some(denied));
}

fn publish(sources: &HashMap<PathBuf, Source>, shared: &Shared, denied: Option<bool>) {
    let names = |wanted: fn(&Source) -> bool| {
        let mut names: Vec<String> = sources
            .values()
            .filter(|s| wanted(s))
            .map(|s| s.device.name().unwrap_or("unnamed").to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    };
    let mut devices = shared.devices.lock();
    *devices = Devices {
        keyboards: names(|s| s.keyboard),
        mice: names(|s| s.mouse),
        denied: denied.unwrap_or(devices.denied),
    };
}

#[cfg(test)]
mod tests {
    use evdev::{AttributeSet, InputId, uinput::VirtualDevice};
    use glam::Vec2;

    use super::*;
    use crate::{
        desk::{Panel, Pointer},
        layout::{self, Screen},
    };

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn event(kind: evdev::EventType, code: u16, value: i32) -> evdev::InputEvent {
        evdev::InputEvent::new(kind.0, code, value)
    }

    /// With devices made through uinput, which takes root (see
    /// scripts/test-vm.sh); skipped without.
    #[test]
    fn reads_keyboards_and_mice() {
        let id = || InputId::new(BusType::BUS_BLUETOOTH, 1, 2, 3);
        let keyboard = (|| {
            let mut keys = AttributeSet::<KeyCode>::new();
            for code in 1..200 {
                keys.insert(KeyCode::new(code));
            }
            VirtualDevice::builder()?
                .name("oriel test keyboard")
                .input_id(id())
                .with_keys(&keys)?
                .build()
        })();
        let mut keyboard = match keyboard {
            Ok(k) => k,
            Err(e) => {
                eprintln!("skipping: no uinput ({e})");
                return;
            }
        };
        let mut mouse = VirtualDevice::builder()
            .unwrap()
            .name("oriel test mouse")
            .input_id(id())
            .with_keys(&AttributeSet::from_iter([
                KeyCode::BTN_LEFT,
                KeyCode::BTN_RIGHT,
            ]))
            .unwrap()
            .with_relative_axes(&AttributeSet::from_iter([
                RelativeAxisCode::REL_X,
                RelativeAxisCode::REL_Y,
                RelativeAxisCode::REL_WHEEL,
            ]))
            .unwrap()
            .build()
            .unwrap();
        let (tx, commands) = crossbeam_channel::unbounded();
        let shared = Shared::new(tx);
        for (i, placement) in layout::row(2).into_iter().enumerate() {
            shared.desk.lock().add(Panel {
                surface: i as u32 + 1,
                screen: Screen {
                    placement,
                    pixels: (1920, 1080),
                },
                cursor: None,
            });
        }
        let thread = spawn(shared.clone()).unwrap();
        until("devices are found", || {
            let d = shared.devices.lock();
            d.keyboards.iter().any(|n| n == "oriel test keyboard")
                && d.mice.iter().any(|n| n == "oriel test mouse")
        });
        let mut press = |code: u16, value: i32| {
            keyboard
                .emit(&[event(evdev::EventType::KEY, code, value)])
                .unwrap()
        };
        let pointer = || match shared.desk.lock().pointer() {
            Pointer::Panel(i, at) => (i, at),
            other => panic!("{other:?}"),
        };

        // Not while something else has the headset.
        let start = pointer();
        mouse
            .emit(&[event(
                evdev::EventType::RELATIVE,
                RelativeAxisCode::REL_X.0,
                50,
            )])
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(pointer(), start);

        shared.focused.store(true, Ordering::Relaxed);
        let path = mouse
            .enumerate_dev_nodes_blocking()
            .unwrap()
            .flatten()
            .next()
            .unwrap();
        until("the mouse is taken", || {
            let mut other = Device::open(&path).unwrap();
            other.grab().is_err()
        });
        mouse
            .emit(&[
                event(evdev::EventType::RELATIVE, RelativeAxisCode::REL_X.0, 50),
                event(evdev::EventType::RELATIVE, RelativeAxisCode::REL_Y.0, -20),
            ])
            .unwrap();
        until("the pointer moves", || {
            let (i, at) = pointer();
            let by: Vec2 = at - start.1;
            i == 0 && by.x > 10.0 && by.y < -4.0
        });
        press(KeyCode::KEY_A.code(), 1);
        until("a key goes down", || {
            shared.desk.lock().keys_down() == [keys::A]
        });
        press(KeyCode::KEY_A.code(), 0);
        for key in [
            KeyCode::KEY_LEFTCTRL,
            KeyCode::KEY_LEFTALT,
            KeyCode::KEY_LEFTSHIFT,
        ] {
            press(key.code(), 1);
        }
        until("screens can be moved", || shared.desk.lock().arranging());
        let before = shared.desk.lock().placements()[0];
        mouse
            .emit(&[
                event(evdev::EventType::KEY, KeyCode::BTN_LEFT.code(), 1),
                event(evdev::EventType::RELATIVE, RelativeAxisCode::REL_X.0, 100),
            ])
            .unwrap();
        until("a screen moves", || {
            shared.desk.lock().placements()[0].yaw > before.yaw + 1.0
        });
        mouse
            .emit(&[event(evdev::EventType::KEY, KeyCode::BTN_LEFT.code(), 0)])
            .unwrap();
        let wait = Duration::from_secs(5);
        assert_eq!(commands.recv_timeout(wait), Ok(Command::Moved));
        press(KeyCode::KEY_M.code(), 1);
        assert_eq!(commands.recv_timeout(wait), Ok(Command::Menu));

        // Unplugged: nothing stays held.
        drop(mouse);
        until("the mouse is gone", || {
            !shared.desk.lock().arranging()
                && !shared
                    .devices
                    .lock()
                    .mice
                    .iter()
                    .any(|n| n == "oriel test mouse")
        });
        shared.stop();
        thread.join().unwrap();
    }
}
