//! The viewer window: draws the remote surface, forwards input, manages the
//! client-side cursor and the overlay menu.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use oriel_proto::{
    ClientMsg, CursorShape, CursorState, HostMsg, InputEvent, MouseButton, StreamSettings,
    SurfaceInfo, VirtualMode,
};
use winit::{
    application::ApplicationHandler,
    dpi::{PhysicalPosition, PhysicalSize},
    event::{
        DeviceEvent, DeviceId, ElementState, KeyEvent, MouseScrollDelta, StartCause, WindowEvent,
    },
    event_loop::ActiveEventLoop,
    keyboard::{ModifiersState, PhysicalKey},
    window::{CursorGrabMode, CursorIcon, CustomCursor, Fullscreen, Window, WindowId},
};

use crate::{
    config::{ClientConfig, Effective, Resolution, Screen, StatsView},
    connection,
    keymap::{Bindings, Command},
    reconnect::Reconnect,
    render::{Renderer, Viewport, letterbox},
    session::{self, Session, UiEvent},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    /// Relative while an application on the host has captured the cursor.
    Auto,
    Absolute,
    Relative,
}

#[derive(Debug, Clone)]
pub struct ViewerOptions {
    /// The host's name in the config (its settings live there).
    pub target: String,
    /// The settings; changes made in the menu are saved to `paths`.
    pub config: ClientConfig,
    pub paths: Option<oriel_net::Paths>,
    /// What to ask the host for at the start (from `config`).
    pub settings: StreamSettings,
    pub hardware_decode: bool,
    /// Debugging: save a screenshot after this long, then exit.
    pub screenshot: Option<(PathBuf, Duration)>,
}

impl ViewerOptions {
    /// Options for `target` from the saved settings.
    pub fn from_config(
        target: &str,
        config: ClientConfig,
        paths: Option<oriel_net::Paths>,
    ) -> Self {
        let e = config.effective(Some(target));
        let (codecs, auto_codec) = offered_codecs(&e.codec);
        Self {
            target: target.to_string(),
            settings: StreamSettings {
                display: None,
                codecs,
                bitrate_kbps: e.bitrate_kbps,
                max_fps: e.max_fps,
                audio: e.audio,
                auto_codec,
                pyrowave_kbps: e.pyrowave_kbps,
                // This computer's screen is known once the window is.
                resolution: e.resolution.size(None),
                audio_device: e.audio_device.clone(),
                virtual_display: e.virtual_display,
                full_chroma: full_chroma_codecs(e.full_chroma),
                software_encode: e.encoding == "software",
                graphics_capture: e.capture == "graphics",
                input_only: e.input_only,
            },
            hardware_decode: e.decoding != "software",
            config,
            paths,
            screenshot: None,
        }
    }

    /// With "This screen", ask for `screen`'s size (scaled) from the start,
    /// for the extra display too: the window is not there yet to say. A
    /// Windows host would otherwise add its extra display at the saved
    /// size, then remove it and add it again at this one.
    pub fn fit_screen(&mut self, screen: Option<&Screen>) {
        // The start window may still be upright: the viewer turns it.
        let landscape = self.config.effective(Some(&self.target)).landscape;
        let turned = screen.filter(|_| landscape).cloned().map(Screen::landscape);
        let screen = turned.as_ref().or(screen);
        let resolution = self
            .config
            .resolution(&self.target, screen.map(|s| s.id.as_str()));
        if !matches!(resolution, Resolution::Client(_)) {
            return;
        }
        let Some((width, height)) = resolution.size(screen.map(|s| s.size)) else {
            return;
        };
        self.settings.resolution = Some((width, height));
        if let Some(mode) = &mut self.settings.virtual_display {
            mode.width = width;
            mode.height = height;
        }
    }
}

/// The screen a window on `monitor` (or else the primary or only one)
/// shows on.
pub fn screen(
    monitor: Option<winit::monitor::MonitorHandle>,
    event_loop: &ActiveEventLoop,
) -> Option<Screen> {
    monitor
        .or_else(|| event_loop.primary_monitor())
        .or_else(|| {
            let mut all = event_loop.available_monitors();
            let first = all.next();
            all.next().is_none().then_some(first).flatten()
        })
        .map(Screen::from)
}

/// Why the viewer window went away.
#[derive(Debug)]
pub enum ViewerExit {
    /// The window was closed.
    Closed,
    /// The user disconnected from the menu.
    Back,
    /// The host ended the session. (A lost connection is made again
    /// without leaving the viewer.)
    Lost { reason: String },
    /// Connect again with these options (a setting the host takes only at
    /// the start of a session changed).
    Reconnect(Box<ViewerOptions>),
}

/// A viewer's window, hidden, and its renderer: made while the connection is
/// still being opened, since both take a while.
pub struct Prepared {
    window: Arc<Window>,
    renderer: Renderer,
}

impl Prepared {
    pub fn new(event_loop: &ActiveEventLoop, options: &ViewerOptions) -> Result<Self> {
        let window = Arc::new(
            event_loop.create_window(window_attributes(&options.target).with_visible(false))?,
        );
        let low_latency = options.config.effective(Some(&options.target)).low_latency;
        let renderer = Renderer::new(window.clone(), low_latency)?;
        Ok(Self { window, renderer })
    }
}

fn window_attributes(host: &str) -> winit::window::WindowAttributes {
    crate::app_window(Window::default_attributes())
        .with_title(window_title(host))
        .with_window_icon(crate::launcher::icon())
        .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0))
}

fn window_title(host: &str) -> String {
    format!("{host} — oriel")
}

/// What the renderer offers the decoder. The decoder thread uses it only
/// while hardware decoding is on (PyroWave decodes on the GPU either way).
fn interop(renderer: Option<&Renderer>) -> crate::decode::InteropSlot {
    let slot = crate::decode::InteropSlot::default();
    #[cfg(zero_copy)]
    if let Some(renderer) = renderer {
        *slot.lock() = renderer.interop.clone();
    }
    #[cfg(not(zero_copy))]
    let _ = renderer;
    slot
}

/// What the viewer needs to connect again.
struct Context {
    rt: tokio::runtime::Handle,
    paths: oriel_net::Paths,
    sink: session::Sink,
}

/// What a host says about itself when a connection opens.
struct HostInfo {
    name: String,
    displays: Vec<oriel_proto::DisplayInfo>,
    codecs: Vec<oriel_proto::Codec>,
    audio_devices: Vec<oriel_proto::AudioDevice>,
    virtual_display: bool,
    protocol: u32,
}

