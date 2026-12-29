//! Gamepad passthrough: local controllers (gilrs, on Android the activity's
//! input events) are sent to the host as XInput-style states while the
//! viewer window is focused; the host's rumble plays on them.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use oriel_proto::{ClientMsg, Datagram, GamepadState, gamepad as b};
use tokio::sync::mpsc;

#[cfg(target_os = "android")]
pub use android::{remove, spawn, update};
#[cfg(not(target_os = "android"))]
pub use desktop::spawn;

/// Rumble requests from the host: (pad, strong, weak).
pub type RumbleSender = crossbeam_channel::Sender<(u8, u16, u16)>;

/// Resend states this often, so a lost datagram is soon corrected.
const RESEND: Duration = Duration::from_millis(100);

struct Pad {
    index: u8,
    seq: u32,
    sent: Option<GamepadState>,
}

/// Sends controllers, known here by `K`, to the host.
struct Forwarder<K> {
    conn: quinn::Connection,
    ctl: mpsc::UnboundedSender<ClientMsg>,
    focused: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    pads: HashMap<K, Pad>,
    last_resend: Instant,
}

impl<K: Copy + Eq + Hash> Forwarder<K> {
    fn removed(&mut self, id: K) {
        if let Some(pad) = self.pads.remove(&id) {
            let _ = self.ctl.send(ClientMsg::GamepadRemoved { pad: pad.index });
        }
    }

    /// The controller the host calls `index`.
    fn local(&self, index: u8) -> Option<K> {
        self.pads
            .iter()
            .find(|(_, p)| p.index == index)
            .map(|(id, _)| *id)
    }

    /// Send what changed (and now and then what did not).
    fn send(&mut self, states: impl IntoIterator<Item = (K, GamepadState)>) {
        let focused = self.focused.load(Ordering::Relaxed) && self.enabled.load(Ordering::Relaxed);
        let resend = self.last_resend.elapsed() >= RESEND;
        if resend {
            self.last_resend = Instant::now();
        }
        for (id, state) in states {
            // Unfocused: release everything once, then stay quiet.
            let state = if focused {
                state
            } else {
                GamepadState::default()
            };
            let pad = match self.pads.get_mut(&id) {
                Some(p) => p,
                None => {
                    if !focused || state == GamepadState::default() {
                        continue;
                    }
                    let used: Vec<u8> = self.pads.values().map(|p| p.index).collect();
                    let index = (0..8u8).find(|i| !used.contains(i)).unwrap_or(7);
                    self.pads.entry(id).or_insert(Pad {
                        index,
                        seq: 0,
                        sent: None,
                    })
                }
            };
            let changed = pad.sent != Some(state);
            if !changed && !(resend && focused) {
                continue;
            }
            pad.seq = pad.seq.wrapping_add(1);
            pad.sent = Some(state);
            let dg = Datagram::Gamepad {
                pad: pad.index,
                seq: pad.seq,
                state,
            };
            if let Ok(bytes) = oriel_proto::encode(&dg) {
                let _ = self.conn.send_datagram(bytes.into());
            }
        }
    }
}

/// A stick or trigger position as XInput has it.
fn stick(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

fn trigger(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0) as u8
}

/// A controller as Android reports it: keys and axes.
#[cfg(any(target_os = "android", test))]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AndroidPad {
    buttons: u16,
    /// Triggers that are buttons (or also are): left, right.
    triggers: [bool; 2],
    /// X, Y, right X, right Y, left and right trigger, hat X and Y; down is
    /// positive.
    pub axes: [f32; 8],
}

#[cfg(any(target_os = "android", test))]
impl AndroidPad {
    /// A key (`KeyEvent.KEYCODE_*`) went down or up.
    pub fn key(&mut self, code: i32, down: bool) {
        let bit = match code {
            96 => b::A,
            97 => b::B,
            99 => b::X,
            100 => b::Y,
            102 => b::LEFT_SHOULDER,
            103 => b::RIGHT_SHOULDER,
            104 | 105 => {
                self.triggers[(code - 104) as usize] = down;
                return;
            }
            106 => b::LEFT_THUMB,
            107 => b::RIGHT_THUMB,
            108 => b::START,
            109 => b::BACK,
            110 => b::GUIDE,
            19 => b::DPAD_UP,
            20 => b::DPAD_DOWN,
            21 => b::DPAD_LEFT,
            22 => b::DPAD_RIGHT,
            _ => return,
        };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
    }

