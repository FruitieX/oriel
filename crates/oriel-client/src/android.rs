//! Android glue: the activity handle (set once by the app's
//! `android_main`), and what the Java side of the activity
//! (`android/app/src/main/kotlin/.../OrielActivity.kt`) provides: input,
//! soft keyboard text, window insets and the clipboard.

use std::{
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use jni::{
    Env, JavaVM, jni_sig, jni_str,
    objects::{JObject, JString, JValue},
};
use parking_lot::Mutex;
use winit::{
    dpi::PhysicalPosition,
    event::{
        DeviceId, ElementState, MouseButton, MouseScrollDelta, Touch, TouchPhase, WindowEvent,
    },
    event_loop::EventLoopProxy,
    keyboard::ModifiersState,
    platform::android::activity::AndroidApp,
};

use crate::session::{AppEvent, UiEvent};

static APP: OnceLock<AndroidApp> = OnceLock::new();
static PROXY: Mutex<Option<EventLoopProxy<AppEvent>>> = Mutex::new(None);
static INPUT: Mutex<Vec<TextInput>> = Mutex::new(Vec::new());
static INSETS: Mutex<Insets> = Mutex::new(Insets {
    bars: [0.0; 4],
    keyboard: 0.0,
});
static KEYBOARD: AtomicBool = AtomicBool::new(false);

pub fn init(app: AndroidApp) {
    let _ = APP.set(app);
}

pub fn app() -> &'static AndroidApp {
    APP.get().expect("oriel_client::android::init not called")
}

/// Where the identity, pairings and settings live.
pub fn data_dir() -> Result<PathBuf> {
    app().internal_data_path().context("no app data directory")
}

pub(crate) fn set_proxy(proxy: EventLoopProxy<AppEvent>) {
    *PROXY.lock() = Some(proxy);
}

fn post(event: UiEvent) {
    if let Some(p) = &*PROXY.lock() {
        let _ = p.send_event(AppEvent {
            viewer: None,
            event,
        });
    }
}

fn wake() {
    post(UiEvent::Platform);
}

/// Back, from the activity's `OnBackInvokedCallback`.
pub fn back() {
    post(UiEvent::Back);
}

/// What the soft keyboard did.
#[derive(Debug, Clone, PartialEq)]
pub enum TextInput {
    Text(String),
    /// Characters to delete before and after the cursor.
    Delete {
        before: u32,
        after: u32,
    },
    /// A key sent as a key (an Android `KeyEvent` key code).
    Key {
        code: i32,
        down: bool,
        meta: i32,
    },
}

pub fn push_input(input: TextInput) {
    INPUT.lock().push(input);
    wake();
}

pub(crate) fn take_input() -> Vec<TextInput> {
    std::mem::take(&mut *INPUT.lock())
}

/// Window areas covered by system bars, the camera cut-out and the
/// keyboard, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Insets {
    /// Left, top, right, bottom.
    pub bars: [f32; 4],
    /// Height of the soft keyboard (0 when hidden).
    pub keyboard: f32,
}

pub fn set_insets(insets: Insets) {
    tracing::debug!(?insets, "window insets");
    *INSETS.lock() = insets;
    wake();
}

pub(crate) fn insets() -> Insets {
    *INSETS.lock()
}

/// The safe area for egui, in points.
pub(crate) fn safe_area(pixels_per_point: f32) -> egui::SafeAreaInsets {
    let i = insets();
    let p = |v: f32| v / pixels_per_point.max(0.01);
    egui::SafeAreaInsets(egui::epaint::MarginF32 {
        left: p(i.bars[0]),
        top: p(i.bars[1]),
        right: p(i.bars[2]),
        bottom: p(i.bars[3].max(i.keyboard)),
    })
}

pub fn set_keyboard_shown(shown: bool) {
    KEYBOARD.store(shown, Ordering::Relaxed);
    wake();
}