/// Start streaming over a fresh connection, with all of `options`.
fn start_session(
    rt: &tokio::runtime::Handle,
    conn: quinn::Connection,
    ctl: oriel_net::ControlStream,
    started: bool,
    interop: crate::decode::InteropSlot,
    options: &ViewerOptions,
    sink: session::Sink,
) -> Session {
    let e = options.config.effective(Some(&options.target));
    // Android asks the user first (see `Input::Microphone`).
    #[cfg(target_os = "android")]
    let microphone = e.microphone && crate::android::microphone_allowed();
    #[cfg(not(target_os = "android"))]
    let microphone = e.microphone;
    let session = session::start(
        rt,
        conn,
        ctl,
        session::SessionOptions {
            settings: options.settings.clone(),
            started,
            interop,
            hardware_decode: options.hardware_decode,
            playback_device: e.playback_device.clone(),
            gamepads: e.gamepads,
            microphone,
            microphone_device: e.microphone_device.clone(),
        },
        sink,
    );
    session.frames.0.lock().set_smoothing(e.playout());
    if e.low_latency {
        session.send(ClientMsg::SetLowLatency { enabled: true });
    }
    // Hosts before protocol 10 skip this.
    session.send(ClientMsg::SetAutoBitrate {
        enabled: e.auto_bitrate,
    });
    // Hosts before protocol 15 skip these (and keep 128 kbit/s).
    if e.audio_kbps != 128 {
        session.send(ClientMsg::SetAudioBitrate { kbps: e.audio_kbps });
    }
    if e.mute_host {
        session.send(ClientMsg::SetMuteHost { enabled: true });
    }
    // Hosts before protocol 19 skip this.
    if e.mirror_display {
        session.send(ClientMsg::SetMirror { enabled: true });
    }
    // Hosts before protocol 16 skip this.
    session.send(ClientMsg::SetRateSensitivity {
        sensitivity: crate::config::rate_sensitivity(&e.rate_sensitivity),
    });
    session
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppliedCursor {
    Hidden,
    Default,
    Remote(u64),
}

struct Gfx {
    window: Arc<Window>,
    renderer: Renderer,
    egui: egui_winit::State,
    // Android's clipboard goes through the activity instead.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    clipboard: egui_winit::clipboard::Clipboard,
    #[cfg(target_os = "linux")]
    inhibitor: Option<crate::inhibit::ShortcutInhibitor>,
}

pub(crate) struct Viewer {
    /// When to look again (see `about_to_wait`).
    pub(crate) wake: Option<Instant>,
    /// Set once it is over.
    pub(crate) exit: Option<ViewerExit>,
    /// Settings were saved since the app last looked.
    pub(crate) saved: bool,
    /// The user asked for the start window.
    pub(crate) wants_launcher: bool,
    _awake: crate::nap::Activity,
    /// Made before connecting; becomes `gfx`.
    prepared: Option<Prepared>,
    timeline: crate::timeline::Timeline,
    /// When the current session started.
    session_started: Instant,
    /// A frame notice is on its way to the event loop (see `run`).
    frame_pending: Arc<std::sync::atomic::AtomicBool>,
    /// The window cannot be seen (minimized, covered, another Space):
    /// nothing is drawn. On macOS drawing would wait up to a second for a
    /// buffer the window server does not hand out, freezing the app.
    occluded: bool,
    /// The newest decoded frame, uploaded only when it is drawn. Uploading
    /// every frame while the window was hidden piled them up: nothing is
    /// submitted then, and wgpu keeps each upload until the next submission
    /// (110 GB after a while, then seconds of copying on return).
    next_picture: Option<crate::decode::Picture>,
    session: Session,
    /// Owns the session's connection.
    endpoint: quinn::Endpoint,
    context: Context,
    /// The connection was lost and is being made again.
    reconnect: Option<Reconnect>,
    /// Still connected, but nothing comes through since (see `check_link`).
    stalled: Option<Instant>,
    sleep: crate::reconnect::SleepWatch,
    host_name: String,
    options: ViewerOptions,
    gfx: Option<Gfx>,
    egui_ctx: egui::Context,

    surface: Option<SurfaceInfo>,
    sized_window: bool,
    /// The resolution last asked of the host.
    sent_resolution: Option<(u32, u32)>,
    /// The text size last asked of the host (see `update_scale`).
    sent_scale: Option<Option<u32>>,
    shapes: HashMap<u64, CursorShape>,
    os_cursors: HashMap<u64, CustomCursor>,
    /// How much the local cursors are scaled: as much as the picture, so
    /// that they match the cursor drawn on the host.
    cursor_scale: f32,
    egui_cursors: HashMap<u64, egui::TextureHandle>,
    host_cursor: Option<CursorState>,
    applied: Option<AppliedCursor>,
    grabbed: bool,

    menu_open: bool,
    /// The menu button's quick actions are showing.
    quick_menu_open: bool,
    /// The settings, and those currently in force (see `sync`).
    config: ClientConfig,
    in_force: Effective,
    config_dirty: bool,
    /// The settings as last read or saved (see [`ClientConfig::save_changes`]).
    config_base: ClientConfig,
    shortcuts: Bindings,
    panel: crate::settings_ui::Panel,
    focused: bool,
    modifiers: ModifiersState,
    keys_down: HashSet<u16>,
    /// When the held keys were last confirmed to the host.
    keys_held_sent: Instant,
    buttons_down: HashSet<MouseButton>,
    pointer: Option<PhysicalPosition<f64>>,
    last_move: Option<(i32, i32)>,
    /// Touch screens: the local zoom and pan, the gesture in progress, and
    /// touches that belong to the overlay.
    view: crate::touch::View,
    /// Modifiers latched on the touch key row.
    sticky: [bool; 4],
    gestures: crate::touch::Gestures,
    /// When the touch being handled happened, if known.
    touch_time: Option<Instant>,
    /// Fingers on the mouse buttons shown on the screen.
    button_touches: HashMap<u64, MouseButton>,
    /// Touchpad scheme: where we moved the pointer (surface pixels) and
    /// when. Drawn at once, without waiting for the host.
    touch_pointer: Option<((f32, f32), Instant)>,
    touch_ui: std::collections::HashSet<u64>,
    pointer_over_ui: bool,
    wheel_px: (f64, f64),
    motion: (f64, f64),
    /// Unaccelerated mouse movement while the cursor is captured.
    #[cfg(target_os = "macos")]
    raw_mouse: Option<crate::rawmouse::RawMouse>,

    notices: Vec<(String, Instant)>,
    /// The host's last health report.
    host_health: Option<(oriel_proto::HostHealth, Instant)>,
    diagnostics: crate::diagnostics::Diagnostics,
    diagnosed: Instant,
    /// The host's protocol version when it differs from ours.
    other_protocol: Option<u32>,
    /// Sound underruns counted at the last check.
    underruns: u64,
    /// The smoothing buffer at the last check (`None`: off).
    buffer_ms: Option<f32>,
    /// The last frame shown (when, captured when), and how unevenly frames
    /// are shown, ms.
    last_shown: Option<(Instant, u64)>,
    shown_jitter_ms: f32,
    closed: Option<String>,
    first_frame: Option<Instant>,
    frames_presented: u64,
    latency_ms: f32,
    screenshot_taken: bool,
    clipboard_last: Option<String>,
    clipboard_polled: Instant,
    displays: Vec<oriel_proto::DisplayInfo>,
    display: Option<u32>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    shortcuts_inhibited: bool,
    host_codecs: Vec<oriel_proto::Codec>,
    audio_devices: Vec<oriel_proto::AudioDevice>,
    /// The host can create a virtual monitor for this window.
    virtual_ok: bool,
    /// Where the menu was dragged (fractions of the window), and whether it
    /// has been placed since it opened.
    menu_pos: Option<[f32; 2]>,
    menu_placed: bool,
    /// The window size the menu was placed for.
    menu_window: Option<PhysicalSize<u32>>,
    /// Bumped whenever the menu is placed (see `overlay`).
    menu_generation: u32,
    #[cfg(windows)]
    key_hook: Option<crate::winkeys::KeyboardHook>,
}

impl Viewer {
    /// Start a session on a fresh connection. `sink` brings its events to
    /// [`user_event`](ApplicationHandler::user_event).
    pub(crate) fn open(
        rt: &tokio::runtime::Handle,
        paths: &oriel_net::Paths,
        connected: connection::Connected,
        options: ViewerOptions,
        prepared: Option<Prepared>,
        sink: session::Sink,
        frame_pending: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        tracing::info!(host = %connected.host_name, "connected");
        let session = start_session(
            rt,
            connected.conn.clone(),
            connected.ctl,
            connected.started,
            interop(prepared.as_ref().map(|p| &p.renderer)),
            &options,
            sink.clone(),
        );
        connected.timeline.mark("session");
        let mut viewer = Self::new(
            session,
            connected.endpoint,
            Context {
                rt: rt.clone(),
                paths: paths.clone(),
                sink,
            },
            options,
            connected.timeline,
        );
        viewer.frame_pending = frame_pending;
        viewer.prepared = prepared;
        viewer.adopt_host(HostInfo {
            name: connected.host_name,
            displays: connected.displays,
            codecs: connected.codecs,
            audio_devices: connected.audio_devices,
            virtual_display: connected.virtual_display,
            protocol: connected.host_protocol,
        });
        viewer
    }

    /// Close the connection: why the viewer ended, and what remains to be
    /// waited for.
    pub(crate) fn finish(self) -> (ViewerExit, impl Future<Output = ()> + Send + use<>) {
        self.session.close();
        (
            self.exit.unwrap_or(ViewerExit::Closed),
            crate::launcher::goodbye(self.session, self.endpoint),
        )
    }

    /// The host's name in the config.
    pub(crate) fn target(&self) -> &str {
        &self.options.target
    }

    pub(crate) fn owns(&self, id: WindowId) -> bool {
        self.window().is_some_and(|w| w.id() == id)
    }

    pub(crate) fn focused(&self) -> bool {
        self.focused
    }

    /// Bring the window to the front.
    pub(crate) fn focus(&self) {
        if let Some(w) = self.window() {
            crate::raise(w);
        }
    }

    /// Take over settings another window saved, keeping changes made here.
    pub(crate) fn reload_settings(&mut self) {
        self.save();
        let Some(paths) = &self.options.paths else {
            return;
        };
        match ClientConfig::load(paths) {
            Ok(config) if config != self.config => {
                self.config_base = config.clone();
                self.config = config;
                self.sync();
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("cannot read settings: {e:#}"),
        }
    }

    fn new(
        session: Session,
        endpoint: quinn::Endpoint,
        context: Context,
        options: ViewerOptions,
        timeline: crate::timeline::Timeline,
    ) -> Self {
        let egui_ctx = egui::Context::default();
        crate::theme::style(&egui_ctx);
        Self {
            wake: None,
            exit: None,
            saved: false,
            wants_launcher: false,
            _awake: crate::nap::begin("Showing a remote desktop"),
            prepared: None,
            timeline,
            session_started: Instant::now(),
            frame_pending: Default::default(),
            occluded: false,
            next_picture: None,
            #[cfg(target_os = "macos")]
            raw_mouse: Some(raw_mouse(&session)),
            session,
            endpoint,
            context,
            reconnect: None,
            stalled: None,
            sleep: Default::default(),
            host_name: String::new(),
            gfx: None,
            egui_ctx,
            surface: None,
            sized_window: false,
            sent_resolution: options.settings.resolution,
            sent_scale: None,
            shapes: HashMap::new(),
            os_cursors: HashMap::new(),
            cursor_scale: 1.0,
            egui_cursors: HashMap::new(),
            host_cursor: None,
            applied: None,
            grabbed: false,
            // Debugging aid for screenshots.
            menu_open: std::env::var_os("ORIEL_DEBUG_MENU").is_some(),
            quick_menu_open: false,
            in_force: options.config.effective(Some(&options.target)),
            shortcuts: options.config.bindings(),
            config: options.config.clone(),
            config_dirty: false,
            config_base: options.config.clone(),
            panel: crate::settings_ui::Panel::new(true),
            focused: false,
            modifiers: ModifiersState::empty(),
            keys_down: HashSet::new(),
            keys_held_sent: Instant::now(),
            buttons_down: HashSet::new(),
            pointer: None,
            last_move: None,
            // Debugging aid: ORIEL_DEBUG_ZOOM=2 starts zoomed in.
            sticky: [false; 4],
            view: crate::touch::View {
                zoom: std::env::var("ORIEL_DEBUG_ZOOM")
                    .ok()
                    .and_then(|z| z.parse::<f32>().ok())
                    .map_or(1.0, |z| z.clamp(1.0, crate::touch::MAX_ZOOM)),
                offset: (0.0, 0.0),
            },
            gestures: crate::touch::Gestures::new(
                24.0,
                crate::touch::Scheme::parse(&options.config.effective(Some(&options.target)).touch),
            ),
            touch_time: None,
            button_touches: HashMap::new(),
            touch_pointer: None,
            touch_ui: Default::default(),
            pointer_over_ui: false,
            wheel_px: (0.0, 0.0),
            motion: (0.0, 0.0),
            notices: Vec::new(),
            host_health: None,
            diagnostics: Default::default(),
            diagnosed: Instant::now(),
            other_protocol: None,
            underruns: 0,
            buffer_ms: None,
            last_shown: None,
            shown_jitter_ms: 0.0,
            closed: None,
            // No frames come without a picture: count from the start.
            first_frame: options
                .config
                .effective(Some(&options.target))
                .input_only
                .then(Instant::now),
            frames_presented: 0,
            latency_ms: 0.0,
            screenshot_taken: false,
            clipboard_last: None,
            clipboard_polled: Instant::now(),
            displays: Vec::new(),
            display: options.settings.display,
            shortcuts_inhibited: false,
            host_codecs: Vec::new(),
            audio_devices: Vec::new(),
            virtual_ok: false,
            menu_pos: None,
            menu_placed: false,
            menu_window: None,
            menu_generation: 0,
            #[cfg(windows)]
            key_hook: None,
            options,
        }
    }

    fn adopt_host(&mut self, host: HostInfo) {
        self.host_name = host.name;
        self.displays = host.displays;
        self.host_codecs = host.codecs;
        self.audio_devices = host.audio_devices;
        self.virtual_ok = host.virtual_display;
        self.other_protocol =
            (host.protocol != oriel_proto::PROTOCOL_VERSION).then_some(host.protocol);
    }

    /// What to ask for in a new session that continues this one.
    fn next_options(&self) -> ViewerOptions {
        let mut options = ViewerOptions::from_config(
            &self.options.target,
            self.config.clone(),
            self.options.paths.clone(),
        );
        options.settings.display = self.display;
        options.hardware_decode = self.options.hardware_decode;
        // The command line can name codecs the settings cannot.
        let chosen = self.options.config.effective(Some(&self.options.target));
        if chosen.codec == self.in_force.codec {
            options.settings.codecs = self.options.settings.codecs.clone();
            options.settings.auto_codec = self.options.settings.auto_codec;
        }
        options.screenshot = self.options.screenshot.clone();
        options.fit_screen(self.screen().as_ref());
        options
    }

    /// The picture is dimmed, and input stays here.
    fn offline(&self) -> bool {
        self.reconnect.is_some() || self.stalled.is_some()
    }

    /// Notice a dead link before the connection times out: right after this
    /// computer slept, or when neither answers nor pictures arrive. It may
    /// still come back by itself.
    fn check_link(&mut self) {
        self.sleep.check();
        if self.reconnect.is_some() {
            return;
        }
        let pong = *self.session.last_pong.lock();
        let quiet = |at: Instant| at.elapsed() >= crate::diagnostics::STALLED;
        let stalled = self.sleep.woke_since(pong)
            || (quiet(pong) && self.last_shown.is_none_or(|(at, _)| quiet(at)));
        if stalled == self.stalled.is_some() {
            return;
        }
        if stalled {
            tracing::info!("no answer from the host");
            self.release_all();
            self.stalled = Some(Instant::now());
        } else {
            self.stalled = None;
            self.diagnostics.clear(crate::diagnostics::Issue::Stalled);
        }
        self.update_cursor();
        self.request_redraw();
    }

    /// The connection was lost: keep the last picture and connect again.
    fn start_reconnecting(&mut self) {
        // Nothing to hear or say meanwhile; the devices open again with
        // the next session.
        let _ = self.session.set_speaker(None);
        let _ = self.session.set_microphone(false, None);
        let since = self.stalled.take().unwrap_or_else(Instant::now);
        self.reconnect = Some(Reconnect::new(since));
        self.update_cursor();
        self.request_redraw();
    }

    /// Work on a lost connection; carry on with a new one once it is there.
    fn poll_reconnect(&mut self) {
        let Some(r) = &mut self.reconnect else { return };
        if r.overdue() {
            self.finish_reconnecting();
            return;
        }
        let c = &self.context;
        if let Some(connected) = r.poll(&c.rt, &c.paths, &self.options.target, &c.sink) {
            self.resume(connected);
        }
    }

    /// Continue in this window with a new connection to the same host.
    fn resume(&mut self, connected: connection::Connected) {
        tracing::info!(host = %connected.host_name, "reconnected");
        // The host's displays may have changed meanwhile.
        if !connected
            .displays
            .iter()
            .any(|d| Some(d.id) == self.display)
        {
            self.display = None;
        }
        self.options = self.next_options();
        self.session = start_session(
            &self.context.rt,
            connected.conn,
            connected.ctl,
            connected.started,
            interop(self.gfx.as_ref().map(|g| &g.renderer)),
            &self.options,
            self.context.sink.clone(),
        );
        self.endpoint = connected.endpoint;
        self.timeline = connected.timeline;
        self.session_started = Instant::now();
        self.adopt_host(HostInfo {
            name: connected.host_name,
            displays: connected.displays,
            codecs: connected.codecs,
            audio_devices: connected.audio_devices,
            virtual_display: connected.virtual_display,
            protocol: connected.host_protocol,
        });
        self.session
            .focused
            .store(self.focused, std::sync::atomic::Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        {
            self.raw_mouse = Some(raw_mouse(&self.session));
        }
        // Cursor ids belong to a session.
        self.shapes.clear();
        self.os_cursors.clear();
        self.egui_cursors.clear();
        self.host_cursor = None;
        self.touch_pointer = None;
        self.applied = None;
        self.last_move = None;
        self.sent_resolution = self.options.settings.resolution;
        self.sent_scale = None;
        self.host_health = None;
        self.underruns = 0;
        self.last_shown = None;
        self.diagnostics.clear(crate::diagnostics::Issue::Stalled);
        self.diagnosed = Instant::now();
        match &mut self.reconnect {
            Some(r) if !self.in_force.input_only => r.restored(),
            _ => self.finish_reconnecting(),
        }
        self.request_redraw();
    }

    /// The window is live again.
    fn finish_reconnecting(&mut self) {
        self.reconnect = None;
        self.update_cursor();
        self.request_redraw();
    }

    fn window(&self) -> Option<&Arc<Window>> {
        self.gfx.as_ref().map(|g| &g.window)
    }

    fn request_redraw(&self) {
        if let Some(w) = self.window() {
            w.request_redraw();
        }
    }

    /// Is input currently going to the host? The menu does not stop it:
    /// the pointer goes to the host when not over the menu, and keys (see
    /// `keys_to_host`).
    fn forwarding(&self) -> bool {
        self.closed.is_none() && !self.offline() && self.focused
    }

    /// Keys go to the host except while the menu records a shortcut (it
    /// has no text fields) or the quick actions show.
    fn keys_to_host(&self) -> bool {
        self.forwarding() && !(self.menu_open && self.panel.is_recording()) && !self.quick_menu_open
    }

    /// The pointer is over the menu or the menu button.
    fn over_ui(&self) -> bool {
        self.egui_ctx.is_pointer_over_egui()
    }

    /// Capture the pointer and shortcuts for the host (not while the menu
    /// or the quick actions are open, so they can be used, and Alt+Tab
    /// reaches this computer).
    fn captured(&self) -> bool {
        self.forwarding() && !self.menu_open && !self.quick_menu_open
    }

    fn relative(&self) -> bool {
        let wanted = match self.in_force.mouse_mode() {
            MouseMode::Auto => self.host_cursor.is_some_and(|c| c.captured),
            MouseMode::Absolute => false,
            MouseMode::Relative => true,
        };
        wanted && self.captured()
    }

    fn viewport(&self) -> Option<Viewport> {
        let gfx = self.gfx.as_ref()?;
        let video = self
            .surface
            .as_ref()
            .map(|s| (s.width, s.height))
            .or(gfx.renderer.video.size())?;
        let window = self.video_area()?;
        Some(
            self.view
                .apply(letterbox(window, video), (window.0 as f32, window.1 as f32)),
        )
    }

    /// The window area the picture fits into: above the soft keyboard and
    /// the touch controls that stay.
    fn video_area(&self) -> Option<(u32, u32)> {
        let gfx = self.gfx.as_ref()?;
        #[allow(unused_mut)]
        let mut size = (gfx.renderer.config.width, gfx.renderer.config.height);
        #[cfg(target_os = "android")]
        {
            let keyboard = crate::android::insets().keyboard as u32;
            let controls = touch_layout(&self.egui_ctx).reserved * self.egui_ctx.pixels_per_point();
            size.1 = size.1.saturating_sub(keyboard.max(controls as u32)).max(1);
        }
        Some(size)
    }

    fn set_focused(&mut self, focused: bool) {
        tracing::debug!(focused, "window focus");
        self.focused = focused;
        self.session
            .focused
            .store(focused, std::sync::atomic::Ordering::Relaxed);
        if !focused {
            self.gestures.stop_fling();
            self.release_all();
        }
        self.update_cursor();
    }

    /// Press `keys` together with the latched modifiers and let go, then
    /// release the latch.
    fn tap_keys(&mut self, keys: &[u16]) {
        let latched = self.sticky.iter().any(|on| *on);
        let mut all: Vec<u16> = STICKY
            .iter()
            .zip(self.sticky)
            .filter(|((_, m), on)| *on && !keys.contains(m))
            .map(|((_, m), _)| *m)
            .collect();
        all.extend(keys);
        // Windows takes this one only as a request of its own.
        let held = |i: usize| all.contains(&STICKY[i].1);
        if held(0) && held(1) && all.contains(&oriel_proto::keys::DELETE) {
            self.session.input(InputEvent::SecureAttention);
        } else {
            for &usage in &all {
                self.session.input(InputEvent::Key { usage, down: true });
            }
            for &usage in all.iter().rev() {
                self.session.input(InputEvent::Key { usage, down: false });
            }
        }
        if latched {
            self.sticky = [false; 4];
            self.request_redraw();
        }
    }

    /// Touch screens (see `crate::touch`): gestures become mouse input, two
    /// fingers zoom and pan the picture.
    fn handle_touch(&mut self, t: winit::event::Touch) {
        use winit::event::TouchPhase;
        let pos = (t.location.x as f32, t.location.y as f32);
        let now = self.touch_time.take().unwrap_or_else(Instant::now);
        let ended = matches!(t.phase, TouchPhase::Ended | TouchPhase::Cancelled);
        if t.phase == TouchPhase::Started
            && let Some(button) = self.button_at(pos)
        {
            self.gestures.stop_fling();
            self.button_touches.insert(t.id, button);
            self.press_on_screen(button, true);
            return;
        }
        if self.button_touches.contains_key(&t.id) {
            if ended && let Some(button) = self.button_touches.remove(&t.id) {
                self.press_on_screen(button, false);
            }
            return;
        }
        // A touch that starts on the menu button, a warning or the menu
        // belongs to them.
        if t.phase == TouchPhase::Started
            && !self.gestures.active()
            && (self.menu_open || self.ui_at(pos))
        {
            self.gestures.stop_fling();
            self.touch_ui.insert(t.id);
        }
        if self.touch_ui.contains(&t.id) {
            if ended {
                self.touch_ui.remove(&t.id);
            }
            return;
        }
        let actions = match t.phase {
            TouchPhase::Started => self.gestures.down(t.id, pos, now),
            TouchPhase::Moved => self.gestures.moved(t.id, pos, now),
            TouchPhase::Ended => self.gestures.up(t.id, now),
            TouchPhase::Cancelled => self.gestures.cancel(),
        };
        self.apply_touch(actions);
    }

    /// The overlay has something at `pos` (window pixels). egui itself only
    /// follows the first finger.
    fn ui_at(&self, pos: (f32, f32)) -> bool {
        let pos = egui::pos2(pos.0, pos.1) / self.egui_ctx.pixels_per_point();
        self.egui_ctx
            .layer_id_at(pos)
            .is_some_and(|l| l.order != egui::Order::Background)
    }

    /// The mouse button shown on the screen at `pos` (window pixels).
    fn button_at(&self, pos: (f32, f32)) -> Option<MouseButton> {
        if self.menu_open || self.quick_menu_open {
            return None;
        }
        let pos = egui::pos2(pos.0, pos.1) / self.egui_ctx.pixels_per_point();
        let rects = touch_layout(&self.egui_ctx).buttons?;
        let i = rects.iter().position(|r| r.contains(pos))?;
        Some(SCREEN_BUTTONS[i].1)
    }

    fn press_on_screen(&mut self, button: MouseButton, down: bool) {
        self.gestures.set_steady(!self.button_touches.is_empty());
        self.request_redraw();
        if down && !self.forwarding() {
            return;
        }
        if down {
            // A tap may still hold it.
            if !self.buttons_down.insert(button) {
                self.session.input(InputEvent::MouseButton {
                    button,
                    down: false,
                });
            }
        } else if self.button_touches.values().any(|b| *b == button)
            || !self.buttons_down.remove(&button)
        {
            return;
        }
        self.session.input(InputEvent::MouseButton { button, down });
    }

    /// Touchpad scheme: where the pointer is, in surface pixels. Ours while
    /// it is being moved, else the host's (whose own mouse or programs may
    /// have moved it since).
    fn touchpad_pointer(&self) -> Option<(f32, f32)> {
        if self.gestures.scheme() != crate::touch::Scheme::Touchpad {
            return None;
        }
        let surface = self.surface.as_ref()?;
        if let Some((pos, at)) = self.touch_pointer
            && (self.gestures.active()
                || at.elapsed() < POINTER_SETTLES
                || !self.host_cursor.is_some_and(|c| c.visible))
        {
            return Some(pos);
        }
        Some(match self.host_cursor {
            Some(c) if c.visible => (c.x as f32, c.y as f32),
            _ => (surface.width as f32 / 2.0, surface.height as f32 / 2.0),
        })
    }

    /// Touchpad scheme: move the pointer by finger motion (window pixels).
    fn move_pointer(&mut self, moved: (f32, f32), speed: f32) {
        if !self.forwarding() {
            return;
        }
        let ppp = self.egui_ctx.pixels_per_point().max(0.1);
        let game = self.host_cursor.is_some_and(|c| c.captured);
        // Games want motion as it is.
        let gain = if game {
            1.0
        } else {
            crate::touch::gain(speed / ppp)
        } * self.in_force.touchpad_speed;
        if self.relative() {
            // A mouse's units are about points.
            self.motion.0 += f64::from(moved.0 * gain / ppp * 2.0);
            self.motion.1 += f64::from(moved.1 * gain / ppp * 2.0);
            self.send_motion();
            return;
        }
        let (Some((x, y)), Some(vp), Some(window), Some(surface)) = (
            self.touchpad_pointer(),
            self.viewport(),
            self.video_area(),
            self.surface.as_ref(),
        ) else {
            return;
        };
        // As far on this screen as the finger moved, so zooming in makes
        // it more precise.
        let (w, h) = (surface.width as f32, surface.height as f32);
        let pos = (
            (x + moved.0 * gain * w / vp.w).clamp(0.0, w - 1.0),
            (y + moved.1 * gain * h / vp.h).clamp(0.0, h - 1.0),
        );
        let id = surface.id;
        let fit = letterbox(window, (surface.width, surface.height));
        self.view.reveal(
            fit,
            (window.0 as f32, window.1 as f32),
            (pos.0 / w, pos.1 / h),
        );
        self.touch_pointer = Some((pos, Instant::now()));
        let (x, y) = (pos.0 as i32, pos.1 as i32);
        if self.last_move != Some((x, y)) {
            self.last_move = Some((x, y));
            self.session
                .input(InputEvent::MouseMove { surface: id, x, y });
        }
        self.request_redraw();
    }

    /// Send the whole units of `motion`, keeping the rest.
    fn send_motion(&mut self) {
        let (dx, dy) = (self.motion.0.trunc(), self.motion.1.trunc());
        self.motion.0 -= dx;
        self.motion.1 -= dy;
        if dx != 0.0 || dy != 0.0 {
            self.session.input(InputEvent::MouseMotion {
                dx: dx as i32,
                dy: dy as i32,
            });
        }
    }

    fn apply_touch(&mut self, actions: Vec<crate::touch::Action>) {
        use crate::touch::Action as A;
        for action in actions {
            match action {
                A::MoveTo(x, y) => {
                    if !self.forwarding() {
                        continue;
                    }
                    if let Some((x, y)) = self.to_surface(PhysicalPosition::new(x as f64, y as f64))
                    {
                        self.last_move = Some((x, y));
                        self.session.input(InputEvent::MouseMove {
                            surface: self.surface.as_ref().map_or(0, |s| s.id),
                            x,
                            y,
                        });
                    }
                }
                A::MoveBy { moved, speed } => self.move_pointer(moved, speed),
                A::Haptic =>
                {
                    #[cfg(target_os = "android")]
                    if self.forwarding() {
                        crate::android::haptic();
                    }
                }
                A::Button(button, down) => {
                    if !self.forwarding() || self.button_touches.values().any(|b| *b == button) {
                        continue;
                    }
                    if down {
                        self.buttons_down.insert(button);
                    } else if !self.buttons_down.remove(&button) {
                        continue;
                    }
                    self.session.input(InputEvent::MouseButton { button, down });
                }
                A::Scroll(dx, dy) => self.send_wheel(MouseScrollDelta::PixelDelta(
                    PhysicalPosition::new(dx as f64, dy as f64),
                )),
                A::Pinch { mid, moved, scale } => {
                    let Some(window) = self.video_area() else {
                        continue;
                    };
                    let Some(surface) = &self.surface else {
                        continue;
                    };
                    let fit = letterbox(window, (surface.width, surface.height));
                    // The touchpad zooms where the pointer is.
                    let (mid, moved) = match (self.touchpad_pointer(), self.viewport()) {
                        (Some((x, y)), Some(vp)) => (
                            (
                                vp.x + x / surface.width as f32 * vp.w,
                                vp.y + y / surface.height as f32 * vp.h,
                            ),
                            (0.0, 0.0),
                        ),
                        _ => (mid, moved),
                    };
                    let was_zoomed = self.view.zoomed();
                    let rest =
                        self.view
                            .pinch(fit, (window.0 as f32, window.1 as f32), mid, moved, scale);
                    // With the whole picture in view, two fingers scroll.
                    if !was_zoomed && !self.view.zoomed() && (scale - 1.0).abs() < 0.02 {
                        self.send_wheel(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                            rest.0 as f64,
                            rest.1 as f64,
                        )));
                    }
                    self.request_redraw();
                }
            }
        }
    }

    fn to_surface(&self, p: PhysicalPosition<f64>) -> Option<(i32, i32)> {
        let surface = self.surface.as_ref()?;
        let vp = self.viewport()?;
        let x = (p.x as f32 - vp.x) * surface.width as f32 / vp.w;
        let y = (p.y as f32 - vp.y) * surface.height as f32 / vp.h;
        Some((
            (x.floor() as i32).clamp(0, surface.width as i32 - 1),
            (y.floor() as i32).clamp(0, surface.height as i32 - 1),
        ))
    }

    fn release_all(&mut self) {
        if !self.keys_down.is_empty() || !self.buttons_down.is_empty() {
            self.session.input(InputEvent::ReleaseAll);
        }
        self.keys_down.clear();
        self.buttons_down.clear();
        self.button_touches.clear();
        self.gestures.set_steady(false);
    }

    /// Release modifiers whose release never arrived: macOS keeps it to
    /// itself while it handles a shortcut of its own (Cmd+Ctrl+Shift+4
    /// selects a part of the screen), without taking the focus away. The
    /// next event of any kind tells, before it is handled itself.
    fn release_lost_modifiers(&mut self) {
        for usage in lost_modifiers(&self.keys_down, self.modifiers) {
            tracing::debug!(usage, "releasing a modifier let go unseen");
            self.send_key(usage, false);
        }
    }

    fn set_menu(&mut self, open: bool) {
        if self.menu_open == open {
            return;
        }
        self.menu_open = open;
        self.menu_placed = false;
        self.gestures.stop_fling();
        self.release_all();
        self.update_cursor();
        self.request_redraw();
    }

    fn update_cursor(&mut self) {
        #[cfg(windows)]
        if let Some(hook) = &self.key_hook {
            hook.set_active(self.captured());
        }
        #[cfg(target_os = "linux")]
        {
            let forwarding = self.captured();
            if let Some(i) = self.gfx.as_mut().and_then(|g| g.inhibitor.as_mut()) {
                i.set(forwarding);
            }
        }
        let relative = self.relative();
        let Some(window) = self.window().cloned() else {
            return;
        };
        if relative != self.grabbed {
            #[cfg(target_os = "android")]
            crate::android::capture_pointer(relative);
            if relative && cfg!(target_os = "android") {
                self.motion = (0.0, 0.0);
            } else if relative {
                let locked = window
                    .set_cursor_grab(CursorGrabMode::Locked)
                    .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined));
                if let Err(e) = locked {
                    tracing::warn!("cannot capture the pointer: {e}");
                }
                self.motion = (0.0, 0.0);
            } else {
                let _ = window.set_cursor_grab(CursorGrabMode::None);
            }
            #[cfg(target_os = "macos")]
            if let Some(raw) = &self.raw_mouse {
                raw.set_enabled(relative);
            }
            self.grabbed = relative;
        }
        let host_visible = self.host_cursor.is_none_or(|c| c.visible);
        let wanted = if relative {
            AppliedCursor::Hidden
        } else if self.pointer_over_ui || self.closed.is_some() || self.offline() {
            AppliedCursor::Default
        } else if !host_visible {
            AppliedCursor::Hidden
        } else {
            match self.host_cursor.map(|c| c.shape) {
                Some(id) if self.os_cursors.contains_key(&id) => AppliedCursor::Remote(id),
                _ => AppliedCursor::Default,
            }
        };
        if self.applied == Some(wanted) {
            return;
        }
        #[cfg(target_os = "android")]
        {
            use crate::android::{Pointer, set_pointer};
            match wanted {
                AppliedCursor::Hidden => set_pointer(Pointer::Hidden),
                AppliedCursor::Default => set_pointer(Pointer::System),
                AppliedCursor::Remote(id) => match self.shapes.get(&id) {
                    Some(s) => set_pointer(Pointer::Shape(&s.resized(self.cursor_scale))),
                    None => set_pointer(Pointer::System),
                },
            }
        }
        match wanted {
            AppliedCursor::Hidden => window.set_cursor_visible(false),
            AppliedCursor::Default => {
                window.set_cursor(CursorIcon::Default);
                window.set_cursor_visible(true);
            }
            AppliedCursor::Remote(id) => {
                window.set_cursor(self.os_cursors[&id].clone());
                window.set_cursor_visible(true);
            }
        }
        self.applied = Some(wanted);
    }

    /// A host cursor for this window, scaled like the picture.
    fn os_cursor(&self, event_loop: &ActiveEventLoop, shape: &CursorShape) -> Option<CustomCursor> {
        let scaled;
        let shape = if (self.cursor_scale - 1.0).abs() < 0.02 {
            shape
        } else {
            scaled = shape.resized(self.cursor_scale);
            &scaled
        };
        match CustomCursor::from_rgba(
            shape.rgba.clone(),
            shape.width as u16,
            shape.height as u16,
            shape.hotspot_x as u16,
            shape.hotspot_y as u16,
        ) {
            Ok(source) => Some(event_loop.create_custom_cursor(source)),
            Err(e) => {
                tracing::debug!("cursor image rejected: {e}");
                None
            }
        }
    }

    /// Follow the picture's scale (window size, host resolution, zoom).
    fn rescale_cursors(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(vp), Some(surface), Some(window)) =
            (self.viewport(), self.surface.as_ref(), self.window())
        else {
            return;
        };
        // Cursor images are in physical pixels, but in points on macOS.
        let per_pixel = if cfg!(target_os = "macos") {
            window.scale_factor() as f32
        } else {
            1.0
        };
        let mut scale = (vp.w / surface.width.max(1) as f32 / per_pixel).clamp(0.25, 4.0);
        // As big as the one drawn for touches.
        if cfg!(target_os = "android") {
            scale = scale.max(self.egui_ctx.pixels_per_point() * 0.75);
        }
        if (scale - self.cursor_scale).abs() < 0.02 * self.cursor_scale {
            return;
        }
        self.cursor_scale = scale;
        let shapes: Vec<_> = self.shapes.values().cloned().collect();
        self.os_cursors = shapes
            .iter()
            .filter_map(|s| Some((s.id, self.os_cursor(event_loop, s)?)))
            .collect();
        self.applied = None;
        self.update_cursor();
    }

    fn handle_host(&mut self, event_loop: &ActiveEventLoop, msg: HostMsg) {
        match msg {
            HostMsg::SurfaceStarted(info) => {
                tracing::info!(?info, "surface started");
                self.timeline.mark("surface");
                self.surface = Some(info);
                self.touch_pointer = None;
                self.fit_window();
            }
            HostMsg::SurfaceEnded { .. } => self.surface = None,
            HostMsg::CursorShape(shape) => {
                if let Some(cursor) = self.os_cursor(event_loop, &shape) {
                    self.os_cursors.insert(shape.id, cursor);
                }
                self.shapes.insert(shape.id, shape);
                self.applied = None;
                self.update_cursor();
            }
            HostMsg::CursorState(state) => {
                self.host_cursor = Some(state);
                self.update_cursor();
                self.request_redraw();
            }
            HostMsg::Health(health) => self.host_health = Some((health, Instant::now())),
            // Remembered for the settings, which hide what does not apply.
            HostMsg::Platform { os } => {
                let prefs = self.config.host_mut(&self.options.target);
                if prefs.platform.as_deref() != Some(os.as_str()) {
                    prefs.platform = Some(os);
                    self.config_dirty = true;
                }
            }
            HostMsg::Notice { text } => {
                tracing::info!("host: {text}");
                self.notices.push((text, Instant::now()));
                self.request_redraw();
            }
            HostMsg::Rejected { reason } => self.closed = Some(reason),
            HostMsg::Clipboard { text } => {
                #[cfg(target_os = "android")]
                crate::android::set_clipboard_text(&text);
                #[cfg(not(target_os = "android"))]
                if let Some(gfx) = &mut self.gfx {
                    let _lock = oriel_clipboard::lock();
                    gfx.clipboard.set_text(text.clone());
                }
                self.clipboard_last = Some(text);
            }
            _ => {}
        }
    }

    /// Size the window to the remote surface the first time we learn it.
    fn fit_window(&mut self) {
        // The window stays as it is when the stream follows the screen.
        if self.sized_window
            || self.in_force.fullscreen
            || matches!(self.in_force.resolution, Resolution::Client(_))
        {
            return;
        }
        let (Some(window), Some(surface)) = (self.window(), self.surface.as_ref()) else {
            return;
        };
        let (mut w, mut h) = (surface.width as f64, surface.height as f64);
        if let Some(monitor) = window.current_monitor() {
            let m = monitor.size();
            let scale = ((m.width as f64 * 0.9) / w)
                .min((m.height as f64 * 0.9) / h)
                .min(1.0);
            w *= scale;
            h *= scale;
        }
        let size = PhysicalSize::new(w.round() as u32, h.round() as u32);
        // Applied immediately on some platforms (Wayland), without a Resized
        // event.
        if let Some(size) = window.request_inner_size(size)
            && let Some(gfx) = &mut self.gfx
        {
            gfx.renderer.resize(size.width, size.height);
            gfx.window.request_redraw();
        }
        // A host may show the screen as it is first, then switch to the size
        // asked for: fit the window to that one too.
        let asked = self
            .options
            .settings
            .virtual_display
            .map(|m| (m.width, m.height))
            .or(self.options.settings.resolution);
        let switching = asked.is_some_and(|size| {
            self.surface
                .as_ref()
                .is_some_and(|s| (s.width, s.height) != size)
        }) && self.session_started.elapsed() < SWITCH_WITHIN;
        self.sized_window = !switching;
    }

    /// Android's Back opens (or closes) the menu.
    fn back(&mut self) {
        self.set_menu(!self.menu_open);
    }

    fn handle_key(&mut self, event: &KeyEvent) {
        // Android's Back opens (or closes) the menu.
        if is_back(event) {
            if event.state == ElementState::Pressed && !event.repeat {
                self.back();
            }
            return;
        }
        let PhysicalKey::Code(code) = event.physical_key else {
            return;
        };
        let pressed = event.state == ElementState::Pressed;
        if pressed && let Some(command) = self.shortcuts.find(self.modifiers, code) {
            if !event.repeat {
                self.run_command(command);
            }
            return;
        }
        // Esc closes the menu, like a dialog, unless it cancels recording a
        // shortcut or closes a drop-down first.
        if pressed
            && self.menu_open
            && code == winit::keyboard::KeyCode::Escape
            && self.modifiers.is_empty()
            && !self.panel.is_recording()
            && !self.egui_ctx.any_popup_open()
        {
            if !event.repeat {
                self.set_menu(false);
            }
            return;
        }
        if event.repeat {
            return;
        }
        if let Some(usage) = crate::keymap::physical_usage(event.physical_key) {
            self.send_key(usage, pressed);
        }
    }

    /// A key of this computer's keyboard, for the host.
    fn send_key(&mut self, usage: u16, pressed: bool) {
        // A key the host has down is released whatever happened since.
        if pressed && !self.keys_to_host() {
            return;
        }
        if pressed {
            self.keys_down.insert(usage);
        } else if !self.keys_down.remove(&usage) {
            // Pressed before the menu closed or focus arrived.
            return;
        }
        self.session.input(InputEvent::Key {
            usage,
            down: pressed,
        });
    }

    /// Input from Android's activity, which winit does not deliver.
    #[cfg(target_os = "android")]
    fn handle_input(&mut self, event_loop: &ActiveEventLoop, input: crate::android::Input) {
        use crate::android::Input;
        let Some(id) = self.window().map(|w| w.id()) else {
            return;
        };
        match input {
            Input::Touch(touch, at) => {
                // The mouse pointer is gone while touching.
                self.pointer = None;
                self.touch_time = Some(at);
                self.window_event(event_loop, id, WindowEvent::Touch(touch));
            }
            // Here it does what Back does.
            Input::Window(event)
                if crate::android::is_mouse_back(&event)
                    && (self.menu_open || self.quick_menu_open || !self.forwarding()) =>
            {
                self.back();
            }
            Input::Window(event) => {
                if matches!(event, WindowEvent::CursorMoved { .. }) {
                    self.touch_pointer = None;
                }
                self.window_event(event_loop, id, event);
            }
            Input::Motion(dx, dy) => {
                if self.relative() {
                    self.motion.0 += dx;
                    self.motion.1 += dy;
                    self.send_motion();
                }
            }
            Input::Key(key) => self.handle_hardware_key(key),
            Input::Microphone(granted) => {
                if !self.in_force.microphone {
                    return;
                }
                let result = if granted {
                    self.session
                        .set_microphone(true, self.in_force.microphone_device.clone())
                } else {
                    Err(anyhow::anyhow!("allow it in Android's settings"))
                };
                if let Err(e) = result {
                    self.notices
                        .push((format!("Microphone unavailable: {e:#}"), Instant::now()));
                    self.request_redraw();
                }
            }
        }
    }

    /// A key of a physical keyboard.
    #[cfg(target_os = "android")]
    fn handle_hardware_key(&mut self, key: crate::android::HardwareKey) {
        self.modifiers = key.modifiers;
        let typing = self.egui_ctx.text_edit_focused();
        // The menu's keys. While they go to the host, Tab and Space would
        // otherwise press the controls on the screen.
        if (typing || self.menu_open || self.quick_menu_open || !key.down)
            && let Some(gfx) = &mut self.gfx
        {
            key.feed_egui(gfx.egui.egui_input_mut());
            gfx.window.request_redraw();
        }
        if typing {
            return;
        }
        if key.down {
            self.gestures.stop_fling();
            let m = key.modifiers;
            let held = [
                (m.control_key(), oriel_proto::keys::CONTROL_LEFT),
                (m.alt_key(), oriel_proto::keys::ALT_LEFT),
                (m.shift_key(), oriel_proto::keys::SHIFT_LEFT),
                (m.super_key(), oriel_proto::keys::META_LEFT),
            ]
            .into_iter()
            .filter_map(|(on, usage)| on.then_some(usage))
            .collect();
            if let Some(command) = self.shortcuts.find_hid(&held, key.usage) {
                if !key.repeat {
                    self.run_command(command);
                }
                return;
            }
            // As in `handle_key`.
            if self.menu_open
                && key.usage == oriel_proto::keys::ESCAPE
                && m.is_empty()
                && !self.panel.is_recording()
                && !self.egui_ctx.any_popup_open()
            {
                if !key.repeat {
                    self.set_menu(false);
                }
                return;
            }
        }
        if !key.repeat {
            self.send_key(key.usage, key.down);
        }
    }

    /// Text and keys from Android's soft keyboard.
    #[cfg(target_os = "android")]
    fn handle_platform(&mut self) {
        use crate::android::TextInput;
        // A text field in the menu has it (see `draw`).
        if self.egui_ctx.text_edit_focused() {
            return;
        }
        let input = crate::android::take_input();
        if !self.forwarding() {
            return;
        }
        let tap = |s: &Session, usage: u16| {
            s.input(InputEvent::Key { usage, down: true });
            s.input(InputEvent::Key { usage, down: false });
        };
        for input in input {
            match input {
                // With latched modifiers, letters go as keys (Ctrl+C).
                TextInput::Text(text) if self.sticky.iter().any(|m| *m) => {
                    for c in text.chars() {
                        match ascii_usage(c) {
                            Some(usage) => self.tap_keys(&[usage]),
                            None => self.session.input(InputEvent::Text {
                                text: c.to_string(),
                            }),
                        }
                    }
                }
                TextInput::Text(text) => self.session.input(InputEvent::Text { text }),
                TextInput::Delete { before, after } => {
                    for _ in 0..before.min(256) {
                        tap(&self.session, oriel_proto::keys::BACKSPACE);
                    }
                    for _ in 0..after.min(256) {
                        tap(&self.session, 0x4C);
                    }
                }
                TextInput::Key { code, down, .. } => {
                    if let Some(usage) = crate::android::hid_usage(code) {
                        self.session.input(InputEvent::Key { usage, down });
                    }
                }
            }
        }
    }

    /// Keys taken by the Windows keyboard hook while forwarding.
    #[cfg(windows)]
    fn handle_hook_keys(&mut self) {
        let Some(hook) = &self.key_hook else { return };
        for (usage, down) in hook.drain() {
            if down
                && !self.keys_down.contains(&usage)
                && let Some(command) = self.shortcuts.find_hid(&self.keys_down, usage)
            {
                self.run_command(command);
                if command == Command::Menu {
                    break;
                }
                continue;
            }
            if down && !self.keys_to_host() {
                continue;
            }
            if down {
                if !self.keys_down.insert(usage) {
                    continue; // auto-repeat; the host repeats on its own
                }
            } else if !self.keys_down.remove(&usage) {
                continue;
            }
            self.session.input(InputEvent::Key { usage, down });
        }
    }

    fn run_command(&mut self, command: Command) {
        match command {
            Command::Menu => {
                let open = !self.menu_open;
                self.set_menu(open);
            }
            Command::Fullscreen => {
                let on = !self.in_force.fullscreen;
                self.edit(|h| h.fullscreen = Some(on));
            }
            Command::Stats => {
                let next = self.in_force.show_stats.next();
                self.edit(|h| h.show_stats = Some(next));
            }
            Command::Disconnect => self.apply(Action::Disconnect),
            Command::Computers => self.wants_launcher = true,
            Command::NextDisplay => self.cycle_display(1),
            Command::PreviousDisplay => self.cycle_display(-1),
        }
    }

    /// The screen this window is on.
    fn screen(&self) -> Option<Screen> {
        self.window()?.current_monitor().map(Screen::from)
    }

    /// The mode of the monitor this window is on.
    fn monitor_mode(&self) -> Option<VirtualMode> {
        let monitor = self.window()?.current_monitor()?;
        let size = monitor.size();
        Some(VirtualMode {
            width: size.width,
            height: size.height,
            refresh_hz: monitor
                .refresh_rate_millihertz()
                .map_or(60, |mhz| (mhz + 500) / 1000),
        })
    }

    /// Switch to the next (`step` 1) or previous (-1) host display.
    fn cycle_display(&mut self, step: isize) {
        let n = self.displays.len();
        if n < 2 {
            self.notices
                .push(("The host has only one display".into(), Instant::now()));
            self.request_redraw();
            return;
        }
        let current = self
            .display
            .or_else(|| self.displays.iter().find(|d| d.primary).map(|d| d.id));
        let i = self
            .displays
            .iter()
            .position(|d| Some(d.id) == current)
            .unwrap_or(0);
        let next = &self.displays[(i as isize + step).rem_euclid(n as isize) as usize];
        let (id, name) = (next.id, next.name.clone());
        self.notices
            .push((format!("Display: {name}"), Instant::now()));
        self.apply(Action::SelectDisplay(id));
    }

    fn handle_pointer_moved(&mut self, position: PhysicalPosition<f64>) {
        self.pointer = Some(position);
        let over_ui = self.egui_ctx.is_pointer_over_egui();
        if over_ui != self.pointer_over_ui {
            self.pointer_over_ui = over_ui;
            self.update_cursor();
        }
        if !self.forwarding() || self.relative() || over_ui {
            return;
        }
        if let Some((x, y)) = self.to_surface(position)
            && self.last_move != Some((x, y))
        {
            self.last_move = Some((x, y));
            self.session.input(InputEvent::MouseMove {
                surface: self.surface.as_ref().map_or(0, |s| s.id),
                x,
                y,
            });
        }
    }

    fn handle_button(&mut self, button: winit::event::MouseButton, state: ElementState) {
        let button = match button {
            winit::event::MouseButton::Left => MouseButton::Left,
            winit::event::MouseButton::Right => MouseButton::Right,
            winit::event::MouseButton::Middle => MouseButton::Middle,
            winit::event::MouseButton::Back => MouseButton::Back,
            winit::event::MouseButton::Forward => MouseButton::Forward,
            winit::event::MouseButton::Other(_) => return,
        };
        let down = state == ElementState::Pressed;
        if down {
            if !self.forwarding() || (!self.relative() && self.over_ui()) {
                return;
            }
            // Make sure the host's pointer is where the click happens.
            if !self.relative()
                && let Some(p) = self.pointer
            {
                self.last_move = None;
                self.handle_pointer_moved(p);
            }
            self.buttons_down.insert(button);
        } else if !self.buttons_down.remove(&button) {
            return;
        }
        self.session.input(InputEvent::MouseButton { button, down });
    }

    fn handle_wheel(&mut self, delta: MouseScrollDelta) {
        if self.relative() || !self.over_ui() {
            self.send_wheel(delta);
        }
    }

    fn send_wheel(&mut self, delta: MouseScrollDelta) {
        if !self.forwarding() {
            return;
        }
        let speed = f64::from(self.in_force.scroll_speed);
        let sign = |inverted| if inverted { -speed } else { speed };
        let (speed_x, speed_y) = (
            sign(self.in_force.invert_scroll_x),
            sign(self.in_force.invert_scroll_y),
        );
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x) * 120.0, f64::from(y) * 120.0),
            // Roughly 50 px per wheel notch.
            MouseScrollDelta::PixelDelta(p) => (p.x * 120.0 / 50.0, p.y * 120.0 / 50.0),
        };
        // Preserve fractional wheel units, including slow line-based scrolling.
        self.wheel_px.0 += x * speed_x;
        self.wheel_px.1 += y * speed_y;
        let (dx, dy) = (
            self.wheel_px.0.trunc() as i32,
            self.wheel_px.1.trunc() as i32,
        );
        self.wheel_px.0 -= f64::from(dx);
        self.wheel_px.1 -= f64::from(dy);
        if dx != 0 || dy != 0 {
            self.session.input(InputEvent::MouseWheel { dx, dy });
        }
    }

    /// The overlay shows something that changes without new frames.
    fn overlay_ticks(&self) -> bool {
        self.offline()
            || self.in_force.show_stats != StatsView::Off
            || self.menu_open
            || !self.notices.is_empty()
            || (self.in_force.warnings != "off" && !self.diagnostics.warnings().is_empty())
    }

    /// Look for problems that explain a slow stream, once a second.
    /// Ask the host for the resolution the settings want, which for "this
    /// computer's" follows the screen the window is on (and its scale).
    fn update_resolution(&mut self) {
        let screen = self.screen();
        let resolution = self
            .config
            .resolution(&self.options.target, screen.as_ref().map(|s| s.id.as_str()));
        let wanted = resolution.size(screen.as_ref().map(|s| s.size));
        if matches!(resolution, Resolution::Client(_)) && screen.is_none() {
            return;
        }
        if wanted != self.sent_resolution {
            tracing::info!(?wanted, "asking the host for a resolution");
            self.sent_resolution = wanted;
            self.sized_window = false;
            self.session
                .send(ClientMsg::SetResolution { resolution: wanted });
        }
    }

    /// Ask the host for the text size the settings want on its extra
    /// display (it knows whether it shows one).
    fn update_scale(&mut self) {
        let (Some(window), Some(screen)) = (self.window(), self.screen()) else {
            return;
        };
        let shown = match (self.sent_resolution, self.in_force.virtual_display) {
            (Some((w, _)), _) => w,
            (None, Some(mode)) => mode.width,
            (None, None) => match &self.surface {
                Some(s) => s.width,
                None => return,
            },
        };
        let wanted = self
            .in_force
            .text_size
            .percent(shown, screen.size.0, window.scale_factor());
        if wanted != self.sent_scale {
            self.sent_scale = wanted;
            if let Some(percent) = wanted {
                tracing::info!(?percent, "asking the host for a text size");
                self.session.send(ClientMsg::SetScale { percent });
            }
        }
    }

    fn diagnose(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.diagnosed) < Duration::from_secs(1) || self.closed.is_some() {
            return;
        }
        self.update_resolution();
        self.update_scale();
        let elapsed = now.duration_since(self.diagnosed).as_secs_f32();
        self.diagnosed = now;
        let (summary, codec, software, full_chroma, jitter_ms) = {
            let mut s = self.session.stats.lock();
            (
                s.summary(),
                s.codec_id,
                s.decoder.contains("(software)"),
                s.full_chroma,
                s.jitter_ms,
            )
        };
        let (buffer_ms, late) = {
            let mut q = self.session.frames.0.lock();
            let (arrived, late) = q.take_counts();
            let buffer = (q.smoothing() != crate::playout::Smoothing::Off)
                .then(|| q.delay().as_secs_f32() * 1000.0);
            (buffer, late as f32 / arrived.max(1) as f32)
        };
        self.buffer_ms = buffer_ms;
        let underruns = self.session.audio_stats().map_or(0, |a| a.underruns);
        let audio_underruns = underruns.saturating_sub(self.underruns) as f32 / elapsed.max(0.001);
        self.underruns = underruns;
        let inputs = crate::diagnostics::Inputs {
            host: self
                .host_health
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(3))
                .map(|(h, _)| h),
            since_pong: self.session.last_pong.lock().elapsed(),
            rtt_ms: self.session.rtt().as_secs_f32() * 1000.0,
            fps: summary.fps,
            decode_ms: summary.decode_ms,
            encode_ms: summary.encode_ms,
            latency_ms: if summary.fps > 0.0 {
                self.latency_ms
            } else {
                0.0
            },
            codec,
            bitrate_mbps: self.in_force.bitrate_kbps / 1000,
            pyrowave_mbps: self.in_force.pyrowave_kbps / 1000,
            software_decode: software,
            hardware_decode: self
                .session
                .hardware_decode
                .load(std::sync::atomic::Ordering::Relaxed),
            hardware_encode: self.in_force.encoding != "software",
            encoder: self.surface.as_ref().map(|s| s.encoder.clone()),
            full_chroma,
            auto_bitrate: self.in_force.auto_bitrate,
            other_protocol: self.other_protocol,
            jitter_ms,
            buffer_ms,
            late,
            audio_underruns,
        };
        // Debugging aid: pretend the network is slow, lossy and far away.
        let mut inputs = inputs;
        if std::env::var_os("ORIEL_DEBUG_BAD_NETWORK").is_some() {
            inputs.rtt_ms += 100.0;
            if let Some(h) = &mut inputs.host {
                h.loss_permille = 45;
                h.network_limited = true;
                h.sent_fps = h.wanted_fps / 2;
            }
        }
        let before = self.diagnostics.warnings();
        self.diagnostics
            .update(now, crate::diagnostics::detect(&inputs));
        let after = self.diagnostics.warnings();
        if before != after {
            for f in after
                .iter()
                .filter(|w| !before.iter().any(|b| b.issue == w.issue))
            {
                tracing::info!(issue = ?f.issue, "{}", f.detail);
            }
            self.request_redraw();
        }
    }

    /// Change this host's settings (from shortcuts) and apply them.
    fn edit(&mut self, f: impl FnOnce(&mut crate::config::HostPrefs)) {
        f(self.config.host_mut(&self.options.target));
        self.config_dirty = true;
        self.sync();
    }

    /// Save changed settings.
    pub(crate) fn save(&mut self) {
        if !std::mem::take(&mut self.config_dirty) {
            return;
        }
        if let Some(paths) = &self.options.paths {
            match self.config.save_changes(&self.config_base, paths) {
                Ok(()) => {
                    self.config_base = self.config.clone();
                    self.saved = true;
                }
                Err(e) => tracing::warn!("cannot save settings: {e:#}"),
            }
        }
    }

    /// Apply what changed in this host's settings to the running session.
    fn sync(&mut self) {
        let new = self.config.effective(Some(&self.options.target));
        self.shortcuts = self.config.bindings();
        let old = std::mem::replace(&mut self.in_force, new.clone());
        if old == new {
            return;
        }
        if old.input_only != new.input_only && self.exit.is_none() {
            // The host sets up capture (or not) when a session starts.
            let options = self.next_options();
            self.session.close();
            self.exit = Some(ViewerExit::Reconnect(Box::new(options)));
            return;
        }
        let s = &self.session;
        if old.codec != new.codec
            || old.full_chroma != new.full_chroma
            || old.encoding != new.encoding
        {
            let (codecs, auto_codec) = offered_codecs(&new.codec);
            s.send(ClientMsg::SetCodecs {
                codecs,
                auto_codec,
                full_chroma: full_chroma_codecs(new.full_chroma),
                software_encode: new.encoding == "software",
            });
        }
        if old.capture != new.capture {
            s.send(ClientMsg::SetGraphicsCapture {
                enabled: new.capture == "graphics",
            });
        }
        if old.decoding != new.decoding {
            self.options.hardware_decode = new.decoding != "software";
            s.hardware_decode.store(
                new.decoding != "software",
                std::sync::atomic::Ordering::Relaxed,
            );
            // The decoder reopens on the next frame, and asks for a
            // keyframe.
        }
        if old.bitrate_kbps != new.bitrate_kbps {
            s.send(ClientMsg::SetBitrate {
                kbps: new.bitrate_kbps,
            });
        }
        if old.playout() != new.playout() {
            s.frames.0.lock().set_smoothing(new.playout());
        }
        if old.low_latency != new.low_latency {
            s.send(ClientMsg::SetLowLatency {
                enabled: new.low_latency,
            });
            if let Some(gfx) = &mut self.gfx {
                gfx.renderer.set_low_latency(new.low_latency);
            }
        }
        if old.auto_bitrate != new.auto_bitrate {
            s.send(ClientMsg::SetAutoBitrate {
                enabled: new.auto_bitrate,
            });
        }
        if old.rate_sensitivity != new.rate_sensitivity {
            s.send(ClientMsg::SetRateSensitivity {
                sensitivity: crate::config::rate_sensitivity(&new.rate_sensitivity),
            });
        }
        if old.pyrowave_kbps != new.pyrowave_kbps {
            s.send(ClientMsg::SetPyroWaveBitrate {
                kbps: new.pyrowave_kbps,
            });
        }
        if old.max_fps != new.max_fps {
            s.send(ClientMsg::SetMaxFps { fps: new.max_fps });
        }
        if old.virtual_display != new.virtual_display {
            self.sized_window = false;
            s.send(ClientMsg::SetVirtualDisplay {
                mode: new.virtual_display,
            });
        }
        if old.audio_device != new.audio_device {
            s.send(ClientMsg::SetAudioDevice {
                id: new.audio_device.clone(),
            });
        }
        if old.audio != new.audio {
            s.send(ClientMsg::SetAudio { enabled: new.audio });
        }
        if old.audio_kbps != new.audio_kbps {
            s.send(ClientMsg::SetAudioBitrate {
                kbps: new.audio_kbps,
            });
        }
        if old.mute_host != new.mute_host {
            s.send(ClientMsg::SetMuteHost {
                enabled: new.mute_host,
            });
        }
        if old.mirror_display != new.mirror_display {
            s.send(ClientMsg::SetMirror {
                enabled: new.mirror_display,
            });
        }
        if (old.audio, &old.playback_device) != (new.audio, &new.playback_device)
            && let Err(e) = s.set_speaker(new.audio.then(|| new.playback_device.clone()))
        {
            self.notices
                .push((format!("No sound output: {e:#}"), Instant::now()));
        }
        // Android asks the user first (see `Input::Microphone`).
        #[cfg(target_os = "android")]
        let may_listen = !new.microphone || crate::android::microphone_allowed();
        #[cfg(not(target_os = "android"))]
        let may_listen = true;
        if (old.microphone, &old.microphone_device) != (new.microphone, &new.microphone_device)
            && may_listen
            && let Err(e) = s.set_microphone(new.microphone, new.microphone_device.clone())
        {
            self.notices
                .push((format!("Microphone unavailable: {e:#}"), Instant::now()));
        }
        if old.gamepads != new.gamepads {
            s.set_gamepads(new.gamepads);
        }
        if old.fullscreen != new.fullscreen
            && let Some(w) = self.window()
        {
            w.set_fullscreen(new.fullscreen.then_some(Fullscreen::Borderless(None)));
            #[cfg(target_os = "android")]
            crate::android::set_immersive(new.fullscreen);
        }
        #[cfg(target_os = "android")]
        if old.landscape != new.landscape {
            crate::android::set_landscape(new.landscape);
        }
        if old.touch != new.touch {
            let scheme = crate::touch::Scheme::parse(&new.touch);
            let actions = self.gestures.set_scheme(scheme);
            self.apply_touch(actions);
            self.touch_pointer = None;
        }
        if old.mouse != new.mouse {
            self.update_cursor();
        }
        self.update_resolution();
        self.update_scale();
        self.request_redraw();
    }

    fn draw(&mut self) {
        let mut shown = false;
        if let Some(ready) = self.session.frames.take(Instant::now()) {
            // Drops the one kept before.
            self.next_picture = Some(ready.picture);
            let now = Instant::now();
            // Capture on the host to drawing here (clock-synced), or from
            // receipt when the clocks are not synced yet.
            let latency = self
                .session
                .clock
                .lock()
                .since_capture(ready.header.capture_us, now)
                .unwrap_or_else(|| now.duration_since(ready.received));
            self.latency_ms = self.latency_ms * 0.9 + latency.as_secs_f32() * 1000.0 * 0.1;
            // How evenly frames are shown compared with how they were
            // captured (RFC 3550's jitter, on the screen).
            if let Some((shown, captured)) = self.last_shown {
                let d = (now.duration_since(shown).as_secs_f32() * 1000.0
                    - (ready.header.capture_us as f32 - captured as f32) / 1000.0)
                    .abs();
                self.shown_jitter_ms += (d - self.shown_jitter_ms) / 16.0;
            }
            self.last_shown = Some((now, ready.header.capture_us));
            if self.first_frame.is_none() {
                self.first_frame = Some(now);
            }
            self.timeline.mark_at("received", ready.received);
            self.timeline.mark_at("decoded", ready.decoded);
            shown = true;
            if self.reconnect.as_ref().is_some_and(|r| r.is_restored()) {
                self.finish_reconnecting();
            }
            self.frames_presented += 1;
        }
        if self.occluded {
            return;
        }
        if let Some(picture) = self.next_picture.take()
            && let Some(gfx) = &mut self.gfx
        {
            gfx.renderer.video.show(picture);
        }
        let viewport = self.viewport();
        let Some(gfx) = &mut self.gfx else { return };
        // Keep an undragged menu centered when the window size changes
        // (Wayland applies our own resizes without a Resized event).
        let size = gfx.window.inner_size();
        if self.menu_window != Some(size) {
            self.menu_window = Some(size);
            if self.menu_pos.is_none() {
                self.menu_placed = false;
            }
        }
        if self.menu_open && !self.menu_placed {
            self.menu_generation += 1;
        }
        #[allow(unused_mut)]
        let mut raw_input = gfx.egui.take_egui_input(&gfx.window);
        #[cfg(target_os = "android")]
        {
            raw_input.safe_area_insets =
                Some(crate::android::safe_area(gfx.window.scale_factor() as f32));
            // A text field in the menu takes the keyboard from the host.
            if self.egui_ctx.text_edit_focused() {
                crate::android::feed_egui(&self.egui_ctx, &mut raw_input);
            }
        }
        let ctx = self.egui_ctx.clone();
        let mut actions = Vec::new();
        let state = OverlayState::from(&*self);
        let live = self.live();
        let mut settings = MenuSettings {
            config: &mut self.config,
            panel: &mut self.panel,
            host: &self.options.target,
            live: &live,
        };
        let layout = touch_layout(&ctx);
        let output = ctx.run_pass(raw_input, |ctx| {
            actions = overlay(ctx, &state, &mut settings);
        });
        // egui places what grew or shrank with its size of the last pass.
        if touch_layout(&ctx) != layout {
            self.request_redraw();
        }
        if self.menu_open {
            self.menu_placed = true;
        }
        let quick = egui::Popup::is_any_open(&ctx);
        if quick != self.quick_menu_open {
            self.quick_menu_open = quick;
            self.release_all();
            self.update_cursor();
        }
        let gfx = self.gfx.as_mut().unwrap();
        if let Err(e) = gfx.renderer.render(viewport, &ctx, output) {
            tracing::error!("render failed: {e:#}");
        }
        if shown {
            self.timeline.finish();
        }
        for action in actions {
            self.apply(action);
        }
    }

    /// Send local clipboard changes to the host while the window is focused.
    fn poll_clipboard(&mut self) {
        if !self.focused
            || self.closed.is_some()
            || self.offline()
            || self.clipboard_polled.elapsed() < Duration::from_millis(500)
        {
            return;
        }
        self.clipboard_polled = Instant::now();
        let Some(gfx) = &mut self.gfx else { return };
        #[cfg(target_os = "android")]
        let text = {
            let _ = gfx;
            crate::android::clipboard_text()
        };
        #[cfg(not(target_os = "android"))]
        let text = {
            let _lock = oriel_clipboard::lock();
            gfx.clipboard.get()
        };
        let Some(text) = text else {
            return;
        };
        if text.is_empty() || self.clipboard_last.as_ref() == Some(&text) || text.len() > 1 << 20 {
            return;
        }
        self.clipboard_last = Some(text.clone());
        self.session.send(ClientMsg::Clipboard { text });
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::OpenMenu => self.set_menu(true),
            Action::ToggleKeyboard => {
                #[cfg(target_os = "android")]
                crate::android::show_keyboard(!crate::android::keyboard_shown());
            }
            Action::KeyTap(keys) => self.tap_keys(&keys),
            Action::ShowKeyRow(on) => {
                self.edit(|h| h.key_row_always = Some(on));
                self.save();
            }
            Action::Landscape(on) => {
                self.edit(|h| h.landscape = Some(on));
                self.save();
            }
            Action::ShowMouseButtons(on) => {
                self.edit(|h| h.touch_buttons = Some(on));
                self.save();
            }
            Action::ShowStats(view) => {
                self.edit(|h| h.show_stats = Some(view));
                self.save();
            }
            Action::ToggleSticky(i) => {
                self.sticky[i] = !self.sticky[i];
                self.request_redraw();
            }
            Action::ResetZoom => {
                self.view = Default::default();
                self.request_redraw();
            }
            Action::SetTouch(key) => {
                self.edit(|h| h.touch = Some(key.into()));
                self.save();
            }
            Action::DismissWarning(issue) => self.diagnostics.dismiss(issue),
            Action::Run(command) => self.run_command(command),
            Action::CloseMenu => self.set_menu(false),
            Action::SecureAttention => self.session.input(InputEvent::SecureAttention),
            Action::MoveMenuButton(pos) => {
                // Saved with the next settings change or when the session ends.
                self.config.menu_button_pos = Some(pos);
                self.config_dirty = true;
            }
            Action::MenuMoved(pos) => self.menu_pos = Some(pos),
            Action::SettingsChanged => {
                self.config_dirty = true;
                self.sync();
                self.save();
            }
            Action::SelectDisplay(id) => {
                // Streaming a physical display ends the extra display; the
                // host switches straight to the chosen one.
                self.config.host_mut(&self.options.target).virtual_display = None;
                self.in_force.virtual_display = None;
                self.config_dirty = true;
                self.display = Some(id);
                self.sized_window = false;
                self.session.send(ClientMsg::SelectDisplay { id });
            }
            Action::Disconnect => {
                self.session.close();
                self.exit.get_or_insert(ViewerExit::Back);
            }
        }
        self.request_redraw();
    }

    /// What the host offers, for the settings panel.
    fn live(&self) -> crate::settings_ui::Live {
        let display = self
            .display
            .or_else(|| self.displays.iter().find(|d| d.primary).map(|d| d.id));
        crate::settings_ui::Live {
            displays: self
                .displays
                .iter()
                .map(|d| {
                    let primary = if d.primary { ", primary" } else { "" };
                    (
                        d.id,
                        format!(
                            "{} ({}×{} @ {} Hz{primary})",
                            d.name, d.width, d.height, d.refresh_hz
                        ),
                    )
                })
                .collect(),
            display,
            virtual_ok: self.virtual_ok,
            monitor_mode: self.monitor_mode(),
            screen: self.screen().map(|s| s.id),
            modes: self
                .displays
                .iter()
                .find(|d| Some(d.id) == display)
                .map(|d| d.modes.clone())
                .unwrap_or_default(),
            host_codecs: self.host_codecs.clone(),
            audio_devices: self
                .audio_devices
                .iter()
                .map(|d| (d.id.clone(), d.name.clone()))
                .collect(),
        }
    }
}

