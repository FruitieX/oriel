//! Optional client settings in `client.toml` next to the identity.

use anyhow::{Context, Result, bail};
use oriel_net::Paths;
use oriel_proto::Codec;
use serde::{Deserialize, Serialize};

use crate::{
    MouseMode,
    keymap::{Bindings, Command, Shortcut},
};

pub const AUTO_CODECS: [Codec; 3] = [Codec::PyroWave, Codec::Hevc, Codec::H264];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    /// Opens the menu and releases keyboard and mouse.
    pub menu_shortcut: String,
    pub bitrate_kbps: u32,
    /// Lower the bitrate (below `bitrate_kbps`) while the network cannot
    /// carry it.
    pub auto_bitrate: bool,
    /// How readily automatic bitrate cuts: "quick", "balanced" or
    /// "tolerant" (see [`RATE_SENSITIVITIES`]).
    pub rate_sensitivity: String,
    /// Bypass smoothing and prefer immediate presentation.
    pub low_latency: bool,
    /// Hold frames briefly to even out network jitter: "off" (lowest
    /// latency), "auto", or milliseconds.
    pub smoothing: String,
    pub max_fps: u32,
    /// Most preferred first: "hevc", "h264", "av1", "pyrowave", or just
    /// "auto" (PyroWave when the link allows, else HEVC/H.264).
    pub codecs: Vec<String>,
    pub pyrowave_kbps: u32,
    /// Ask for colour at full resolution (4:4:4) where the host's encoder
    /// can: sharper coloured text, more bandwidth.
    pub full_chroma: bool,
    /// Decode on this computer's GPU ("hardware", falling back to software
    /// where it cannot) or its CPU ("software").
    pub decoding: String,
    /// The same for encoding on the host.
    pub encoding: String,
    /// How Windows hosts capture: "duplication" (Desktop Duplication) or
    /// "graphics" (Windows Graphics Capture, the cursor out of the picture).
    pub capture: String,
    /// "auto", "desktop" or "captured".
    pub mouse: String,
    /// What touches do: "direct", "scroll" or "touchpad" (see
    /// [`TOUCH_SCHEMES`]).
    pub touch: String,
    /// How far the pointer goes in the touchpad scheme.
    pub touchpad_speed: f32,
    /// Show mouse buttons on the screen in the touchpad scheme.
    pub touch_buttons: bool,
    /// The extra keys touch screens show (see [`crate::keymap::key_row`]).
    pub key_row: String,
    /// Show them without the soft keyboard too.
    pub key_row_always: bool,
    /// Multiplier for horizontal and vertical scroll input.
    pub scroll_speed: f32,
    /// Scroll the other way round.
    pub invert_scroll: bool,
    pub audio: bool,
    /// Opus bitrate of the host's sound, in kbit/s.
    pub audio_kbps: u32,
    /// Mute the host's own speakers while connected (Windows hosts).
    pub mute_host: bool,
    pub fullscreen: bool,
    pub show_stats: bool,
    /// Share this computer when oriel starts.
    pub share: bool,
    /// Start oriel when the user logs in (mirrors the OS's autostart
    /// entry, see `crate::autostart`).
    pub autostart: bool,
    /// When started at login, stay in the tray (Windows) or minimized.
    pub start_hidden: bool,
    /// Look for newer builds now and then (the Windows app, see
    /// `crate::update`).
    pub check_updates: bool,
    /// Local output for remote sound (an `oriel_audio::OutputDevice` id);
    /// unset plays on the default device.
    pub playback_device: Option<String>,
    /// Forward gamepads to the host while the viewer has focus.
    pub gamepads: bool,
    /// The menu button: "full" (logo and shortcut), "shortcut", "logo" or
    /// "hidden" (the shortcut still works).
    pub menu_button: String,
    /// Where the menu button's center sits, as fractions of the window
    /// (unset: bottom right).
    pub menu_button_pos: Option<[f32; 2]>,
    /// The menu button's size, 1 being the default.
    pub menu_button_scale: f32,
    /// Warnings that explain a slow stream: "detailed" (with what to try),
    /// "short" or "off".
    pub warnings: String,
    /// Send the microphone to hosts by default.
    pub microphone: bool,
    /// Which input device (an `oriel_audio` device id; unset: default).
    pub microphone_device: Option<String>,
    /// Shortcuts for the other viewer commands, by command id (see
    /// [`Command::id`]): a missing entry uses the default, an empty one
    /// disables the shortcut.
    pub shortcuts: std::collections::BTreeMap<String, String>,
    /// Remembered per-host choices, by host name.
    pub hosts: std::collections::BTreeMap<String, HostPrefs>,
}