    pub fn state(&self) -> GamepadState {
        let [x, y, rx, ry, lt, rt, hat_x, hat_y] = self.axes;
        let mut buttons = self.buttons;
        for (on, bit) in [
            (hat_y < -0.5, b::DPAD_UP),
            (hat_y > 0.5, b::DPAD_DOWN),
            (hat_x < -0.5, b::DPAD_LEFT),
            (hat_x > 0.5, b::DPAD_RIGHT),
        ] {
            if on {
                buttons |= bit;
            }
        }
        // The key comes with the axis' first half; the axis is finer.
        let pull = |axis: f32, key: bool| {
            if key && axis <= 0.0 {
                255
            } else {
                trigger(axis)
            }
        };
        GamepadState {
            buttons,
            left_trigger: pull(lt, self.triggers[0]),
            right_trigger: pull(rt, self.triggers[1]),
            lx: stick(x),
            ly: stick(-y),
            rx: stick(rx),
            ry: stick(-ry),
        }
    }
}

#[cfg(target_os = "android")]
mod android {
    use std::collections::BTreeMap;

    use parking_lot::{Condvar, Mutex};

    use super::*;

    /// The controllers that did something, by Android's device ID.
    static PADS: Mutex<BTreeMap<i32, AndroidPad>> = Mutex::new(BTreeMap::new());
    static CHANGED: Condvar = Condvar::new();

    pub fn update(device: i32, f: impl FnOnce(&mut AndroidPad)) {
        f(PADS.lock().entry(device).or_default());
        CHANGED.notify_all();
    }

    pub fn remove(device: i32) {
        PADS.lock().remove(&device);
        CHANGED.notify_all();
    }

    /// Start forwarding gamepads. Stops when the connection closes.
    /// Pads are forwarded while `focused` and `enabled` are both set.
    pub fn spawn(
        conn: quinn::Connection,
        ctl: mpsc::UnboundedSender<ClientMsg>,
        focused: Arc<AtomicBool>,
        enabled: Arc<AtomicBool>,
    ) -> RumbleSender {
        let (rumble_tx, rumble_rx) = crossbeam_channel::unbounded::<(u8, u16, u16)>();
        let mut forwarder = Forwarder {
            conn,
            ctl,
            focused,
            enabled,
            pads: HashMap::new(),
            last_resend: Instant::now(),
        };
        std::thread::Builder::new()
            .name("oriel-gamepads".into())
            .spawn(move || {
                let mut known = BTreeMap::new();
                while forwarder.conn.close_reason().is_none() {
                    let now = {
                        let mut pads = PADS.lock();
                        if *pads == known {
                            // Often enough to apply rumble promptly.
                            CHANGED.wait_for(&mut pads, Duration::from_millis(20));
                        }
                        pads.clone()
                    };
                    for id in known.keys().filter(|id| !now.contains_key(id)) {
                        forwarder.removed(*id);
                    }
                    forwarder.send(now.iter().map(|(id, pad)| (*id, pad.state())));
                    known = now;
                    while let Ok((index, strong, weak)) = rumble_rx.try_recv() {
                        if let Some(id) = forwarder.local(index) {
                            crate::android::rumble(id, strong, weak);
                        }
                    }
                }
                // Do not leave them buzzing.
                for id in forwarder.pads.keys() {
                    crate::android::rumble(*id, 0, 0);
                }
            })
            .expect("spawn gamepad thread");
        rumble_tx
    }
}

#[cfg(not(target_os = "android"))]
mod desktop {
    use gilrs::{
        Axis, Button, EventType, GamepadId, Gilrs,
        ff::{BaseEffect, BaseEffectType, Effect, EffectBuilder, Replay, Ticks},
    };

    use super::*;