enum Action {
    OpenMenu,
    DismissWarning(crate::diagnostics::Issue),
    ShowStats(StatsView),
    /// A command from the quick menu.
    Run(Command),
    CloseMenu,
    SecureAttention,
    SelectDisplay(u32),
    MoveMenuButton([f32; 2]),
    MenuMoved([f32; 2]),
    /// The settings panel changed the config.
    SettingsChanged,
    Disconnect,
    /// Touch screens: show or hide the soft keyboard.
    ToggleKeyboard,
    /// Press and release keys (with the latched modifiers).
    KeyTap(Vec<u16>),
    /// Show the key row without the soft keyboard too.
    ShowKeyRow(bool),
    /// Touchpad scheme: mouse buttons on the screen.
    ShowMouseButtons(bool),
    Landscape(bool),
    /// Latch a modifier (index into `STICKY`) for the next key.
    ToggleSticky(usize),
    ResetZoom,
    /// What touches do (a key of `TOUCH_SCHEMES`).
    SetTouch(&'static str),
}

/// How long after we moved the pointer the host's idea of where it is may
/// still be behind.
/// A host that shows its screen as it is first switches to the size asked
/// for within this long.
const SWITCH_WITHIN: Duration = Duration::from_secs(5);

const POINTER_SETTLES: Duration = Duration::from_millis(500);

/// The modifier keys in `down` that are up according to `state`.
fn lost_modifiers(down: &HashSet<u16>, state: ModifiersState) -> Vec<u16> {
    use oriel_proto::keys::*;
    down.iter()
        .copied()
        .filter(|&usage| match usage {
            CONTROL_LEFT | CONTROL_RIGHT => !state.control_key(),
            SHIFT_LEFT | SHIFT_RIGHT => !state.shift_key(),
            ALT_LEFT | ALT_RIGHT => !state.alt_key(),
            META_LEFT | META_RIGHT => !state.super_key(),
            _ => false,
        })
        .collect()
}

/// Modifiers the touch key row latches: label and HID usage.
const STICKY: [(&str, u16); 4] = [
    ("Ctrl", 0xE0),
    ("Alt", 0xE2),
    ("Shift", 0xE1),
    ("Win", 0xE3),
];

/// The mouse buttons shown on the screen: label, button, share of the width.
const SCREEN_BUTTONS: [(&str, MouseButton, f32); 3] = [
    ("Left", MouseButton::Left, 0.4),
    ("Middle", MouseButton::Middle, 0.2),
    ("Right", MouseButton::Right, 0.4),
];

/// Where the touch controls were last drawn, in points.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct TouchLayout {
    /// The mouse buttons, as in `SCREEN_BUTTONS`.
    buttons: Option<[egui::Rect; 3]>,
    /// Height of what the controls that stay cover, from the bottom of the
    /// window (so with the soft keyboard under them).
    reserved: f32,
}