/// Settings for one host that differ from the defaults; unset fields use
/// the defaults (see [`ClientConfig::effective`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostPrefs {
    pub fullscreen: Option<bool>,
    /// A codec choice key (see [`codec_choice`]).
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    pub auto_bitrate: Option<bool>,
    pub rate_sensitivity: Option<String>,
    pub low_latency: Option<bool>,
    pub smoothing: Option<String>,
    pub pyrowave_kbps: Option<u32>,
    pub full_chroma: Option<bool>,
    pub decoding: Option<String>,
    pub encoding: Option<String>,
    pub capture: Option<String>,
    pub max_fps: Option<u32>,
    pub mouse: Option<String>,
    pub touch: Option<String>,
    pub touchpad_speed: Option<f32>,
    pub touch_buttons: Option<bool>,
    pub key_row: Option<String>,
    pub key_row_always: Option<bool>,
    pub scroll_speed: Option<f32>,
    pub invert_scroll: Option<bool>,
    pub gamepads: Option<bool>,
    pub audio: Option<bool>,
    pub audio_kbps: Option<u32>,
    pub mute_host: Option<bool>,
    /// Local output ("" for the default device).
    pub playback_device: Option<String>,
    pub microphone: Option<bool>,
    /// Input device ("" for the default one).
    pub microphone_device: Option<String>,
    pub show_stats: Option<bool>,
    pub menu_button: Option<String>,
    pub warnings: Option<String>,
    // Only meaningful per host:
    /// "native", "client" (this computer's screen, times
    /// `resolution_scale`) or "WIDTHxHEIGHT".
    pub resolution: Option<String>,
    /// The host output to hear; unset follows the host's default.
    pub audio_device: Option<String>,
    /// Use this window as an extra display of the host, "WIDTHxHEIGHT@HZ".
    pub virtual_display: Option<String>,
    /// Have the host's own displays mirror the extra display (macOS hosts),
    /// so its open windows are on it.
    pub mirror_display: Option<bool>,
    /// For the "client" resolution: 0.1–1, on screens without their own
    /// in `resolution_scales`.
    pub resolution_scale: Option<f32>,
    /// The scale chosen on each of this computer's screens, by
    /// [`Screen::id`]: a laptop's own screen and a desk's differ.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub resolution_scales: std::collections::BTreeMap<String, f32>,
    /// Send only input (keyboard, mouse, controllers): no picture or
    /// sound, for a computer whose own screen is in view.
    pub input_only: Option<bool>,
    /// Not a setting: the host's operating system as it last said
    /// (`HostMsg::Platform`), so settings for others can be hidden.
    pub platform: Option<String>,
}

impl HostPrefs {
    /// The scale of "This screen" on `screen` (a [`Screen::id`]).
    pub fn scale_on(&self, screen: Option<&str>) -> f32 {
        let scale = screen
            .and_then(|s| self.resolution_scales.get(s).copied())
            .or(self.resolution_scale)
            .unwrap_or(1.0);
        scale.clamp(*RESOLUTION_SCALE.start(), *RESOLUTION_SCALE.end())
    }

    /// Remember the scale for `screen` alone.
    pub fn set_scale_on(&mut self, screen: Option<&str>, scale: f32) {
        match screen {
            Some(s) => {
                self.resolution_scales.insert(s.to_string(), scale);
            }
            None => self.resolution_scale = Some(scale),
        }
    }

    fn resolution_on(&self, screen: Option<&str>) -> Resolution {
        if self.input_only.unwrap_or(false) {
            return Resolution::Host;
        }
        Resolution::parse(self.resolution.as_deref(), self.scale_on(screen))
    }
}