    /// Start forwarding gamepads. Stops when the connection closes.
    /// Pads are forwarded while `focused` and `enabled` are both set.
    pub fn spawn(
        conn: quinn::Connection,
        ctl: mpsc::UnboundedSender<ClientMsg>,
        focused: Arc<AtomicBool>,
        enabled: Arc<AtomicBool>,
    ) -> RumbleSender {
        let (rumble_tx, rumble_rx) = crossbeam_channel::unbounded::<(u8, u16, u16)>();
        let mut forwarder = Forwarder {
            conn,
            ctl,
            focused,
            enabled,
            pads: HashMap::new(),
            last_resend: Instant::now(),
        };
        std::thread::Builder::new()
            .name("oriel-gamepads".into())
            .spawn(move || {
                let mut gilrs = match Gilrs::new() {
                    Ok(g) => g,
                    Err(e) => {
                        tracing::info!("gamepads unavailable: {e}");
                        return;
                    }
                };
                let mut effects: HashMap<GamepadId, Effect> = HashMap::new();
                while forwarder.conn.close_reason().is_none() {
                    // Wake often enough to apply rumble promptly.
                    let event = gilrs.next_event_blocking(Some(Duration::from_millis(20)));
                    if let Some(ev) = &event {
                        match ev.event {
                            EventType::Connected => {
                                let gp = gilrs.gamepad(ev.id);
                                tracing::info!(name = gp.name(), "gamepad connected");
                            }
                            EventType::Disconnected => {
                                effects.remove(&ev.id);
                                forwarder.removed(ev.id);
                            }
                            _ => {}
                        }
                    }
                    // Drain the rest without blocking.
                    while gilrs.next_event().is_some() {}

                    let connected: Vec<GamepadId> = gilrs.gamepads().map(|(id, _)| id).collect();
                    forwarder.send(connected.into_iter().map(|id| (id, read_state(&gilrs, id))));

                    while let Ok((index, strong, weak)) = rumble_rx.try_recv() {
                        let Some(id) = forwarder.local(index) else {
                            continue;
                        };
                        effects.remove(&id); // dropping an effect stops it
                        if strong == 0 && weak == 0 || !gilrs.gamepad(id).is_ff_supported() {
                            continue;
                        }
                        let scheduling = Replay {
                            play_for: Ticks::from_ms(60_000),
                            ..Default::default()
                        };
                        let effect = EffectBuilder::new()
                            .add_effect(BaseEffect {
                                kind: BaseEffectType::Strong { magnitude: strong },
                                scheduling,
                                ..Default::default()
                            })
                            .add_effect(BaseEffect {
                                kind: BaseEffectType::Weak { magnitude: weak },
                                scheduling,
                                ..Default::default()
                            })
                            .gamepads(&[id])
                            .finish(&mut gilrs);
                        match effect {
                            Ok(e) => {
                                let _ = e.play();
                                effects.insert(id, e);
                            }
                            Err(e) => tracing::debug!("rumble failed: {e}"),
                        }
                    }
                }
            })
            .expect("spawn gamepad thread");
        rumble_tx
    }