fn touch_layout_id() -> egui::Id {
    egui::Id::unique("touch-layout")
}

fn touch_layout(ctx: &egui::Context) -> TouchLayout {
    ctx.data(|d| d.get_temp(touch_layout_id()))
        .unwrap_or_default()
}

/// Everything the overlay draws, copied out so the UI closure does not
/// borrow the viewer.
struct OverlayState {
    host_name: String,
    shortcut: String,
    menu_open: bool,
    show_stats: StatsView,
    fullscreen: bool,
    shortcuts: Bindings,
    /// The host's displays, and the one streamed (none for an extra display).
    displays: Vec<(u32, String)>,
    display: Option<u32>,
    stats_line: String,
    notices: Vec<String>,
    /// Connection warnings and what to say: (issue, text).
    warnings: Vec<(crate::diagnostics::Issue, String)>,
    /// One line each, sized to fit.
    short_warnings: bool,
    closed: Option<String>,
    reconnecting: Option<Reconnecting>,
    remote_cursor: Option<(egui::TextureId, egui::Vec2, egui::Pos2)>,
    /// A mark for the touchpad's pointer where the host shows none (phones).
    pointer_mark: Option<egui::Pos2>,
    /// What touches do (a key of `TOUCH_SCHEMES`).
    touch_scheme: String,
    menu_button: String,
    menu_button_pos: Option<[f32; 2]>,
    menu_button_scale: f32,
    /// A touch screen (Android): touch controls and no shortcuts.
    touch: bool,
    /// No picture (see `Effective::input_only`), and whether input goes to
    /// the host now.
    input_only: Option<bool>,
    keyboard: bool,
    sticky: [bool; 4],
    key_row: Vec<(String, crate::keymap::RowKey)>,
    key_row_always: bool,
    /// The mouse buttons on the screen, and which are held.
    touch_buttons: bool,
    landscape: bool,
    held_buttons: [bool; 3],
    zoomed: bool,
    /// Place the menu this frame: where it was dragged, else centered.
    place_menu: Option<Option<[f32; 2]>>,
    menu_generation: u32,
    /// Where the menu is meant to be (where it was dragged).
    menu_center: Option<egui::Pos2>,
}