/// The settings in force for one host: its overrides over the defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub fullscreen: bool,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub auto_bitrate: bool,
    pub rate_sensitivity: String,
    pub low_latency: bool,
    pub smoothing: String,
    pub pyrowave_kbps: u32,
    pub full_chroma: bool,
    pub decoding: String,
    pub encoding: String,
    pub capture: String,
    pub max_fps: u32,
    pub mouse: String,
    pub touch: String,
    pub touchpad_speed: f32,
    pub touch_buttons: bool,
    pub key_row: String,
    pub key_row_always: bool,
    /// Multiplier for horizontal and vertical scroll input.
    pub scroll_speed: f32,
    /// Scroll the other way round.
    pub invert_scroll: bool,
    pub gamepads: bool,
    pub audio: bool,
    pub audio_kbps: u32,
    pub mute_host: bool,
    pub playback_device: Option<String>,
    pub microphone: bool,
    pub microphone_device: Option<String>,
    pub show_stats: bool,
    pub menu_button: String,
    pub warnings: String,
    /// The scale is that of an unknown screen: see
    /// [`ClientConfig::resolution`] for a given one.
    pub resolution: Resolution,
    pub audio_device: Option<String>,
    pub virtual_display: Option<oriel_proto::VirtualMode>,
    pub mirror_display: bool,
    /// No picture or sound (see [`HostPrefs::input_only`]): the fields
    /// above that would ask for them are off, and the mouse is captured.
    pub input_only: bool,
}

impl Effective {
    pub(crate) fn playout(&self) -> crate::playout::Smoothing {
        if self.low_latency {
            crate::playout::Smoothing::Off
        } else {
            crate::playout::Smoothing::parse(&self.smoothing)
        }
    }

    pub fn mouse_mode(&self) -> MouseMode {
        match self.mouse.as_str() {
            "desktop" => MouseMode::Absolute,
            "captured" => MouseMode::Relative,
            _ => MouseMode::Auto,
        }
    }
}

/// A device choice where "" means the default device.
fn device(choice: Option<&String>, default: &Option<String>) -> Option<String> {
    match choice {
        Some(d) if d.is_empty() => None,
        Some(d) => Some(d.clone()),
        None => default.clone(),
    }
}

/// Mouse modes offered in the UI, as (key, label).
pub const MOUSE_MODES: [(&str, &str); 3] = [
    ("auto", "Automatic"),
    ("desktop", "Desktop"),
    ("captured", "Captured (games)"),
];

/// What touches do (see `crate::touch::Scheme`), as (key, label).
pub const TOUCH_SCHEMES: [(&str, &str); 3] = [
    ("direct", "Tap and drag"),
    ("scroll", "Tap and scroll"),
    ("touchpad", "Touchpad"),
];

/// The `codecs` list stored in client.toml for a choice key.
pub fn codec_choice_strings(key: &str) -> Vec<String> {
    match key {
        "auto" => vec!["auto".into()],
        "h264" => vec!["h264".into()],
        "av1" => vec!["av1".into(), "hevc".into(), "h264".into()],
        "pyrowave" => vec!["pyrowave".into(), "hevc".into(), "h264".into()],
        _ => vec!["hevc".into(), "h264".into()],
    }
}

pub fn parse_virtual_mode(s: &str) -> Option<oriel_proto::VirtualMode> {
    let (size, hz) = s.split_once('@')?;
    let (width, height) = parse_resolution(size)?;
    Some(oriel_proto::VirtualMode {
        width,
        height,
        refresh_hz: hz.trim().parse().ok()?,
    })
}

pub fn format_virtual_mode(m: &oriel_proto::VirtualMode) -> String {
    format!("{}x{}@{}", m.width, m.height, m.refresh_hz)
}

/// Menu button styles offered in the UI, as (key, label).
pub const MENU_BUTTON_STYLES: [(&str, &str); 4] = [
    ("full", "Logo and shortcut"),
    ("shortcut", "Shortcut only"),
    ("logo", "Logo only"),
    ("hidden", "Hidden (use the shortcut)"),
];

/// Where to decode or encode, as (key, label).
pub const CODER_CHOICES: [(&str, &str); 2] = [
    ("hardware", "Hardware (GPU)"),
    ("software", "Software (CPU)"),
];