pub(crate) fn keyboard_shown() -> bool {
    KEYBOARD.load(Ordering::Relaxed)
}

/// Run `f` with the JNI environment and the activity object.
pub fn with_activity<T>(f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<T>) -> Option<T> {
    let app = app();
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    // Attaching catches (clears) a pending Java exception and returns it
    // as the error.
    let result = vm.attach_current_thread(|env| {
        let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
        f(env, &activity)
    });
    match result {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("JNI call failed: {e}");
            None
        }
    }
}

pub(crate) fn show_keyboard(show: bool) {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("showKeyboard"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(show)],
        )
        .map(|_| ())
    });
}

/// Hide (or show again) the status and navigation bars.
pub(crate) fn set_immersive(on: bool) {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("setFullScreen"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )
        .map(|_| ())
    });
}

/// Keep the screen sideways (either way up), or let it turn freely.
pub(crate) fn set_landscape(on: bool) {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("setLandscape"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )
        .map(|_| ())
    });
}

/// The device name the user sees in Settings → About phone.
pub(crate) fn device_name() -> Option<String> {
    APP.get()?;
    with_activity(|env, activity| {
        let obj = env
            .call_method(
                activity,
                jni_str!("deviceName"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        Ok(Some(env.cast_local::<JString>(obj)?.try_to_string(env)?))
    })
    .flatten()
    .filter(|s: &String| !s.trim().is_empty())
}

/// Open a web page (the hub's sign-in page).
pub(crate) fn open_url(url: &str) {
    with_activity(|env, activity| {
        let s = env.new_string(url)?;
        env.call_method(
            activity,
            jni_str!("openUrl"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&s)],
        )
        .map(|_| ())
    });
}

/// Send the app to the background (Back on the start page).
pub(crate) fn move_to_back() {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("moveTaskToBack"),
            jni_sig!("(Z)Z"),
            &[JValue::Bool(true)],
        )
        .map(|_| ())
    });
}