    pub(super) fn read_state(gilrs: &Gilrs, id: GamepadId) -> GamepadState {
        let gp = gilrs.gamepad(id);
        let mut buttons = 0u16;
        for (button, bit) in [
            (Button::South, b::A),
            (Button::East, b::B),
            (Button::West, b::X),
            (Button::North, b::Y),
            (Button::LeftTrigger, b::LEFT_SHOULDER),
            (Button::RightTrigger, b::RIGHT_SHOULDER),
            (Button::Select, b::BACK),
            (Button::Start, b::START),
            (Button::Mode, b::GUIDE),
            (Button::LeftThumb, b::LEFT_THUMB),
            (Button::RightThumb, b::RIGHT_THUMB),
            (Button::DPadUp, b::DPAD_UP),
            (Button::DPadDown, b::DPAD_DOWN),
            (Button::DPadLeft, b::DPAD_LEFT),
            (Button::DPadRight, b::DPAD_RIGHT),
        ] {
            if gp.is_pressed(button) {
                buttons |= bit;
            }
        }
        let stick = |axis| stick(gp.value(axis));
        let trigger = |button| gp.button_data(button).map_or(0, |d| trigger(d.value()));
        GamepadState {
            buttons,
            left_trigger: trigger(Button::LeftTrigger2),
            right_trigger: trigger(Button::RightTrigger2),
            lx: stick(Axis::LeftStickX),
            ly: stick(Axis::LeftStickY),
            rx: stick(Axis::RightStickX),
            ry: stick(Axis::RightStickY),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{desktop::read_state, *};
    use evdev::{
        AbsInfo, AbsoluteAxisCode as Abs, AttributeSet, BusType, EventType, InputEvent, InputId,
        KeyCode, UinputAbsSetup, uinput::VirtualDevice,
    };
    use gilrs::{Button, Gilrs};

    /// Reads a fake Xbox 360 controller. Needs /dev/uinput and the event
    /// devices (run as root); skipped otherwise.
    #[test]
    fn reads_controller_state() {
        if std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .is_err()
        {
            eprintln!("skipping: /dev/uinput is not writable");
            return;
        }
        let keys = AttributeSet::from_iter([
            KeyCode::BTN_SOUTH,
            KeyCode::BTN_EAST,
            KeyCode::BTN_NORTH,
            KeyCode::BTN_WEST,
            KeyCode::BTN_TL,
            KeyCode::BTN_TR,
            KeyCode::BTN_SELECT,
            KeyCode::BTN_START,
            KeyCode::BTN_MODE,
            KeyCode::BTN_THUMBL,
            KeyCode::BTN_THUMBR,
        ]);
        let stick = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
        let trigger = AbsInfo::new(0, 0, 255, 0, 0, 0);
        let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
        let mut builder = VirtualDevice::builder()
            .unwrap()
            .name("Microsoft X-Box 360 pad")
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0110))
            .with_keys(&keys)
            .unwrap();
        for (code, info) in [
            (Abs::ABS_X, stick),
            (Abs::ABS_Y, stick),
            (Abs::ABS_RX, stick),
            (Abs::ABS_RY, stick),
            (Abs::ABS_Z, trigger),
            (Abs::ABS_RZ, trigger),
            (Abs::ABS_HAT0X, hat),
            (Abs::ABS_HAT0Y, hat),
        ] {
            builder = builder
                .with_absolute_axis(&UinputAbsSetup::new(code, info))
                .unwrap();
        }
        let mut device = builder.build().unwrap();
        std::thread::sleep(Duration::from_millis(500));

        let mut gilrs = Gilrs::new().unwrap();
        let abs = |code: Abs, v| InputEvent::new(EventType::ABSOLUTE.0, code.0, v);
        device
            .emit(&[
                InputEvent::new(EventType::KEY.0, KeyCode::BTN_SOUTH.0, 1),
                abs(Abs::ABS_X, 16000),
                abs(Abs::ABS_Y, -32767),
                abs(Abs::ABS_RZ, 255),
                abs(Abs::ABS_HAT0Y, 1),
            ])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found = None;
        while Instant::now() < deadline && found.is_none() {
            gilrs.next_event_blocking(Some(Duration::from_millis(50)));
            found = gilrs
                .gamepads()
                .find(|(_, g)| g.vendor_id() == Some(0x045e) && g.is_pressed(Button::South))
                .map(|(id, _)| id);
        }
        let id = found.expect("gilrs sees the fake controller with A pressed");
        while gilrs.next_event().is_some() {}
        let state = read_state(&gilrs, id);
        eprintln!("{state:?}");
        assert_eq!(state.buttons, b::A | b::DPAD_DOWN);
        assert!((15000..17000).contains(&state.lx), "lx {}", state.lx);
        assert!(state.ly > 32000, "up is positive: ly {}", state.ly);
        assert_eq!(state.right_trigger, 255);
    }
}

#[cfg(test)]
mod android_tests {
    use super::*;

    #[test]
    fn android_pads() {
        let mut pad = AndroidPad::default();
        assert_eq!(pad.state(), GamepadState::default());
        pad.key(96, true);
        pad.key(105, true);
        pad.axes = [0.5, -1.0, 0.0, 1.0, 0.25, 0.0, 0.0, 1.0];
        let s = pad.state();
        assert_eq!(s.buttons, b::A | b::DPAD_DOWN);
        assert_eq!((s.lx, s.ly), (16383, 32767), "up is positive");
        assert_eq!((s.rx, s.ry), (0, -32767));
        // The right trigger is only a button here.
        assert_eq!((s.left_trigger, s.right_trigger), (63, 255));
        pad.key(96, false);
        pad.key(105, false);
        pad.axes = [0.0; 8];
        assert_eq!(pad.state(), GamepadState::default());
    }
}