/// Capture methods on Windows hosts, as (key, label).
pub const CAPTURE_CHOICES: [(&str, &str); 2] = [
    ("duplication", "Desktop Duplication"),
    ("graphics", "Windows Graphics Capture"),
];

/// How readily automatic bitrate cuts, as (key, label).
pub const RATE_SENSITIVITIES: [(&str, &str); 3] = [
    ("quick", "Quickly (at any delay)"),
    ("balanced", "Balanced"),
    ("tolerant", "Tolerantly (persistent delay)"),
];

pub fn rate_sensitivity(key: &str) -> oriel_proto::RateSensitivity {
    match key {
        "quick" => oriel_proto::RateSensitivity::Quick,
        "tolerant" => oriel_proto::RateSensitivity::Tolerant,
        _ => oriel_proto::RateSensitivity::Balanced,
    }
}

/// Smoothing choices, as (key, label).
pub const SMOOTHING_CHOICES: [(&str, &str); 8] = [
    ("off", "Off (lowest latency)"),
    ("auto", "Automatic (0–25 ms)"),
    ("10", "10 ms"),
    ("20", "20 ms"),
    ("35", "35 ms"),
    ("50", "50 ms"),
    ("75", "75 ms"),
    ("100", "100 ms"),
];

/// How connection warnings are shown, as (key, label).
pub const WARNING_STYLES: [(&str, &str); 3] = [
    ("detailed", "Detailed, with what to try"),
    ("short", "Short"),
    ("off", "Off"),
];

/// The codec choices offered in the UI, as (key, label).
pub const CODEC_CHOICES: [(&str, &str); 5] = [
    ("auto", "Automatic"),
    ("hevc", "HEVC"),
    ("h264", "H.264"),
    ("av1", "AV1"),
    ("pyrowave", "PyroWave"),
];

/// The preference list for a codec choice key, and whether the host may
/// switch automatically.
pub fn codec_choice(key: &str) -> (Vec<Codec>, bool) {
    match key {
        "auto" => (AUTO_CODECS.to_vec(), true),
        "h264" => (vec![Codec::H264], false),
        "av1" => (vec![Codec::Av1, Codec::Hevc, Codec::H264], false),
        "pyrowave" => (vec![Codec::PyroWave, Codec::Hevc, Codec::H264], false),
        _ => (vec![Codec::Hevc, Codec::H264], false),
    }
}

/// One of this computer's screens.
#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    /// Names the screen in the config.
    pub id: String,
    /// In physical pixels.
    pub size: (u32, u32),
}

impl Screen {
    pub fn new(name: Option<String>, size: (u32, u32)) -> Self {
        let name = name.unwrap_or_else(|| "screen".into());
        // macOS names the monitor's model, and Android has one screen
        // (whose size is the window's). Elsewhere the name is only the
        // output's, which another monitor can be plugged into: the size
        // tells most apart, whichever way they are turned.
        let id = if cfg!(any(target_os = "macos", target_os = "android")) {
            name
        } else {
            format!("{name} {}x{}", size.0.max(size.1), size.0.min(size.1))
        };
        Self { id, size }
    }
}

impl From<winit::monitor::MonitorHandle> for Screen {
    fn from(m: winit::monitor::MonitorHandle) -> Self {
        Self::new(m.name(), m.size().into())
    }
}

/// The resolution to ask the host's display for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Resolution {
    /// Leave the host's display as it is.
    Host,
    /// This computer's screen, scaled (0.1–1).
    Client(f32),
    Fixed(u32, u32),
}

pub const RESOLUTION_SCALE: std::ops::RangeInclusive<f32> = 0.1..=1.0;

impl Resolution {
    /// `scale` is for the "client" resolution.
    pub fn parse(s: Option<&str>, scale: f32) -> Self {
        match s {
            Some("client") => Self::Client(scale),
            Some(s) => parse_resolution(s).map_or(Self::Host, |(w, h)| Self::Fixed(w, h)),
            None => Self::Host,
        }
    }

    /// The size to ask for, given this computer's screen (physical pixels).
    pub fn size(self, screen: Option<(u32, u32)>) -> Option<(u32, u32)> {
        match self {
            Self::Host => None,
            Self::Fixed(w, h) => Some((w, h)),
            Self::Client(scale) => {
                let (w, h) = screen?;
                // Even sizes, which encoders need.
                let even = |v: u32| ((v as f32 * scale / 2.0).round() as u32 * 2).max(2);
                Some((even(w), even(h)))
            }
        }
    }
}