struct Reconnecting {
    offline_for: Duration,
    /// The connection is gone, rather than only silent.
    lost: bool,
    error: Option<String>,
}

impl From<&Viewer> for OverlayState {
    fn from(v: &Viewer) -> Self {
        let summary = v.session.stats.lock().summary();
        let s = v.session.stats.lock();
        let stats_line = match v.in_force.show_stats {
            StatsView::Off => String::new(),
            StatsView::Mini => format!(
                "{:.0} fps · {:.0} ms · {:.1} Mbit/s",
                summary.fps, v.latency_ms, summary.mbps
            ),
            StatsView::Full => format!(
                "{} {}×{} · {:.0} fps · {:.1} Mbit/s{} · encode {:.1} ms · decode {:.1} ms · capture→draw {:.1} ms · RTT {:.1} ms · jitter {:.1} ms{} · shown ±{:.1} ms\n{} · {}{}",
                s.codec,
                s.resolution.0,
                s.resolution.1,
                summary.fps,
                summary.mbps,
                v.host_health
                    .filter(|(h, _)| h.bitrate_kbps > 0)
                    .map(|(h, _)| format!(" (target {:.1})", h.bitrate_kbps as f32 / 1000.0))
                    .unwrap_or_default(),
                summary.encode_ms,
                summary.decode_ms,
                v.latency_ms,
                v.session.rtt().as_secs_f32() * 1000.0,
                s.jitter_ms,
                v.buffer_ms
                    .map(|b| format!(" · buffer {b:.0} ms"))
                    .unwrap_or_default(),
                v.shown_jitter_ms,
                s.decoder,
                v.gfx
                    .as_ref()
                    .map_or("", |g| g.renderer.adapter_info.as_str()),
                if s.repaired > 0 {
                    format!(" · {} frames repaired", s.repaired)
                } else {
                    String::new()
                },
            ),
        };
        drop(s);
        // Draw the host's cursor ourselves when the local pointer is not
        // showing it: in relative mode, or when the host's own mouse moves
        // it (e.g. onto an extra display) while ours is elsewhere.
        let local_pointer = v.pointer.is_some() && v.focused && !v.relative();
        let remote_cursor = (!local_pointer && v.host_cursor.is_some_and(|c| c.visible))
            .then(|| {
                let c = v.host_cursor?;
                let tex = v.egui_cursors.get(&c.shape)?;
                let shape = v.shapes.get(&c.shape)?;
                let vp = v.viewport()?;
                let surface = v.surface.as_ref()?;
                let ppp = v.egui_ctx.pixels_per_point();
                let sx = vp.w / surface.width as f32;
                // On a phone the picture is scaled down a lot; keep the
                // cursor findable.
                let cs = if cfg!(target_os = "android") {
                    sx.max(ppp * 0.75)
                } else {
                    sx
                };
                let (x, y) = v.touchpad_pointer().unwrap_or((c.x as f32, c.y as f32));
                let pos = egui::pos2(
                    (vp.x + x * sx - shape.hotspot_x as f32 * cs) / ppp,
                    (vp.y + y * sx - shape.hotspot_y as f32 * cs) / ppp,
                );
                Some((
                    tex.id(),
                    egui::vec2(shape.width as f32, shape.height as f32) * cs / ppp,
                    pos,
                ))
            })
            .flatten();
        let pointer_mark = v
            .touchpad_pointer()
            .filter(|_| {
                remote_cursor.is_none()
                    && !v.relative()
                    && (v
                        .host_cursor
                        .is_none_or(|c| !v.egui_cursors.contains_key(&c.shape))
                        || v.touch_pointer
                            .is_some_and(|(_, at)| at.elapsed() < POINTER_SETTLES))
            })
            .and_then(|(x, y)| {
                let (vp, surface) = (v.viewport()?, v.surface.as_ref()?);
                let ppp = v.egui_ctx.pixels_per_point();
                Some(egui::pos2(
                    (vp.x + x * vp.w / surface.width as f32) / ppp,
                    (vp.y + y * vp.h / surface.height as f32) / ppp,
                ))
            });
        OverlayState {
            host_name: v.host_name.clone(),
            shortcut: v.shortcuts.menu().to_string(),
            menu_open: v.menu_open,
            show_stats: v.in_force.show_stats,
            fullscreen: v.in_force.fullscreen,
            shortcuts: v.shortcuts.clone(),
            displays: v.displays.iter().map(|d| (d.id, d.name.clone())).collect(),
            display: if v.in_force.virtual_display.is_some() {
                None
            } else {
                v.display
                    .or_else(|| v.displays.iter().find(|d| d.primary).map(|d| d.id))
            },
            stats_line,
            notices: v
                .notices
                .iter()
                .filter(|(_, at)| at.elapsed() < Duration::from_secs(5))
                .map(|(t, _)| t.clone())
                .collect(),
            warnings: match v.in_force.warnings.as_str() {
                "off" => Vec::new(),
                style => v
                    .diagnostics
                    .warnings()
                    .into_iter()
                    .map(|f| (f.issue, if style == "short" { f.short } else { f.detail }))
                    .collect(),
            },
            short_warnings: v.in_force.warnings == "short",
            closed: v.closed.clone(),
            reconnecting: match (&v.reconnect, v.stalled) {
                (Some(r), _) => Some(Reconnecting {
                    offline_for: r.since.elapsed(),
                    lost: true,
                    error: r.error().map(str::to_string),
                }),
                (None, Some(since)) => Some(Reconnecting {
                    offline_for: since.elapsed(),
                    lost: false,
                    error: None,
                }),
                (None, None) => None,
            },
            remote_cursor,
            pointer_mark,
            touch_scheme: v.in_force.touch.clone(),
            menu_button: v.in_force.menu_button.clone(),
            menu_button_pos: v.config.menu_button_pos,
            menu_button_scale: v.config.menu_button_scale.clamp(0.5, 2.5),
            touch: cfg!(target_os = "android"),
            input_only: v.in_force.input_only.then(|| v.captured()),
            #[cfg(target_os = "android")]
            keyboard: crate::android::keyboard_shown(),
            #[cfg(not(target_os = "android"))]
            keyboard: false,
            sticky: v.sticky,
            key_row: crate::keymap::key_row(&v.in_force.key_row),
            key_row_always: v.in_force.key_row_always,
            touch_buttons: v.in_force.touch_buttons,
            landscape: v.in_force.landscape,
            held_buttons: SCREEN_BUTTONS
                .map(|(_, button, _)| v.button_touches.values().any(|b| *b == button)),
            zoomed: v.view.zoomed(),
            place_menu: (!v.menu_placed).then_some(v.menu_pos),
            menu_generation: v.menu_generation,
            menu_center: v.menu_pos.and_then(|[fx, fy]| {
                let size = v
                    .window()?
                    .inner_size()
                    .to_logical::<f32>(v.egui_ctx.pixels_per_point() as f64);
                Some(egui::pos2(fx * size.width, fy * size.height))
            }),
        }
    }
}