pub(crate) fn clipboard_text() -> Option<String> {
    with_activity(|env, activity| {
        let obj = env
            .call_method(
                activity,
                jni_str!("clipboardText"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        if obj.is_null() {
            return Ok(None);
        }
        Ok(Some(env.cast_local::<JString>(obj)?.try_to_string(env)?))
    })
    .flatten()
}

pub(crate) fn set_clipboard_text(text: &str) {
    with_activity(|env, activity| {
        let s = env.new_string(text)?;
        env.call_method(
            activity,
            jni_str!("setClipboardText"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(&s)],
        )
        .map(|_| ())
    });
}

/// Input from the activity (`InputForwarder.kt`), in order.
#[derive(Debug, Clone)]
pub enum Input {
    /// A finger, and when it happened.
    Touch(Touch, Instant),
    /// The mouse, as winit would report it.
    Window(WindowEvent),
    /// Mouse motion while the pointer is captured.
    Motion(f64, f64),
    Key(HardwareKey),
    /// The user allowed (or refused) the microphone.
    Microphone(bool),
}

/// A key of a physical keyboard.
#[derive(Debug, Clone, Copy)]
pub struct HardwareKey {
    /// USB HID usage.
    pub usage: u16,
    pub down: bool,
    pub repeat: bool,
    pub modifiers: ModifiersState,
    /// What it types.
    pub text: Option<char>,
}

impl HardwareKey {
    /// Tell egui about it.
    pub(crate) fn feed_egui(&self, raw: &mut egui::RawInput) {
        let m = self.modifiers;
        let modifiers = egui::Modifiers {
            alt: m.alt_key(),
            ctrl: m.control_key(),
            shift: m.shift_key(),
            mac_cmd: false,
            command: m.control_key(),
        };
        raw.events.push(egui::Event::ModifiersChanged(modifiers));
        let key = crate::keymap::egui_key(self.usage);
        if self.down && modifiers.command_only() {
            match key {
                Some(egui::Key::C) => return raw.events.push(egui::Event::Copy),
                Some(egui::Key::X) => return raw.events.push(egui::Event::Cut),
                Some(egui::Key::V) => {
                    if let Some(text) = clipboard_text() {
                        raw.events.push(egui::Event::Paste(text));
                    }
                    return;
                }
                _ => {}
            }
        }
        if let Some(key) = key {
            raw.events.push(egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: self.down,
                repeat: self.repeat,
                modifiers,
            });
        }
        if let Some(c) = self.text
            && self.down
            && !c.is_control()
            && !(m.control_key() || m.alt_key() && c.is_ascii() || m.super_key())
        {
            raw.events.push(egui::Event::Text(c.to_string()));
        }
    }
}

fn send(input: Input) {
    post(UiEvent::Input(input));
}

pub fn touch(phase: i32, id: i32, (x, y): (f32, f32), age_ms: i32) {
    let now = Instant::now();
    let at = now
        .checked_sub(Duration::from_millis(age_ms.clamp(0, 5000) as u64))
        .unwrap_or(now);
    send(Input::Touch(
        Touch {
            device_id: DeviceId::dummy(),
            phase: match phase {
                0 => TouchPhase::Started,
                1 => TouchPhase::Moved,
                2 => TouchPhase::Ended,
                _ => TouchPhase::Cancelled,
            },
            location: PhysicalPosition::new(x.into(), y.into()),
            force: None,
            id: id as u64,
        },
        at,
    ));
}

/// The mouse buttons last reported as held (`MotionEvent.BUTTON_*`).
static BUTTONS: AtomicI32 = AtomicI32::new(0);

fn mouse_buttons(buttons: i32) {
    let changed = BUTTONS.swap(buttons, Ordering::Relaxed) ^ buttons;
    for (bit, button) in [
        (1, MouseButton::Left),
        (2, MouseButton::Right),
        (4, MouseButton::Middle),
        (8, MouseButton::Back),
        (16, MouseButton::Forward),
    ] {
        if changed & bit != 0 {
            send(Input::Window(WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                state: if buttons & bit != 0 {
                    ElementState::Pressed
                } else {
                    ElementState::Released
                },
                button,
            }));
        }
    }
}

/// A press of the mouse's back button.
pub(crate) fn is_mouse_back(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button: MouseButton::Back,
            ..
        }
    )
}

pub fn mouse((x, y): (f32, f32), buttons: i32) {
    send(Input::Window(WindowEvent::CursorMoved {
        device_id: DeviceId::dummy(),
        position: PhysicalPosition::new(x.into(), y.into()),
    }));
    mouse_buttons(buttons);
}

/// One button, on its own.
pub fn mouse_button(button: i32, down: bool) {
    let held = BUTTONS.load(Ordering::Relaxed);
    mouse_buttons(if down { held | button } else { held & !button });
}

pub fn mouse_left() {
    send(Input::Window(WindowEvent::CursorLeft {
        device_id: DeviceId::dummy(),
    }));
}

pub fn mouse_motion((dx, dy): (f32, f32), buttons: i32) {
    if dx != 0.0 || dy != 0.0 {
        send(Input::Motion(dx.into(), dy.into()));
    }
    mouse_buttons(buttons);
}

fn wheel_event(delta: MouseScrollDelta) {
    send(Input::Window(WindowEvent::MouseWheel {
        device_id: DeviceId::dummy(),
        delta,
        phase: TouchPhase::Moved,
    }));
}

pub fn wheel(x: f32, y: f32) {
    // Android's right is winit's left.
    wheel_event(MouseScrollDelta::LineDelta(-x, y));
}

pub fn scroll(dx: f32, dy: f32) {
    wheel_event(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
        dx.into(),
        dy.into(),
    )));
}