pub fn parse_resolution(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once(['x', '×'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

pub fn format_resolution(r: Option<(u32, u32)>) -> String {
    match r {
        Some((w, h)) => format!("{w}x{h}"),
        None => "native".into(),
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            menu_shortcut: "Ctrl+Alt+Shift+M".into(),
            bitrate_kbps: 50_000,
            auto_bitrate: true,
            rate_sensitivity: "balanced".into(),
            low_latency: false,
            smoothing: "auto".into(),
            max_fps: 120,
            codecs: vec!["hevc".into(), "h264".into()],
            pyrowave_kbps: 400_000,
            full_chroma: false,
            decoding: "hardware".into(),
            encoding: "hardware".into(),
            capture: "duplication".into(),
            mouse: "auto".into(),
            touch: "direct".into(),
            touchpad_speed: 1.0,
            touch_buttons: false,
            key_row: crate::keymap::DEFAULT_KEY_ROW.into(),
            key_row_always: false,
            scroll_speed: 1.0,
            invert_scroll: false,
            audio: true,
            // Transparent for music; Opus allows 6–510.
            audio_kbps: 128,
            mute_host: false,
            fullscreen: false,
            show_stats: false,
            share: false,
            autostart: false,
            start_hidden: true,
            check_updates: true,
            playback_device: None,
            gamepads: true,
            menu_button: "full".into(),
            menu_button_pos: None,
            menu_button_scale: 1.0,
            warnings: "detailed".into(),
            microphone: false,
            microphone_device: None,
            shortcuts: Default::default(),
            hosts: Default::default(),
        }
    }
}

impl ClientConfig {
    /// The settings in force for `host` (just the defaults without one).
    pub fn effective(&self, host: Option<&str>) -> Effective {
        let empty = HostPrefs::default();
        let h = host.and_then(|h| self.hosts.get(h)).unwrap_or(&empty);
        let input_only = h.input_only.unwrap_or(false);
        Effective {
            fullscreen: h.fullscreen.unwrap_or(self.fullscreen),
            codec: h.codec.clone().unwrap_or_else(|| self.codec_key()),
            bitrate_kbps: h.bitrate_kbps.unwrap_or(self.bitrate_kbps),
            auto_bitrate: h.auto_bitrate.unwrap_or(self.auto_bitrate),
            rate_sensitivity: h
                .rate_sensitivity
                .clone()
                .unwrap_or_else(|| self.rate_sensitivity.clone()),
            low_latency: h.low_latency.unwrap_or(self.low_latency),
            smoothing: h
                .smoothing
                .clone()
                .unwrap_or_else(|| self.smoothing.clone()),
            pyrowave_kbps: h.pyrowave_kbps.unwrap_or(self.pyrowave_kbps),
            full_chroma: h.full_chroma.unwrap_or(self.full_chroma),
            decoding: h.decoding.clone().unwrap_or_else(|| self.decoding.clone()),
            encoding: h.encoding.clone().unwrap_or_else(|| self.encoding.clone()),
            capture: h.capture.clone().unwrap_or_else(|| self.capture.clone()),
            max_fps: h.max_fps.unwrap_or(self.max_fps),
            // Without a picture, absolute positions mean nothing.
            mouse: if input_only {
                "captured".into()
            } else {
                h.mouse.clone().unwrap_or_else(|| self.mouse.clone())
            },
            // Nor do places on the screen.
            touch: if input_only {
                "touchpad".into()
            } else {
                h.touch.clone().unwrap_or_else(|| self.touch.clone())
            },
            touchpad_speed: {
                let speed = h.touchpad_speed.unwrap_or(self.touchpad_speed);
                if speed.is_finite() {
                    speed.clamp(0.25, 4.0)
                } else {
                    1.0
                }
            },
            touch_buttons: h.touch_buttons.unwrap_or(self.touch_buttons),
            key_row: h.key_row.clone().unwrap_or_else(|| self.key_row.clone()),
            key_row_always: h.key_row_always.unwrap_or(self.key_row_always),
            scroll_speed: {
                let speed = h.scroll_speed.unwrap_or(self.scroll_speed);
                if speed.is_finite() {
                    speed.clamp(0.1, 10.0)
                } else {
                    1.0
                }
            },
            invert_scroll: h.invert_scroll.unwrap_or(self.invert_scroll),
            gamepads: h.gamepads.unwrap_or(self.gamepads),
            audio: h.audio.unwrap_or(self.audio) && !input_only,
            audio_kbps: h.audio_kbps.unwrap_or(self.audio_kbps),
            mute_host: h.mute_host.unwrap_or(self.mute_host) && !input_only,
            playback_device: device(h.playback_device.as_ref(), &self.playback_device),
            microphone: h.microphone.unwrap_or(self.microphone),
            microphone_device: device(h.microphone_device.as_ref(), &self.microphone_device),
            show_stats: h.show_stats.unwrap_or(self.show_stats),
            menu_button: h
                .menu_button
                .clone()
                .unwrap_or_else(|| self.menu_button.clone()),
            warnings: h.warnings.clone().unwrap_or_else(|| self.warnings.clone()),
            resolution: h.resolution_on(None),
            audio_device: h.audio_device.clone().filter(|d| !d.is_empty()),
            virtual_display: h
                .virtual_display
                .as_deref()
                .and_then(parse_virtual_mode)
                .filter(|_| !input_only),
            mirror_display: h.mirror_display.unwrap_or(false) && !input_only,
            input_only,
        }
    }

    /// The resolution to ask `host` for while its picture is on `screen`
    /// (a [`Screen::id`]).
    pub fn resolution(&self, host: &str, screen: Option<&str>) -> Resolution {
        self.hosts
            .get(host)
            .map_or(Resolution::Host, |h| h.resolution_on(screen))
    }

    /// The overrides for `host`, created if needed.
    pub fn host_mut(&mut self, host: &str) -> &mut HostPrefs {
        self.hosts.entry(host.to_string()).or_default()
    }

    /// The configured shortcuts; unparsable entries fall back to defaults.
    pub fn bindings(&self) -> Bindings {
        let mut bindings = Bindings::default();
        for command in Command::ALL {
            let text = match command {
                Command::Menu => Some(&self.menu_shortcut),
                _ => self.shortcuts.get(command.id()),
            };
            let Some(text) = text else { continue };
            if text.trim().is_empty() && command != Command::Menu {
                bindings.set(command, None);
            } else if let Some(s) = Shortcut::parse(text) {
                bindings.set(command, Some(s));
            } else {
                tracing::warn!("ignoring unknown shortcut {text:?} for {}", command.id());
            }
        }
        bindings
    }

    /// Store `bindings`, keeping only entries that differ from the default.
    pub fn set_bindings(&mut self, bindings: &Bindings) {
        self.menu_shortcut = bindings.menu().to_string();
        for command in Command::ALL {
            if command == Command::Menu {
                continue;
            }
            let text = bindings
                .get(command)
                .map(|s| s.to_string())
                .unwrap_or_default();
            let default = Shortcut::parse(command.default_shortcut()).map(|s| s.to_string());
            if Some(&text) == default.as_ref() {
                self.shortcuts.remove(command.id());
            } else {
                self.shortcuts.insert(command.id().into(), text);
            }
        }
    }

    pub fn path(paths: &Paths) -> std::path::PathBuf {
        paths.config_dir.join("client.toml")
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        std::fs::create_dir_all(&paths.config_dir)?;
        std::fs::write(Self::path(paths), toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let path = Self::path(paths);
        match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parse {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    /// The codec preference list and whether automatic switching is on.
    pub fn codecs(&self) -> Result<(Vec<Codec>, bool)> {
        if self.codecs.iter().any(|c| c.eq_ignore_ascii_case("auto")) {
            return Ok((AUTO_CODECS.to_vec(), true));
        }
        let list = self
            .codecs
            .iter()
            .map(|c| {
                Ok(match c.to_ascii_lowercase().as_str() {
                    "h264" | "avc" => Codec::H264,
                    "hevc" | "h265" => Codec::Hevc,
                    "av1" => Codec::Av1,
                    "pyrowave" => Codec::PyroWave,
                    other => bail!("unknown codec {other:?} in client.toml"),
                })
            })
            .collect::<Result<_>>()?;
        Ok((list, false))
    }

    /// The global codec choice key.
    pub fn codec_key(&self) -> String {
        if self.codecs.iter().any(|c| c.eq_ignore_ascii_case("auto")) {
            return "auto".into();
        }
        self.codecs
            .first()
            .map(|c| c.to_ascii_lowercase())
            .filter(|c| CODEC_CHOICES.iter().any(|(k, _)| k == c))
            .unwrap_or_else(|| "hevc".into())
    }

    pub fn mouse_mode(&self) -> Result<MouseMode> {
        Ok(match self.mouse.as_str() {
            "auto" => MouseMode::Auto,
            "desktop" => MouseMode::Absolute,
            "captured" => MouseMode::Relative,
            other => bail!("unknown mouse mode {other:?} in client.toml"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_latency_preserves_smoothing_and_respects_host_overrides() {
        use crate::playout::Smoothing;
        let mut c: ClientConfig = toml::from_str("").unwrap();
        assert_eq!(c.effective(None).playout(), Smoothing::Auto);
        c.low_latency = true;
        c.host_mut("pc").smoothing = Some("35".into());
        assert_eq!(c.effective(Some("pc")).playout(), Smoothing::Off);
        c.host_mut("pc").low_latency = Some(false);
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c.effective(Some("pc")).playout(), Smoothing::parse("35"));
        assert_eq!(c.effective(Some("other")).playout(), Smoothing::Off);
    }

    #[test]
    fn host_overrides() {
        let mut c = ClientConfig {
            max_fps: 60,
            playback_device: Some("speakers".into()),
            ..Default::default()
        };
        assert_eq!(c.effective(Some("pc")).max_fps, 60);
        let h = c.host_mut("pc");
        h.max_fps = Some(144);
        // "" overrides a default device with the system default.
        h.playback_device = Some(String::new());
        h.resolution = Some("2560x1440".into());
        let e = c.effective(Some("pc"));
        assert_eq!(e.max_fps, 144);
        assert_eq!(e.playback_device, None);
        assert_eq!(e.resolution, Resolution::Fixed(2560, 1440));
        let h = c.host_mut("pc");
        h.resolution = Some("client".into());
        h.resolution_scale = Some(0.5);
        let e = c.effective(Some("pc"));
        assert_eq!(e.resolution, Resolution::Client(0.5));
        assert_eq!(e.resolution.size(Some((2560, 1600))), Some((1280, 800)));
        assert_eq!(e.resolution.size(None), None);
        assert_eq!(
            Resolution::Client(0.1).size(Some((1366, 768))),
            Some((136, 76))
        );
        // Other hosts and the defaults are unaffected.
        assert_eq!(c.effective(Some("other")).max_fps, 60);
        assert_eq!(
            c.effective(None).playback_device.as_deref(),
            Some("speakers")
        );
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c.effective(Some("pc")).max_fps, 144);
    }

    #[test]
    fn each_screen_keeps_its_scale() {
        let on = |c: &ClientConfig, s| c.resolution("pc", s);
        let (laptop, desk) = (Some("laptop"), Some("desk"));
        let mut c = ClientConfig::default();
        assert_eq!(on(&c, laptop), Resolution::Host);
        let h = c.host_mut("pc");
        h.resolution = Some("client".into());
        h.set_scale_on(laptop, 0.5);
        assert_eq!(on(&c, laptop), Resolution::Client(0.5));
        assert_eq!(on(&c, desk), Resolution::Client(1.0));
        // A scale saved for all screens holds where none was chosen.
        let h = c.host_mut("pc");
        h.resolution_scale = Some(0.75);
        h.max_fps = Some(60);
        let mut c: ClientConfig = toml::from_str(&toml::to_string_pretty(&c).unwrap()).unwrap();
        assert_eq!(on(&c, laptop), Resolution::Client(0.5));
        assert_eq!(on(&c, desk), Resolution::Client(0.75));
        assert_eq!(on(&c, None), Resolution::Client(0.75));
        // Choosing one leaves the other screens alone.
        c.host_mut("pc").set_scale_on(desk, 1.0);
        assert_eq!(on(&c, laptop), Resolution::Client(0.5));
        assert_eq!(on(&c, desk), Resolution::Client(1.0));
        assert_eq!(on(&c, Some("other")), Resolution::Client(0.75));
        c.host_mut("pc").input_only = Some(true);
        assert_eq!(on(&c, laptop), Resolution::Host);
    }

    #[test]
    fn a_turned_screen_is_the_same_screen() {
        let screen = |w, h| Screen::new(Some("DP-1".into()), (w, h));
        assert_eq!(screen(2560, 1440).id, screen(1440, 2560).id);
    }

    #[test]
    fn scroll_speed_defaults_and_overrides() {
        let mut c: ClientConfig = toml::from_str("").unwrap();
        assert_eq!(c.effective(Some("pc")).scroll_speed, 1.0);
        c.scroll_speed = 0.5;
        c.host_mut("pc").scroll_speed = Some(2.5);
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c.effective(Some("pc")).scroll_speed, 2.5);
        assert_eq!(c.effective(Some("other")).scroll_speed, 0.5);
        let mut c = c;
        for (stored, expected) in [(0.0, 0.1), (100.0, 10.0), (f32::NAN, 1.0)] {
            c.host_mut("pc").scroll_speed = Some(stored);
            assert_eq!(c.effective(Some("pc")).scroll_speed, expected);
        }
    }

    #[test]
    fn touch_scheme_defaults_and_overrides() {
        let mut c: ClientConfig = toml::from_str("").unwrap();
        assert_eq!(c.effective(Some("pc")).touch, "direct");
        c.touch = "touchpad".into();
        c.host_mut("pc").touch = Some("scroll".into());
        c.host_mut("pc").touchpad_speed = Some(100.0);
        let mut c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(c.effective(Some("pc")).touch, "scroll");
        assert_eq!(c.effective(Some("pc")).touchpad_speed, 4.0);
        assert_eq!(c.effective(Some("other")).touch, "touchpad");
        // Without a picture there is nothing to touch.
        c.host_mut("pc").input_only = Some(true);
        assert_eq!(c.effective(Some("pc")).touch, "touchpad");
    }

    #[test]
    fn key_row_defaults_and_overrides() {
        let mut c: ClientConfig = toml::from_str("").unwrap();
        let e = c.effective(Some("pc"));
        assert_eq!(e.key_row, crate::keymap::DEFAULT_KEY_ROW);
        assert!(!e.key_row_always && !e.touch_buttons);
        c.key_row = "Esc F5".into();
        c.touch_buttons = true;
        c.host_mut("pc").key_row = Some("Ctrl+C".into());
        c.host_mut("pc").key_row_always = Some(true);
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        let (pc, other) = (c.effective(Some("pc")), c.effective(Some("other")));
        assert_eq!((pc.key_row.as_str(), pc.key_row_always), ("Ctrl+C", true));
        assert_eq!(
            (other.key_row.as_str(), other.key_row_always),
            ("Esc F5", false)
        );
        assert!(pc.touch_buttons);
    }

    #[test]
    fn invert_scroll_defaults_and_overrides() {
        let mut c: ClientConfig = toml::from_str("").unwrap();
        assert!(!c.effective(Some("pc")).invert_scroll);
        c.invert_scroll = true;
        c.host_mut("pc").invert_scroll = Some(false);
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert!(!c.effective(Some("pc")).invert_scroll);
        assert!(c.effective(Some("other")).invert_scroll);
    }

    #[test]
    fn bindings_roundtrip() {
        let mut c = ClientConfig::default();
        assert_eq!(c.bindings(), Bindings::default());
        let mut b = c.bindings();
        b.set(Command::Stats, None);
        b.set(Command::NextDisplay, Shortcut::parse("Alt+PageDown"));
        c.set_bindings(&b);
        // Only the changes are stored.
        assert_eq!(c.shortcuts.len(), 2);
        assert_eq!(c.shortcuts["stats"], "");
        let c: ClientConfig = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        let b = c.bindings();
        assert_eq!(b.get(Command::Stats), None);
        assert_eq!(b.get(Command::NextDisplay), Shortcut::parse("Alt+PageDown"));
        assert_eq!(b.menu().to_string(), "Ctrl+Alt+Shift+M");
    }
}