/// Over the last picture, dimmed, while the connection is made again.
fn reconnecting_card(
    ctx: &egui::Context,
    s: &OverlayState,
    r: &Reconnecting,
    actions: &mut Vec<Action>,
) {
    use crate::theme;
    let fade = (r.offline_for.as_secs_f32() / 0.3).min(1.0);
    let [red, green, blue, _] = theme::BG.to_array();
    ctx.layer_painter(egui::LayerId::background()).rect_filled(
        ctx.viewport_rect(),
        0.0,
        egui::Color32::from_rgba_unmultiplied(red, green, blue, (fade * 160.0) as u8),
    );
    egui::Window::new("Reconnecting")
        .title_bar(false)
        .frame(theme::dialog_frame())
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 80.0).clamp(200.0, 320.0));
            ui.vertical_centered(|ui| {
                ui.add(egui::Spinner::new().size(32.0).color(theme::AMBER));
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Reconnecting…").heading().strong());
                theme::note(
                    ui,
                    &if r.lost {
                        format!("The connection to {} was lost.", s.host_name)
                    } else {
                        format!("{} does not answer.", s.host_name)
                    },
                );
                if let Some(error) = &r.error {
                    theme::note(ui, error);
                }
                ui.add_space(8.0);
                if ui.button("Cancel").clicked() {
                    actions.push(Action::Disconnect);
                }
            });
        });
}

/// What an input-only session shows instead of the picture.
fn input_only_card(ctx: &egui::Context, s: &OverlayState, captured: bool) {
    use crate::theme;
    egui::Window::new("Input only")
        .title_bar(false)
        .frame(theme::dialog_frame())
        .collapsible(false)
        .resizable(false)
        .interactable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 80.0).clamp(200.0, 360.0));
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("Input only").heading().strong());
                ui.add_space(6.0);
                let text = if s.touch {
                    format!(
                        "Touches and typing control {}. No picture or sound is sent.",
                        s.host_name
                    )
                } else if captured {
                    format!(
                        "Your keyboard, mouse and controllers control {}. \
                         Press {} to get them back.",
                        s.host_name, s.shortcut
                    )
                } else {
                    format!("Click here to control {}.", s.host_name)
                };
                ui.add(egui::Label::new(text).wrap());
            });
        });
}

/// The settings the menu edits: this host's, in `config`.
struct MenuSettings<'a> {
    config: &'a mut ClientConfig,
    panel: &'a mut crate::settings_ui::Panel,
    host: &'a str,
    live: &'a crate::settings_ui::Live,
}

fn overlay(ctx: &egui::Context, s: &OverlayState, settings: &mut MenuSettings) -> Vec<Action> {
    use crate::theme::{self, MUTED};
    let mut actions = Vec::new();

    if s.closed.is_none()
        && let Some(r) = &s.reconnecting
    {
        reconnecting_card(ctx, s, r, &mut actions);
        return actions;
    }

    if let Some(pos) = s.pointer_mark {
        let p = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::unique("pointer-mark"),
        ));
        p.circle(
            pos,
            7.0,
            egui::Color32::from_white_alpha(90),
            egui::Stroke::new(1.5, egui::Color32::from_black_alpha(180)),
        );
    }
    if let Some((tex, size, pos)) = s.remote_cursor {
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("cursor"),
        ))
        .image(
            tex,
            egui::Rect::from_min_size(pos, size),
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }

    if s.show_stats != StatsView::Off {
        let width = (ctx.content_rect().width() - 40.0).max(100.0);
        egui::Area::new(egui::Id::unique("stats"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(8.0, 8.0))
            .interactable(false)
            .show(ctx, |ui| {
                // An area offers only the width it had: longer text would wrap.
                ui.set_max_width(width);
                egui::Frame::popup(ui.style())
                    .fill(egui::Color32::from_black_alpha(170))
                    .show(ui, |ui| {
                        let text = egui::RichText::new(&s.stats_line).monospace().size(11.0);
                        let label = egui::Label::new(text);
                        // One line, however narrow the window.
                        ui.add(if s.show_stats == StatsView::Mini {
                            label.extend()
                        } else {
                            label
                        });
                    });
            });
    }

    let screen = ctx.content_rect();
    if s.closed.is_none() {
        // Each warning and notice in its own area, centered below the last.
        let width = (screen.width() - 32.0).clamp(200.0, 520.0);
        let mut y = 12.0;
        for (n, (issue, text)) in s.warnings.iter().enumerate() {
            let shown = egui::Area::new(egui::Id::unique("warning").with(n))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, y))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style())
                        .fill(egui::Color32::from_rgba_unmultiplied(34, 39, 56, 235))
                        .stroke(egui::Stroke::new(1.0, theme::AMBER.gamma_multiply(0.6)))
                        .show(ui, |ui| {
                            if !s.short_warnings {
                                ui.set_width(width);
                            }
                            let row = |ui: &mut egui::Ui| {
                                // A warning sign: an amber disc with "!".
                                let (icon, _) = ui.allocate_exact_size(
                                    egui::vec2(18.0, 18.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(icon.center(), 8.0, theme::AMBER);
                                ui.painter().text(
                                    icon.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "!",
                                    egui::FontId::proportional(13.0),
                                    egui::Color32::from_rgb(34, 39, 56),
                                );
                                if s.short_warnings {
                                    ui.add(egui::Label::new(text.as_str()).extend());
                                } else {
                                    let text_width = ui.available_width() - 34.0;
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(text_width, 0.0),
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.set_width(text_width);
                                            ui.add(egui::Label::new(text.as_str()).wrap());
                                        },
                                    );
                                }
                                if theme::close_button(ui)
                                    .on_hover_text("Hide until it happens again")
                                    .clicked()
                                {
                                    actions.push(Action::DismissWarning(*issue));
                                }
                            };
                            if s.short_warnings {
                                ui.horizontal(row);
                            } else {
                                ui.horizontal_top(row);
                            }
                        });
                });
            y += shown.response.rect.height() + 6.0;
        }
        for (n, text) in s.notices.iter().enumerate() {
            let shown = egui::Area::new(egui::Id::unique("notice").with(n))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, y))
                .interactable(false)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.label(text);
                    });
                });
            y += shown.response.rect.height() + 6.0;
        }
    }

    if let Some(reason) = &s.closed {
        egui::Window::new("Disconnected")
            .title_bar(false)
            .frame(theme::dialog_frame())
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_width((screen.width() - 80.0).clamp(240.0, 420.0));
                if theme::title_bar(ui, "Disconnected", Some(&s.host_name)) {
                    actions.push(Action::Disconnect);
                }
                ui.add_space(6.0);
                theme::note(ui, reason);
                ui.add_space(12.0);
                if ui.add(theme::primary_button("Close")).clicked() {
                    actions.push(Action::Disconnect);
                }
            });
        return actions;
    }

    if let Some(captured) = s.input_only
        && !s.menu_open
    {
        input_only_card(ctx, s, captured);
    }

    // The always-available way in and out: a button with the shortcut
    // that can be dragged anywhere (or hidden, leaving the shortcut).
    if s.menu_button != "hidden" {
        menu_button(ctx, s, &mut actions);
    }
    if s.touch {
        let layout = if s.closed.is_none() {
            touch_controls(ctx, s, &mut actions)
        } else {
            TouchLayout::default()
        };
        ctx.data_mut(|d| d.insert_temp(touch_layout_id(), layout));
    }
    if !s.menu_open {
        return actions;
    }

    // Opens centered, or where it was dragged; can be dragged.
    let to_screen =
        |[fx, fy]: [f32; 2]| screen.min + egui::vec2(fx * screen.width(), fy * screen.height());
    // A fresh window id whenever it is placed: egui's window dragging would
    // otherwise restore the stored position over `current_pos`.
    let menu_id = egui::Id::unique("oriel-menu").with(s.menu_generation);
    let width = (screen.width() - 60.0).clamp(300.0, 580.0);
    let height = (screen.height() - 270.0).clamp(140.0, 340.0);
    let mut menu = egui::Window::new("oriel")
        .id(menu_id)
        .title_bar(false)
        .frame(theme::dialog_frame())
        .collapsible(false)
        .resizable(false)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(screen.center());
    if let Some(pos) = s.place_menu {
        menu = menu.current_pos(pos.map_or(screen.center(), to_screen));
    }
    let shown = menu.show(ctx, |ui| {
        ui.set_width(width);
        if theme::title_bar(
            ui,
            &s.host_name,
            Some(&format!(
                "Connected · {} shows or hides this menu",
                if s.touch { "Back" } else { &s.shortcut }
            )),
        ) {
            actions.push(Action::CloseMenu);
        }
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(&s.stats_line)
                .monospace()
                .size(10.5)
                .color(MUTED),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .button("Send Ctrl+Alt+Del")
                .on_hover_text("Reach the lock screen, task manager or sign-in on the host")
                .clicked()
            {
                actions.push(Action::SecureAttention);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::danger_button("Disconnect")).clicked() {
                    actions.push(Action::Disconnect);
                }
            });
        });
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        let outcome = settings.panel.show(
            ui,
            settings.config,
            Some(settings.host),
            Some(settings.live),
            egui::vec2(width, height),
        );
        for action in outcome.actions {
            match action {
                crate::settings_ui::LiveAction::SelectDisplay(id) => {
                    actions.push(Action::SelectDisplay(id))
                }
                crate::settings_ui::LiveAction::Hub(_)
                | crate::settings_ui::LiveAction::Update(_) => {}
            }
        }
        if outcome.changed {
            actions.push(Action::SettingsChanged);
        }
    });
    // Remember where it was dragged (the frame does the dragging, so
    // compare with where it was put instead of asking for a drag).
    if let Some(shown) = shown
        && s.place_menu.is_none()
        && (shown.response.rect.center() - s.menu_center.unwrap_or(screen.center())).length() > 2.0
    {
        let c = shown.response.rect.center();
        actions.push(Action::MenuMoved([
            (c.x - screen.min.x) / screen.width().max(1.0),
            (c.y - screen.min.y) / screen.height().max(1.0),
        ]));
    }
    actions
}

/// Clicks and drags, but no keyboard focus: egui gets the keys typed for
/// the host too, and Tab would focus the button, and Space then open the
/// menu.
const MENU_BUTTON_SENSE: egui::Sense = egui::Sense::CLICK.union(egui::Sense::DRAG);