/// Whether it is a key hosts know.
pub fn hardware_key(
    scan_code: i32,
    key_code: i32,
    down: bool,
    repeat: bool,
    meta: i32,
    char: i32,
) -> bool {
    // The scan code names the key whatever the phone's keyboard layout;
    // made-up events have none.
    let usage = crate::keymap::evdev_usage(scan_code).or_else(|| hid_usage(key_code));
    let Some(usage) = usage else {
        return false;
    };
    let mut modifiers = ModifiersState::empty();
    modifiers.set(ModifiersState::SHIFT, meta & 0x1 != 0);
    modifiers.set(ModifiersState::ALT, meta & 0x2 != 0);
    modifiers.set(ModifiersState::CONTROL, meta & 0x1000 != 0);
    modifiers.set(ModifiersState::SUPER, meta & 0x1_0000 != 0);
    send(Input::Key(HardwareKey {
        usage,
        down,
        repeat,
        modifiers,
        text: u32::try_from(char)
            .ok()
            .filter(|c| *c != 0)
            .and_then(char::from_u32),
    }));
    true
}

pub fn gamepad_key(device: i32, key_code: i32, down: bool) {
    crate::gamepad::update(device, |pad| pad.key(key_code, down));
}

pub fn gamepad_axes(device: i32, axes: [f32; 8]) {
    crate::gamepad::update(device, |pad| pad.axes = axes);
}

pub fn gamepad_removed(device: i32) {
    crate::gamepad::remove(device);
}

pub(crate) fn rumble(device: i32, strong: u16, weak: u16) {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("rumble"),
            jni_sig!("(III)V"),
            &[
                JValue::Int(device),
                JValue::Int(strong.into()),
                JValue::Int(weak.into()),
            ],
        )
        .map(|_| ())
    });
}

/// A short buzz.
pub(crate) fn haptic() {
    with_activity(|env, activity| {
        env.call_method(activity, jni_str!("haptic"), jni_sig!("()V"), &[])
            .map(|_| ())
    });
}

pub(crate) fn capture_pointer(on: bool) {
    with_activity(|env, activity| {
        env.call_method(
            activity,
            jni_str!("capturePointer"),
            jni_sig!("(Z)V"),
            &[JValue::Bool(on)],
        )
        .map(|_| ())
    });
}

/// What a mouse's pointer looks like.
pub(crate) enum Pointer<'a> {
    System,
    Hidden,
    Shape(&'a oriel_proto::CursorShape),
}

pub(crate) fn set_pointer(pointer: Pointer) {
    with_activity(|env, activity| {
        let (image, w, h, x, y) = match &pointer {
            Pointer::Shape(s) => (
                JObject::from(env.byte_array_from_slice(&s.rgba)?),
                s.width as i32,
                s.height as i32,
                s.hotspot_x as i32,
                s.hotspot_y as i32,
            ),
            _ => (JObject::null(), 0, 0, 0, 0),
        };
        env.call_method(
            activity,
            jni_str!("setPointer"),
            jni_sig!("(Z[BIIII)V"),
            &[
                JValue::Bool(matches!(pointer, Pointer::Hidden)),
                JValue::Object(&image),
                JValue::Int(w),
                JValue::Int(h),
                JValue::Int(x),
                JValue::Int(y),
            ],
        )
        .map(|_| ())
    });
}

pub fn microphone_answer(granted: bool) {
    send(Input::Microphone(granted));
}

/// The microphone may be used. If not, ask; `Input::Microphone` follows.
pub(crate) fn microphone_allowed() -> bool {
    let allowed = with_activity(|env, activity| {
        env.call_method(activity, jni_str!("hasMicrophone"), jni_sig!("()Z"), &[])?
            .z()
    })
    .unwrap_or(false);
    if !allowed {
        with_activity(|env, activity| {
            env.call_method(
                activity,
                jni_str!("requestMicrophone"),
                jni_sig!("()V"),
                &[],
            )
            .map(|_| ())
        });
    }
    allowed
}