fn menu_button(ctx: &egui::Context, s: &OverlayState, actions: &mut Vec<Action>) {
    let screen = ctx.content_rect();
    let area = egui::Area::new(egui::Id::unique("menu-button")).order(egui::Order::Foreground);
    let area = match s.menu_button_pos {
        Some([fx, fy]) => area
            .pivot(egui::Align2::CENTER_CENTER)
            .fixed_pos(screen.min + egui::vec2(fx * screen.width(), fy * screen.height())),
        None => area.anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-8.0, -8.0)),
    };
    area.show(ctx, |ui| {
        // No keyboard shortcuts on a phone.
        let text = match s.menu_button.as_str() {
            "logo" => String::new(),
            _ if s.touch => "Menu".to_string(),
            "shortcut" => s.shortcut.clone(),
            _ => format!("Menu  ·  {}", s.shortcut),
        };
        let logo = matches!(s.menu_button.as_str(), "full" | "logo");
        let galley = ui.painter().layout_no_wrap(
            text.clone(),
            egui::FontId::proportional(13.0 * s.menu_button_scale),
            egui::Color32::WHITE,
        );
        let k = s.menu_button_scale;
        let (h, pad, logo_size) = (30.0 * k, 12.0 * k, 18.0 * k);
        let gap = if logo && !text.is_empty() {
            8.0 * k
        } else {
            0.0
        };
        let w = if text.is_empty() {
            h
        } else {
            pad * 2.0 + if logo { logo_size } else { 0.0 } + gap + galley.size().x
        };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(w, h), MENU_BUTTON_SENSE);
        let alpha = if response.hovered() || response.dragged() {
            235
        } else {
            190
        };
        let painter = ui.painter();
        painter.rect_filled(
            rect,
            h / 2.0,
            egui::Color32::from_rgba_unmultiplied(42, 47, 69, alpha),
        );
        let mut x = if text.is_empty() {
            rect.center().x - logo_size / 2.0
        } else {
            rect.left() + pad
        };
        if logo {
            crate::theme::paint_logo(
                painter,
                egui::Rect::from_min_size(
                    egui::pos2(x, rect.center().y - logo_size / 2.0),
                    egui::vec2(logo_size, logo_size),
                ),
            );
            x += logo_size + gap;
        }
        if !text.is_empty() {
            let y = rect.center().y - galley.size().y / 2.0;
            painter.galley(egui::pos2(x, y), galley, egui::Color32::WHITE);
        }
        let response = if s.menu_open {
            response.on_hover_text("Close the menu · drag to move")
        } else {
            response.on_hover_text("Quick actions · drag to move")
        };
        if response.dragged() {
            let half = egui::vec2(w / 2.0, h / 2.0);
            let c =
                (rect.center() + response.drag_delta()).clamp(screen.min + half, screen.max - half);
            let fx = (c.x - screen.min.x) / screen.width().max(1.0);
            let fy = (c.y - screen.min.y) / screen.height().max(1.0);
            actions.push(Action::MoveMenuButton([fx, fy]));
        } else if response.clicked() && s.menu_open {
            actions.push(Action::CloseMenu);
        }
        if !s.menu_open {
            let popup = egui::Popup::menu(&response);
            // Debugging aid for screenshots.
            let popup = if std::env::var_os("ORIEL_DEBUG_QUICK_MENU").is_some() {
                popup.open(true)
            } else {
                popup
            };
            popup.show(|ui| {
                // A phone on its side is not high enough for all of it.
                let height = (screen.height() - 60.0).max(120.0);
                egui::ScrollArea::vertical()
                    .max_height(height)
                    .min_scrolled_height(height)
                    .show(ui, |ui| quick_menu(ui, s, actions));
            });
        }
    });
}

/// The menu button's quick actions; the full menu is one of them.
fn quick_menu(ui: &mut egui::Ui, s: &OverlayState, actions: &mut Vec<Action>) {
    ui.set_min_width(220.0);
    // As wide as the longest entry with its shortcut.
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    let item = |ui: &mut egui::Ui, label: &str, command: Option<Command>, mark: Mark| {
        // Room on the left for the check or radio mark (painted: the font
        // has no check glyph).
        let mut button = egui::Button::new(format!("      {label}"));
        if let Some(key) = command.and_then(|c| s.shortcuts.get(c)) {
            button = button.shortcut_text(key.to_string());
        }
        let response = ui.add(button);
        paint_mark(ui, &response, mark);
        response.clicked()
    };
    if s.touch {
        if item(ui, "Keyboard", None, Mark::Check(s.keyboard)) {
            actions.push(Action::ToggleKeyboard);
            ui.close();
        }
        if item(ui, "Key row", None, Mark::Check(s.key_row_always)) {
            actions.push(Action::ShowKeyRow(!s.key_row_always));
            ui.close();
        }
        if s.touch_scheme == "touchpad"
            && item(ui, "Mouse buttons", None, Mark::Check(s.touch_buttons))
        {
            actions.push(Action::ShowMouseButtons(!s.touch_buttons));
            ui.close();
        }
        if s.zoomed && item(ui, "Reset zoom", None, Mark::None) {
            actions.push(Action::ResetZoom);
            ui.close();
        }
        // Without a picture it is always a touchpad.
        if s.input_only.is_none() {
            ui.separator();
            for (key, label) in crate::config::TOUCH_SCHEMES {
                if item(ui, label, None, Mark::Radio(s.touch_scheme == key)) {
                    actions.push(Action::SetTouch(key));
                    ui.close();
                }
            }
        }
        ui.separator();
    }
    if item(ui, "Settings…", Some(Command::Menu), Mark::None) {
        actions.push(Action::OpenMenu);
        ui.close();
    }
    ui.separator();
    if s.displays.len() > 1 {
        for (id, name) in &s.displays {
            if item(ui, name, None, Mark::Radio(s.display == Some(*id))) {
                actions.push(Action::SelectDisplay(*id));
                ui.close();
            }
        }
        ui.separator();
    }
    if item(
        ui,
        "Full screen",
        Some(Command::Fullscreen),
        Mark::Check(s.fullscreen),
    ) {
        actions.push(Action::Run(Command::Fullscreen));
        ui.close();
    }
    if cfg!(target_os = "android") && item(ui, "Landscape", None, Mark::Check(s.landscape)) {
        actions.push(Action::Landscape(!s.landscape));
        ui.close();
    }
    ui.menu_button("      Statistics", |ui| {
        ui.set_min_width(140.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        for (view, label) in StatsView::ALL {
            if item(ui, label, None, Mark::Radio(s.show_stats == view)) {
                actions.push(Action::ShowStats(view));
                ui.close();
            }
        }
        if let Some(key) = s.shortcuts.get(Command::Stats) {
            ui.separator();
            crate::theme::note(ui, &format!("{key} switches"));
        }
    });
    if item(ui, "Send Ctrl+Alt+Del", None, Mark::None) {
        actions.push(Action::SecureAttention);
        ui.close();
    }
    ui.separator();
    // Android has one window.
    if !cfg!(target_os = "android")
        && item(ui, "Other computers…", Some(Command::Computers), Mark::None)
    {
        actions.push(Action::Run(Command::Computers));
        ui.close();
    }
    let disconnect = egui::RichText::new("      Disconnect").color(crate::theme::RED);
    let mut button = egui::Button::new(disconnect);
    if let Some(key) = s.shortcuts.get(Command::Disconnect) {
        button = button.shortcut_text(key.to_string());
    }
    if ui.add(button).clicked() {
        actions.push(Action::Disconnect);
        ui.close();
    }
}

/// What a quick-menu item shows on its left.
#[derive(Clone, Copy)]
enum Mark {
    None,
    /// An on/off option.
    Check(bool),
    /// One of several (the displays).
    Radio(bool),
}

fn paint_mark(ui: &egui::Ui, response: &egui::Response, mark: Mark) {
    let (on, round) = match mark {
        Mark::None => return,
        Mark::Check(on) => (on, false),
        Mark::Radio(on) => (on, true),
    };
    let visuals = ui.style().interact(response);
    let size = 13.0;
    let center = egui::pos2(
        response.rect.left() + ui.spacing().button_padding.x + size / 2.0,
        response.rect.center().y,
    );
    let rect = egui::Rect::from_center_size(center, egui::vec2(size, size));
    let painter = ui.painter();
    let accent = ui.visuals().selection.bg_fill;
    let stroke = egui::Stroke::new(1.0, visuals.fg_stroke.color.gamma_multiply(0.7));
    if round {
        painter.circle_stroke(center, size / 2.0, stroke);
        if on {
            painter.circle_filled(center, size / 2.0 - 3.0, accent);
        }
    } else if on {
        painter.rect_filled(rect, 3.0, accent);
        let tick = [
            egui::pos2(rect.left() + 3.0, center.y),
            egui::pos2(center.x - 1.0, rect.bottom() - 3.5),
            egui::pos2(rect.right() - 3.0, rect.top() + 3.5),
        ];
        painter.line(tick.to_vec(), egui::Stroke::new(1.8, egui::Color32::WHITE));
    } else {
        painter.rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    }
}

impl ApplicationHandler<UiEvent> for Viewer {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        let (window, renderer) = match self.prepared.take() {
            Some(Prepared {
                window,
                mut renderer,
            }) => {
                window.set_title(&window_title(&self.host_name));
                // Its events went to the start window until now.
                let size = window.inner_size();
                renderer.resize(size.width, size.height);
                (window, Some(renderer))
            }
            None => match event_loop.create_window(window_attributes(&self.host_name)) {
                Ok(w) => (Arc::new(w), None),
                Err(e) => {
                    tracing::error!("cannot create window: {e}");
                    self.exit.get_or_insert(ViewerExit::Lost {
                        reason: format!("cannot open a window: {e}"),
                    });
                    return;
                }
            },
        };
        if self.in_force.fullscreen {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        // Android: "full screen" hides the status and navigation bars.
        #[cfg(target_os = "android")]
        {
            crate::android::set_immersive(self.in_force.fullscreen);
            crate::android::set_landscape(self.in_force.landscape);
        }
        window.set_visible(true);
        let renderer = match renderer.map_or_else(
            || Renderer::new(window.clone(), self.in_force.low_latency),
            Ok,
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("cannot initialise rendering: {e:#}");
                self.exit.get_or_insert(ViewerExit::Lost {
                    reason: format!("cannot draw: {e:#}"),
                });
                return;
            }
        };
        // A fresh context: textures egui already sent belonged to the
        // previous renderer (Android recreates it after the background).
        if self.gfx.is_none() && !self.egui_cursors.is_empty() {
            self.egui_cursors.clear();
        }
        self.egui_ctx = egui::Context::default();
        crate::theme::style(&self.egui_ctx);
        let egui = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(renderer.device.limits().max_texture_dimension_2d as usize),
        );
        use winit::raw_window_handle::HasDisplayHandle;
        let display = window.display_handle().ok().map(|h| h.as_raw());
        // SAFETY: the display outlives the clipboard (both dropped in `exiting`).
        let clipboard = unsafe { egui_winit::clipboard::Clipboard::new(display) };
        #[cfg(zero_copy)]
        {
            *self.session.interop.lock() = renderer.interop.clone();
        }
        self.gfx = Some(Gfx {
            #[cfg(target_os = "linux")]
            inhibitor: crate::inhibit::ShortcutInhibitor::new(&window),
            window,
            renderer,
            egui,
            clipboard,
        });
        #[cfg(windows)]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let window = &self.gfx.as_ref().unwrap().window;
            if let Ok(handle) = window.window_handle()
                && let RawWindowHandle::Win32(h) = handle.as_raw()
            {
                let sink = self.context.sink.clone();
                self.key_hook = crate::winkeys::KeyboardHook::install(
                    windows::Win32::Foundation::HWND(h.hwnd.get() as *mut _),
                    move || sink(UiEvent::HookKeys),
                );
            }
        }
        self.fit_window();
        self.update_scale();
        self.update_cursor();
        // Android said "focused" once, to the launcher: a shown app has it.
        if cfg!(target_os = "android") {
            self.set_focused(true);
        }
    }

    fn window_event(&mut self, _event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(gfx) = &mut self.gfx else { return };
        if id != gfx.window.id() {
            return;
        }
        // Pasting reads the clipboard.
        let response = {
            #[cfg(not(target_os = "android"))]
            let _lock = oriel_clipboard::lock();
            gfx.egui.on_window_event(&gfx.window, &event)
        };
        // egui-winit asks for a repaint on nearly every event (including
        // redraws themselves). Video frames drive redraws; the overlay only
        // needs extra ones while the menu is open or the pointer is on it.
        let overlay_active = self.menu_open
            || self.quick_menu_open
            || self.pointer_over_ui
            || self.closed.is_some()
            || self.reconnect.is_some()
            || self.stalled.is_some();
        let pointer_only = matches!(event, WindowEvent::CursorMoved { .. });
        if response.repaint
            && !matches!(event, WindowEvent::RedrawRequested)
            && (overlay_active || !pointer_only)
        {
            gfx.window.request_redraw();
        }
        match event {
            WindowEvent::CloseRequested => {
                self.session.close();
                self.exit.get_or_insert(ViewerExit::Closed);
            }
            WindowEvent::Resized(size) => {
                gfx.renderer.resize(size.width, size.height);
                gfx.window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Occluded(occluded) => {
                tracing::info!(occluded, "window visibility changed");
                self.occluded = occluded;
                if !occluded {
                    gfx.window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => self.set_focused(focused),
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                // Elsewhere the state follows the keyboard layout, not the
                // keys: AltGr is no Alt, and Ctrl may be remapped.
                if cfg!(target_os = "macos") {
                    self.release_lost_modifiers();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.handle_key(&event),
            WindowEvent::CursorMoved { position, .. } => self.handle_pointer_moved(position),
            WindowEvent::Touch(t) => self.handle_touch(t),
            WindowEvent::CursorLeft { .. } => self.pointer = None,
            WindowEvent::MouseInput { state, button, .. } => {
                if !(response.consumed && state == ElementState::Pressed) {
                    self.handle_button(button, state);
                }
            }
            WindowEvent::MouseWheel { delta, .. } if !response.consumed => {
                self.handle_wheel(delta);
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        // Sent unaccelerated by `raw_mouse` instead.
        #[cfg(target_os = "macos")]
        if let Some(raw) = &self.raw_mouse
            && matches!(event, DeviceEvent::MouseMotion { .. })
        {
            raw.moved();
            if raw.active() {
                return;
            }
        }
        if let DeviceEvent::MouseMotion { delta } = event
            && self.relative()
        {
            self.motion.0 += delta.0;
            self.motion.1 += delta.1;
            self.send_motion();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            // A buffered frame is drawn when due (see `about_to_wait`).
            UiEvent::FrameReady => {
                self.frame_pending
                    .store(false, std::sync::atomic::Ordering::Release);
                if self.in_force.low_latency && self.gfx.is_some() && !self.occluded {
                    // Already on the UI thread. Submit now instead of waiting
                    // for the window system to schedule a redraw.
                    self.draw();
                } else if self
                    .session
                    .frames
                    .next_due()
                    .is_none_or(|due| due <= Instant::now())
                {
                    self.request_redraw();
                }
            }
            UiEvent::Platform => {
                #[cfg(target_os = "android")]
                self.handle_platform();
                self.request_redraw();
            }
            #[cfg(target_os = "android")]
            UiEvent::Input(input) => self.handle_input(event_loop, input),
            UiEvent::Back => self.back(),
            UiEvent::HookKeys => {
                #[cfg(windows)]
                self.handle_hook_keys();
            }
            UiEvent::Refresh => {}
            UiEvent::Host(msg) => self.handle_host(event_loop, msg),
            UiEvent::CursorPosition { x, y, .. } => {
                if let Some(c) = &mut self.host_cursor {
                    c.x = x;
                    c.y = y;
                    if self.relative() {
                        self.request_redraw();
                    }
                }
            }
            UiEvent::Closed { reason, retry } => {
                // The lost session's decoder may have a last word.
                if self.reconnect.as_ref().is_some_and(|r| !r.is_restored()) {
                    return;
                }
                tracing::info!("session closed: {reason}");
                self.release_all();
                if retry && self.exit.is_none() {
                    self.start_reconnecting();
                    return;
                }
                if self.exit.is_none() {
                    // Hand back to the launcher, which shows the reason.
                    self.exit = Some(ViewerExit::Lost { reason });
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exit.is_some() {
            return;
        }
        self.check_link();
        self.poll_reconnect();
        self.rescale_cursors(event_loop);
        // Cursor images for drawing the remote cursor ourselves.
        for (id, shape) in &self.shapes {
            if !self.egui_cursors.contains_key(id) {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [shape.width as usize, shape.height as usize],
                    &shape.rgba,
                );
                let handle = self.egui_ctx.load_texture(
                    format!("cursor-{id}"),
                    image,
                    egui::TextureOptions::NEAREST,
                );
                self.egui_cursors.insert(*id, handle);
            }
        }
        if let Some((path, after)) = &self.options.screenshot
            && let Some(first) = self.first_frame
            && first.elapsed() >= *after
            && let Some(gfx) = &mut self.gfx
        {
            if gfx.renderer.screenshot.is_none() && !self.screenshot_taken {
                gfx.renderer.screenshot = Some(path.clone());
                self.screenshot_taken = true;
                gfx.window.request_redraw();
            } else if self.screenshot_taken && gfx.renderer.screenshot.is_none() {
                tracing::info!(frames = self.frames_presented, "screenshot done, exiting");
                self.session.close();
                self.exit.get_or_insert(ViewerExit::Closed);
                return;
            }
        }
        self.notices
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(5));
        // Refresh statistics and expire notices even when no video arrives.
        self.poll_clipboard();
        #[cfg(target_os = "linux")]
        if let Some(i) = self.gfx.as_mut().and_then(|g| g.inhibitor.as_mut()) {
            let active = i.active();
            if active != self.shortcuts_inhibited {
                tracing::info!(active, "compositor shortcuts passed to the host");
                self.shortcuts_inhibited = active;
            }
        }
        if self.reconnect.is_none() {
            self.diagnose();
        }
        // Wake for the clipboard while focused; redraw only for overlays.
        // Diagnostics need a look once a second either way.
        let periodic = self.overlay_ticks() || (self.focused && self.closed.is_none());
        let mut wake = if periodic {
            Some(Instant::now() + Duration::from_millis(250))
        } else if self.closed.is_none() {
            Some(self.diagnosed + Duration::from_secs(1))
        } else {
            None
        };
        if self.offline() {
            // The spinner turns while someone can see it.
            let spin = (self.gfx.is_some() && !self.occluded)
                .then(|| Instant::now() + Duration::from_millis(33));
            wake = [
                spin,
                self.reconnect.as_ref().and_then(|r| r.deadline()),
                wake,
            ]
            .into_iter()
            .flatten()
            .min();
        }
        // The next buffered frame.
        if let Some(due) = self.session.frames.next_due() {
            wake = Some(wake.map_or(due, |w| w.min(due)));
        }
        // Keep confirming held keys, or the host stops repeating them.
        if !self.keys_down.is_empty() {
            if self.keys_held_sent.elapsed() >= oriel_proto::KEYS_HELD_INTERVAL {
                self.session.input(InputEvent::KeysHeld {
                    usages: self.keys_down.iter().copied().collect(),
                });
                self.keys_held_sent = Instant::now();
            }
            let due = self.keys_held_sent + oriel_proto::KEYS_HELD_INTERVAL;
            wake = Some(wake.map_or(due, |w| w.min(due)));
        }
        // A finger held still becomes a right click.
        let actions = self.gestures.tick(Instant::now());
        self.apply_touch(actions);
        if let Some(due) = self.gestures.deadline() {
            wake = Some(wake.map_or(due, |w| w.min(due)));
        }
        self.wake = wake;
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "android")]
        {
            crate::android::set_immersive(false);
            crate::android::set_landscape(false);
            crate::android::capture_pointer(false);
            crate::android::set_pointer(crate::android::Pointer::System);
        }
        #[cfg(windows)]
        {
            self.key_hook = None;
        }
        // The surface must go before the display connection does.
        self.egui_cursors.clear();
        #[cfg(target_os = "linux")]
        if let Some(gfx) = &mut self.gfx {
            gfx.inhibitor = None;
        }
        self.gfx = None;
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        // Android takes the surface away while in the background; the
        // session keeps running and the window comes back on resume.
        if cfg!(target_os = "android") {
            self.set_focused(false);
            self.egui_cursors.clear();
            self.gfx = None;
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
            return;
        }
        if self
            .session
            .frames
            .next_due()
            .is_some_and(|due| due <= Instant::now())
        {
            self.request_redraw();
        }
        // Redraw once more after the last notice expires, to remove it.
        let notices = self.notices.len();
        self.notices
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(5));
        if self.overlay_ticks() || self.notices.len() != notices {
            self.request_redraw();
        }
    }
}

/// Unaccelerated mouse movement, sent to `session`.
#[cfg(target_os = "macos")]
fn raw_mouse(session: &Session) -> crate::rawmouse::RawMouse {
    let s = session.clone();
    crate::rawmouse::RawMouse::new(move |dx, dy| s.input(InputEvent::MouseMotion { dx, dy }))
}

/// The key that types `c` on a US layout (letters, digits, space).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn ascii_usage(c: char) -> Option<u16> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(0x04 + (c as u16 - 'a' as u16)),
        c @ '1'..='9' => Some(0x1E + (c as u16 - '1' as u16)),
        '0' => Some(0x27),
        ' ' => Some(0x2C),
        _ => None,
    }
}

/// Touch screens: a keyboard button, the keys phones lack (while the
/// keyboard is up, or always), and mouse buttons.
fn touch_controls(ctx: &egui::Context, s: &OverlayState, actions: &mut Vec<Action>) -> TouchLayout {
    let fill = egui::Color32::from_rgba_unmultiplied(34, 39, 56, 210);
    egui::Area::new(egui::Id::unique("keyboard-button"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8.0, -8.0))
        .show(ctx, |ui| {
            let size = egui::vec2(44.0, 30.0) * s.menu_button_scale;
            let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
            let p = ui.painter();
            p.rect_filled(rect, size.y / 2.0, fill);
            // A keyboard: an outline with rows of keys.
            let k = rect.shrink2(egui::vec2(size.x * 0.25, size.y * 0.27));
            let stroke = egui::Stroke::new(1.3, egui::Color32::WHITE);
            p.rect_stroke(k, 2.0, stroke, egui::StrokeKind::Middle);
            for row in 0..2 {
                for col in 0..4 {
                    let c = egui::pos2(
                        k.left() + k.width() * (col as f32 + 0.75) / 4.5,
                        k.top() + k.height() * (row as f32 + 0.8) / 3.0,
                    );
                    p.circle_filled(c, 1.0, egui::Color32::WHITE);
                }
            }
            p.line_segment(
                [
                    egui::pos2(k.left() + k.width() * 0.3, k.bottom() - k.height() * 0.2),
                    egui::pos2(k.right() - k.width() * 0.3, k.bottom() - k.height() * 0.2),
                ],
                stroke,
            );
            if response
                .on_hover_text(if s.keyboard {
                    "Hide the keyboard"
                } else {
                    "Keyboard"
                })
                .clicked()
            {
                actions.push(Action::ToggleKeyboard);
            }
        });
    let mut layout = TouchLayout::default();
    if s.menu_open {
        // They would cover the menu. The picture stays where it is.
        layout.reserved = touch_layout(ctx).reserved;
        return layout;
    }
    let screen = ctx.content_rect();
    let key_row = (s.keyboard || s.key_row_always) && !s.key_row.is_empty();
    let buttons = s.touch_buttons && s.touch_scheme == "touchpad";
    if !key_row && !buttons {
        return layout;
    }
    // Between the keyboard and menu buttons if there is room, else above.
    let beside = buttons && screen.width() >= 560.0;
    let above_buttons = 46.0 * s.menu_button_scale;
    let shown = egui::Area::new(egui::Id::unique("touch-controls"))
        .order(egui::Order::Foreground)
        .anchor(
            egui::Align2::CENTER_BOTTOM,
            egui::vec2(0.0, if beside { -8.0 } else { -above_buttons }),
        )
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 6.0);
            ui.vertical_centered(|ui| {
                if key_row {
                    egui::Frame::popup(ui.style())
                        .fill(fill)
                        .show(ui, |ui| key_row_ui(ui, s, screen.width(), actions));
                }
                if buttons {
                    let width = if beside {
                        (screen.width() - 240.0 * s.menu_button_scale).clamp(240.0, 420.0)
                    } else {
                        (screen.width() - 16.0).min(420.0)
                    };
                    layout.buttons = Some(mouse_buttons_ui(ui, s, fill, width));
                }
            });
        });
    if buttons || s.key_row_always {
        layout.reserved = (ctx.viewport_rect().bottom() - shown.response.rect.top()).max(0.0);
    }
    layout
}

fn key_row_ui(ui: &mut egui::Ui, s: &OverlayState, width: f32, actions: &mut Vec<Action>) {
    use crate::keymap::RowKey;
    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
    ui.horizontal_wrapped(|ui| {
        ui.set_max_width((width - 40.0).clamp(200.0, 640.0));
        for (label, key) in &s.key_row {
            let arrow = match label.to_ascii_lowercase().as_str() {
                "left" => Some([(4.0, -5.0), (4.0, 5.0), (-4.0, 0.0)]),
                "up" => Some([(-5.0, 4.0), (5.0, 4.0), (0.0, -4.0)]),
                "down" => Some([(-5.0, -4.0), (5.0, -4.0), (0.0, 4.0)]),
                "right" => Some([(-4.0, -5.0), (-4.0, 5.0), (4.0, 0.0)]),
                _ => None,
            };
            let text = if arrow.is_some() { "" } else { label };
            let on = matches!(key, RowKey::Latch(i) if s.sticky[*i]);
            let response = ui.add(
                egui::Button::new(egui::RichText::new(text).size(13.0))
                    .selected(on)
                    .min_size(egui::vec2(30.0, 30.0)),
            );
            // Painted: the font has no arrows.
            if let Some(points) = arrow {
                let c = response.rect.center();
                ui.painter().add(egui::Shape::convex_polygon(
                    points.map(|(x, y)| c + egui::vec2(x, y)).to_vec(),
                    egui::Color32::WHITE,
                    egui::Stroke::NONE,
                ));
            }
            if response.clicked() {
                actions.push(match key {
                    RowKey::Latch(i) => Action::ToggleSticky(*i),
                    RowKey::Chord(keys) => Action::KeyTap(keys.clone()),
                });
            }
        }
    });
}

/// Only drawn here: `Viewer::handle_touch` presses them, since egui follows
/// one finger at a time.
fn mouse_buttons_ui(
    ui: &mut egui::Ui,
    s: &OverlayState,
    fill: egui::Color32,
    width: f32,
) -> [egui::Rect; 3] {
    let gap = 3.0;
    let (bar, _) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::hover());
    let mut x = bar.left();
    std::array::from_fn(|i| {
        let (label, _, share) = SCREEN_BUTTONS[i];
        let w = width * share;
        let rect = egui::Rect::from_min_size(egui::pos2(x, bar.top()), egui::vec2(w, bar.height()));
        x += w;
        let held = s.held_buttons[i];
        ui.painter().rect_filled(
            rect.shrink2(egui::vec2(gap / 2.0, 0.0)),
            8.0,
            if held {
                ui.visuals().selection.bg_fill
            } else {
                fill
            },
        );
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(12.0),
            egui::Color32::from_white_alpha(if held { 255 } else { 170 }),
        );
        rect
    })
}

/// Android's Back button (winit calls it BrowserBack).
pub(crate) fn is_back(event: &KeyEvent) -> bool {
    use winit::keyboard::{Key, NamedKey};
    cfg!(target_os = "android")
        && matches!(
            event.logical_key,
            Key::Named(NamedKey::BrowserBack | NamedKey::GoBack)
        )
}

/// The codecs to ask for at 4:4:4: those FFmpeg decodes here (in hardware
/// where it can, else in software). Not on Android, whose decoders rarely
/// can, nor for PyroWave (4:2:0 only for now).
fn full_chroma_codecs(wanted: bool) -> Vec<oriel_proto::Codec> {
    if wanted && !cfg!(target_os = "android") {
        vec![
            oriel_proto::Codec::Hevc,
            oriel_proto::Codec::H264,
            oriel_proto::Codec::PyroWave,
        ]
    } else {
        Vec::new()
    }
}

/// The codecs to ask the host for: the choice, minus PyroWave where this
/// client cannot decode it (macOS, Android, or the library is missing).
fn offered_codecs(choice: &str) -> (Vec<oriel_proto::Codec>, bool) {
    let (mut codecs, auto) = crate::config::codec_choice(choice);
    if codecs.contains(&oriel_proto::Codec::PyroWave) && !oriel_media::pyrowave_available() {
        tracing::info!("PyroWave cannot be decoded here; not offering it");
        codecs.retain(|c| *c != oriel_proto::Codec::PyroWave);
        return (codecs, false);
    }
    (codecs, auto)
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_modifiers_released_unseen() {
        use oriel_proto::keys;
        use winit::keyboard::ModifiersState;
        let down = [
            keys::CONTROL_LEFT,
            keys::SHIFT_RIGHT,
            keys::META_LEFT,
            keys::ENTER,
        ]
        .into();
        let lost = |state| {
            let mut lost = super::lost_modifiers(&down, state);
            lost.sort();
            lost
        };
        assert_eq!(
            lost(ModifiersState::empty()),
            [keys::CONTROL_LEFT, keys::META_LEFT, keys::SHIFT_RIGHT]
        );
        assert_eq!(
            lost(ModifiersState::CONTROL | ModifiersState::SHIFT),
            [keys::META_LEFT]
        );
        assert!(
            lost(ModifiersState::CONTROL | ModifiersState::SHIFT | ModifiersState::SUPER)
                .is_empty()
        );
    }

    #[test]
    fn this_screen_sizes_the_extra_display_from_the_start() {
        use super::ViewerOptions;
        use crate::config::{ClientConfig, Screen};
        use oriel_proto::VirtualMode;
        let mut config = ClientConfig::default();
        let h = config.host_mut("pc");
        h.virtual_display = Some("1920x1080@120".into());
        h.resolution = Some("client".into());
        let screen = Screen::new(Some("DP-1".into()), (1920, 1200));
        let mut o = ViewerOptions::from_config("pc", config.clone(), None);
        assert_eq!(o.settings.resolution, None);
        o.fit_screen(Some(&screen));
        assert_eq!(o.settings.resolution, Some((1920, 1200)));
        let mode = VirtualMode {
            width: 1920,
            height: 1200,
            refresh_hz: 120,
        };
        assert_eq!(o.settings.virtual_display, Some(mode));
        // So does the scale chosen on that screen.
        let mut scaled = config.clone();
        scaled
            .host_mut("pc")
            .set_scale_on(Some(screen.id.as_str()), 0.5);
        let mut o = ViewerOptions::from_config("pc", scaled, None);
        o.fit_screen(Some(&screen));
        assert_eq!(o.settings.resolution, Some((960, 600)));
        // A phone that will be turned sideways is measured that way.
        let mut turned = config.clone();
        turned.host_mut("pc").landscape = Some(true);
        let mut o = ViewerOptions::from_config("pc", turned, None);
        let upright = Screen::new(Some("phone".into()), (1080, 2400));
        o.fit_screen(Some(&upright));
        assert_eq!(o.settings.resolution, Some((2400, 1080)));
        // Not knowing the screen leaves the saved size to the window.
        let mut o = ViewerOptions::from_config("pc", config.clone(), None);
        o.fit_screen(None);
        assert_eq!(o.settings.resolution, None);
        assert_eq!(o.settings.virtual_display.map(|m| m.height), Some(1080));
        // A fixed size stays as it is.
        config.host_mut("pc").resolution = Some("1280x720".into());
        let mut o = ViewerOptions::from_config("pc", config, None);
        o.fit_screen(Some(&screen));
        assert_eq!(o.settings.resolution, Some((1280, 720)));
        assert_eq!(o.settings.virtual_display.map(|m| m.height), Some(1080));
    }

    /// Clicks on a button with `sense` after `keys` were typed (each
    /// pressed and released in its own pass).
    fn clicks_after(sense: egui::Sense, keys: &[egui::Key]) -> bool {
        let ctx = egui::Context::default();
        let mut clicked = false;
        let mut pass = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::Area::new(egui::Id::unique("button")).show(ui.ctx(), |ui| {
                    let (_, response) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), sense);
                    clicked |= response.clicked();
                });
            });
            output.textures_delta.clear();
        };
        pass(vec![]);
        for &key in keys {
            for pressed in [true, false] {
                pass(vec![egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed,
                    repeat: false,
                    modifiers: Default::default(),
                }]);
            }
        }
        clicked
    }

    #[test]
    fn typing_does_not_press_the_menu_button() {
        use egui::Key::{Enter, Space, Tab};
        assert!(clicks_after(egui::Sense::click_and_drag(), &[Tab, Space]));
        assert!(!clicks_after(super::MENU_BUTTON_SENSE, &[Tab, Space]));
        assert!(!clicks_after(super::MENU_BUTTON_SENSE, &[Tab, Tab, Enter]));
    }
}