/// The USB HID usage of an Android key code, for keys without a scan code
/// (a soft keyboard's).
pub(crate) fn hid_usage(code: i32) -> Option<u16> {
    Some(match code {
        29..=54 => 0x04 + (code - 29) as u16,    // A..Z
        8..=16 => 0x1E + (code - 8) as u16,      // 1..9
        7 => 0x27,                               // 0
        66 => 0x28,                              // Enter
        160 => 0x58,                             // Numpad Enter
        111 => 0x29,                             // Escape
        67 => 0x2A,                              // Backspace (KEYCODE_DEL)
        61 => 0x2B,                              // Tab
        62 => 0x2C,                              // Space
        69 => 0x2D,                              // Minus
        70 => 0x2E,                              // Equals
        71 => 0x2F,                              // Left bracket
        72 => 0x30,                              // Right bracket
        73 => 0x31,                              // Backslash
        74 => 0x33,                              // Semicolon
        75 => 0x34,                              // Apostrophe
        68 => 0x35,                              // Grave
        55 => 0x36,                              // Comma
        56 => 0x37,                              // Period
        76 => 0x38,                              // Slash
        115 => 0x39,                             // Caps lock
        120 => 0x46,                             // Print screen
        116 => 0x47,                             // Scroll lock
        121 => 0x48,                             // Pause
        124 => 0x49,                             // Insert
        112 => 0x4C,                             // Delete (KEYCODE_FORWARD_DEL)
        122 => 0x4A,                             // Home
        92 => 0x4B,                              // Page up
        123 => 0x4D,                             // End
        93 => 0x4E,                              // Page down
        22 => 0x4F,                              // Right
        21 => 0x50,                              // Left
        20 => 0x51,                              // Down
        19 => 0x52,                              // Up
        82 => 0x65,                              // Menu
        131..=142 => 0x3A + (code - 131) as u16, // F1..F12
        113 => 0xE0,                             // Ctrl
        59 => 0xE1,                              // Shift
        57 => 0xE2,                              // Alt
        117 => 0xE3,                             // Meta
        114 => 0xE4,                             // Right Ctrl
        60 => 0xE5,                              // Right Shift
        58 => 0xE6,                              // Right Alt
        118 => 0xE7,                             // Right Meta
        _ => return None,
    })
}

/// While an egui text field has focus: give it the soft keyboard's input,
/// and show or hide the keyboard as focus comes and goes.
pub(crate) fn feed_egui(ctx: &egui::Context, raw: &mut egui::RawInput) {
    static WANTED: AtomicBool = AtomicBool::new(false);
    let wants = ctx.text_edit_focused();
    if wants != WANTED.swap(wants, Ordering::Relaxed) {
        show_keyboard(wants);
    }
    if !wants {
        return;
    }
    let tap = |raw: &mut egui::RawInput, key: egui::Key| {
        for pressed in [true, false] {
            raw.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Default::default(),
            });
        }
    };
    for input in take_input() {
        match input {
            TextInput::Text(text) => {
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        tap(raw, egui::Key::Enter);
                    }
                    if !line.is_empty() {
                        raw.events.push(egui::Event::Text(line.to_string()));
                    }
                }
            }
            TextInput::Delete { before, after } => {
                for _ in 0..before.min(256) {
                    tap(raw, egui::Key::Backspace);
                }
                for _ in 0..after.min(256) {
                    tap(raw, egui::Key::Delete);
                }
            }
            TextInput::Key { code, down, .. } => {
                let key = match code {
                    66 | 160 => egui::Key::Enter,
                    67 => egui::Key::Backspace,
                    112 => egui::Key::Delete,
                    61 => egui::Key::Tab,
                    111 => egui::Key::Escape,
                    21 => egui::Key::ArrowLeft,
                    22 => egui::Key::ArrowRight,
                    19 => egui::Key::ArrowUp,
                    20 => egui::Key::ArrowDown,
                    _ => continue,
                };
                raw.events.push(egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: down,
                    repeat: false,
                    modifiers: Default::default(),
                });
            }
        }
    }
}
