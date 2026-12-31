//! The frame loop, and the connection it shows.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use glam::{Quat, Vec2, Vec3};
use openxr as xr;
use oriel_client::{
    app::ViewerOptions,
    config::ClientConfig,
    connection::{self, Reach},
    decode::FrameSlot,
    session::{self, Session, UiEvent},
    timeline::Timeline,
    video::VideoPainter,
};
use oriel_net::{Paths, TrustStore};
use oriel_proto::{
    ClientMsg, CursorShape, HostMsg, MAIN_SURFACE, MAX_SURFACES, MULTI_SURFACE_PROTOCOL, SurfaceId,
    SurfaceSource,
};

use crate::{
    config::{Config, Source},
    controllers::{Controllers, pose},
    desk::{Command, MENU, Panel, Pointer},
    input::{self, Shared},
    layout::{self, Placement, Screen},
    quad::{Alpha, Backdrop, Blitter, Capture, Picture, Place, clear, local_space},
    ui::{self, Action, Form, Surface, View},
    xr::{VIEWS, Xr},
};

/// The message panel, in points.
const MESSAGE: Vec2 = Vec2::new(520.0, 150.0);
const MESSAGE_TIME: Duration = Duration::from_secs(5);
const PROBE_EVERY: Duration = Duration::from_secs(5);
const RETRY_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Connect to this computer at the start.
    pub host: Option<String>,
    /// For tests: after this long, save what the screens show to this
    /// directory and quit.
    pub capture: Option<(PathBuf, Duration)>,
}

/// News from tasks in the background.
enum Msg {
    Connected(String, Box<connection::Connected>),
    ConnectFailed(String, String),
    Paired(String),
    PairFailed(String),
    Reach(String, Reach),
    Session(u64, UiEvent),
}

/// A screen's video.
struct Video {
    surface: SurfaceId,
    source: Source,
    frames: FrameSlot,
    painter: VideoPainter,
    picture: Option<Picture>,
}

struct Connection {
    number: u64,
    name: String,
    session: Session,
    endpoint: quinn::Endpoint,
    displays: Vec<oriel_proto::DisplayInfo>,
    virtual_displays: bool,
    several: bool,
    videos: Vec<Video>,
    shapes: HashMap<u64, CursorShape>,
}

/// The cursor's picture.
struct Cursor {
    picture: Picture,
    shape: u64,
    /// Pixels of the cursor (with a border) and where it points.
    size: Vec2,
    hotspot: Vec2,
}

struct App {
    paths: Paths,
    rt: tokio::runtime::Runtime,
    tx: crossbeam_channel::Sender<Msg>,
    rx: crossbeam_channel::Receiver<Msg>,
    commands: crossbeam_channel::Receiver<Command>,
    shared: Arc<Shared>,
    config: Config,
    interop: oriel_client::decode::InteropSlot,
    blitter: Blitter,
    connection: Option<Connection>,
    connections: u64,
    /// Being connected to.
    connecting: Option<String>,
    /// Try again then.
    retry: Option<(String, Instant)>,
    pairing: bool,
    status: Option<String>,
    hosts: Vec<(String, Option<Reach>)>,
    probed: Option<Instant>,
    form: Form,
    menu: Surface,
    message_surface: Surface,
    message: Option<(String, Instant)>,
    cursor: Option<Cursor>,
    highlight: Picture,
    /// Frames per second of the headset.
    refresh: u32,
    /// Where the head is.
    head: (Vec3, Quat),
    /// What the screens are arranged around; set when the head is first
    /// seen, and by recentring.
    origin: Option<(Vec3, Quat)>,
    menu_place: Option<Place>,
    message_place: Option<Place>,
    quit: bool,
}

pub fn run(rt: tokio::runtime::Runtime, paths: Paths, options: Options) -> Result<()> {
    let mut xr = Xr::new()?;
    let space = local_space(&xr.session, xr::ReferenceSpaceType::LOCAL)?;
    let head = local_space(&xr.session, xr::ReferenceSpaceType::VIEW)?;
    let mut controllers = Controllers::new(&xr)?;
    let (command_tx, commands) = crossbeam_channel::unbounded();
    let shared = Shared::new(command_tx);
    let config = Config::load(&paths);
    let blitter = Blitter::new(&xr.device, xr.format);
    let backdrop = Backdrop::new(&xr, &blitter)?;
    let mut highlight = Picture::new(&xr, (16, 16), false)?;
    highlight.draw(&xr, &blitter, None, |view, encoder| {
        // theme::AMBER
        clear(
            encoder,
            view,
            wgpu::Color {
                r: 1.0,
                g: 0.552,
                b: 0.074,
                a: 1.0,
            },
        );
        Vec::new()
    })?;
    let (tx, rx) = crossbeam_channel::unbounded();
    let interop = oriel_client::decode::InteropSlot::default();
    *interop.lock() = oriel_client::interop::VkInterop::new(&xr.adapter, &xr.device);
    let start = options.host.clone().or_else(|| {
        config
            .last_host
            .clone()
            .filter(|_| config.reconnect && options.capture.is_none())
    });
    let mut app = App {
        paths,
        rt,
        tx,
        rx,
        commands,
        shared: shared.clone(),
        config,
        interop,
        blitter,
        connection: None,
        connections: 0,
        connecting: None,
        retry: None,
        pairing: false,
        status: None,
        hosts: Vec::new(),
        probed: None,
        form: Form::default(),
        menu: Surface::new(&xr, MENU)?,
        message_surface: Surface::new(&xr, MESSAGE)?,
        message: None,
        cursor: None,
        highlight,
        refresh: 72,
        head: (Vec3::ZERO, Quat::IDENTITY),
        origin: None,
        menu_place: None,
        message_place: None,
        quit: false,
    };
    app.load_hosts();
    match start.filter(|h| app.hosts.iter().any(|(name, _)| name == h) || options.host.is_some()) {
        Some(host) => app.connect(host),
        None => app.open_menu(true),
    }
    let input = input::spawn(shared.clone())?;

    let started = Instant::now();
    let mut running = false;
    let mut storage = xr::EventDataBuffer::new();
    let result: Result<()> = loop {
        let mut ended = false;
        while let Some(event) = xr.instance.poll_event(&mut storage)? {
            match event {
                xr::Event::SessionStateChanged(e) => {
                    let state = e.state();
                    tracing::debug!(?state, "headset");
                    let focused = state == xr::SessionState::FOCUSED;
                    app.shared.focused.store(focused, Ordering::Relaxed);
                    match state {
                        xr::SessionState::READY => {
                            xr.session.begin(VIEWS)?;
                            running = true;
                        }
                        xr::SessionState::STOPPING => {
                            xr.session.end()?;
                            running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => ended = true,
                        _ => {}
                    }
                }
                // Recentred by the headset.
                xr::Event::ReferenceSpaceChangePending(_) => app.origin = None,
                xr::Event::InstanceLossPending(_) => ended = true,
                _ => {}
            }
        }
        if ended {
            break Ok(());
        }
        let capture = options
            .capture
            .as_ref()
            .filter(|(_, after)| started.elapsed() >= *after);
        app.background(&xr);
        if app.quit {
            if !running {
                break Ok(());
            }
            // Ends with the states above.
            app.quit = false;
            xr.session.request_exit()?;
        }
        if !running {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if let Err(e) = app.frame(
            &mut xr,
            &space,
            &head,
            &mut controllers,
            &backdrop,
            capture.map(|(dir, _)| dir),
        ) {
            break Err(e);
        }
        if capture.is_some() {
            break Ok(());
        }
    };
    shared.stop();
    app.disconnect();
    let _ = input.join();
    app.save();
    // The GPU may still be at it.
    let _ = xr.device.poll(wgpu::PollType::wait_indefinitely());
    result
}

impl App {
    fn save(&self) {
        if let Err(e) = self.config.save(&self.paths) {
            tracing::warn!("cannot save the settings: {e:#}");
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        let text = text.into();
        tracing::info!("{text}");
        self.message = Some((text, Instant::now() + MESSAGE_TIME));
        self.message_place = None;
    }

    fn load_hosts(&mut self) {
        let known = TrustStore::load(&self.paths.known_hosts()).unwrap_or_default();
        self.hosts = known
            .peers
            .into_iter()
            .map(|p| {
                let reach = self
                    .hosts
                    .iter()
                    .find(|(name, _)| *name == p.name)
                    .and_then(|(_, reach)| *reach);
                (p.name, reach)
            })
            .collect();
    }

    fn probe(&mut self) {
        self.probed = Some(Instant::now());
        let (paths, tx) = (self.paths.clone(), self.tx.clone());
        self.rt.spawn(async move {
            let known = TrustStore::load(&paths.known_hosts()).unwrap_or_default();
            let found = move |name: &str, reach| {
                let _ = tx.send(Msg::Reach(name.to_string(), reach));
            };
            if let Err(e) = connection::probe(&paths, &known.peers, found).await {
                tracing::debug!("cannot look for the computers: {e:#}");
            }
        });
    }

    fn open_menu(&mut self, open: bool) {
        // Without a connection there is nothing else.
        let open = open || (self.connection.is_none() && self.connecting.is_none());
        let out = self.shared.desk.lock().open_menu(open);
        self.shared.dispatch(out);
        if open {
            self.menu_place = None;
        }
    }

    fn connect(&mut self, host: String) {
        self.disconnect();
        self.retry = None;
        self.status = Some(format!("Connecting to {host}…"));
        self.start_connecting(host);
    }

    fn start_connecting(&mut self, host: String) {
        self.connecting = Some(host.clone());
        let (paths, tx) = (self.paths.clone(), self.tx.clone());
        self.rt.spawn(async move {
            let msg = match connection::connect(&paths, &host, None, Timeline::start()).await {
                Ok(c) => Msg::Connected(host, Box::new(c)),
                Err(e) => Msg::ConnectFailed(host, format!("{e:#}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn pair(&mut self, address: String, pin: String) {
        self.pairing = true;
        self.status = Some(format!("Pairing with {address}…"));
        let (paths, tx) = (self.paths.clone(), self.tx.clone());
        self.rt.spawn(async move {
            let msg = match connection::pair(&paths, &address, &pin, None).await {
                Ok(name) => Msg::Paired(name),
                Err(e) => Msg::PairFailed(format!("{e:#}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn connected(&mut self, xr: &Xr, host: String, c: connection::Connected) {
        let config = ClientConfig::load(&self.paths).unwrap_or_default();
        let effective = config.effective(Some(&host));
        let options = ViewerOptions::from_config(&host, config, None);
        let mut settings = options.settings;
        // There is nothing but the picture here.
        settings.input_only = false;
        let several = c.host_protocol >= MULTI_SURFACE_PROTOCOL;
        let mut monitors = self.config.monitors(&host);
        if !several {
            monitors.truncate(1);
        }
        let known = |id: u32| c.displays.iter().any(|d| d.id == id);
        let main = match monitors[0].0 {
            Source::Display(id) if !known(id) => Source::Main,
            Source::Virtual(_) if !c.virtual_display => Source::Main,
            source => source,
        };
        monitors[0].0 = main;
        settings.resolution = None;
        settings.display = None;
        settings.virtual_display = None;
        match main {
            Source::Main => {}
            Source::Display(id) => settings.display = Some(id),
            Source::Virtual(mode) => settings.virtual_display = Some(mode),
        }
        // More than the headset shows is wasted, and 4:4:4 is more than its
        // decoder takes.
        settings.max_fps = settings.max_fps.min(self.refresh);
        settings.full_chroma.clear();

        self.connections += 1;
        let number = self.connections;
        let tx = self.tx.clone();
        let sink: session::Sink = Arc::new(move |event| {
            // Frames are looked for anyway.
            if !matches!(event, UiEvent::FrameReady) {
                let _ = tx.send(Msg::Session(number, event));
            }
        });
        let session = session::start(
            self.rt.handle(),
            c.conn,
            c.ctl,
            session::SessionOptions {
                settings,
                started: false,
                interop: self.interop.clone(),
                hardware_decode: options.hardware_decode,
                playback_device: effective.playback_device.clone(),
                // The headset's own controllers would be one.
                gamepads: false,
                microphone: effective.microphone,
                microphone_device: effective.microphone_device.clone(),
            },
            sink,
        );
        session.send(ClientMsg::SetAutoBitrate {
            enabled: effective.auto_bitrate,
        });
        session.send(ClientMsg::SetRateSensitivity {
            sensitivity: oriel_client::config::rate_sensitivity(&effective.rate_sensitivity),
        });
        if effective.low_latency {
            session.send(ClientMsg::SetLowLatency { enabled: true });
        }
        if effective.audio_kbps != 128 {
            session.send(ClientMsg::SetAudioBitrate {
                kbps: effective.audio_kbps,
            });
        }
        if effective.mute_host {
            session.send(ClientMsg::SetMuteHost { enabled: true });
        }
        {
            let mut desk = self.shared.desk.lock();
            desk.clear();
            desk.scroll = effective.scroll_speed;
            desk.speed = self.config.pointer_speed;
        }
        *self.shared.session.lock() = Some(session.clone());
        self.connection = Some(Connection {
            number,
            name: host.clone(),
            endpoint: c.endpoint,
            displays: c.displays,
            virtual_displays: c.virtual_display,
            several,
            videos: Vec::new(),
            shapes: HashMap::new(),
            session: session.clone(),
        });
        self.show_surface(xr, MAIN_SURFACE, monitors[0], session.frames.clone());
        for &(source, placement) in &monitors[1..] {
            self.add_screen(xr, source, Some(placement));
        }
        self.config.last_host = Some(host);
        self.status = None;
        self.store_monitors();
        // Debugging aid, as in the window.
        self.open_menu(std::env::var_os("ORIEL_DEBUG_MENU").is_some());
        if let Some(text) = (!several && c.host_protocol != oriel_proto::PROTOCOL_VERSION)
            .then_some("That computer runs an older oriel; update it to show more than one screen")
        {
            self.say(text);
        }
    }

    /// Have a place for a surface's pictures.
    fn show_surface(
        &mut self,
        xr: &Xr,
        surface: SurfaceId,
        (source, placement): (Source, Placement),
        frames: FrameSlot,
    ) {
        let Some(c) = &mut self.connection else {
            return;
        };
        c.videos.push(Video {
            surface,
            source,
            frames,
            painter: VideoPainter::new(&xr.device, &xr.queue, xr.format),
            picture: None,
        });
        let pixels = match source {
            Source::Virtual(m) => (m.width, m.height),
            _ => (1920, 1080),
        };
        self.shared.desk.lock().add(Panel {
            surface,
            screen: Screen { placement, pixels },
            cursor: None,
        });
    }

    fn add_screen(&mut self, xr: &Xr, source: Source, placement: Option<Placement>) {
        let Some(c) = &self.connection else { return };
        if !c.several {
            self.say("Update oriel on that computer to show more than one screen");
            return;
        }
        let used = |id| c.videos.iter().any(|v| v.surface == id);
        let Some(surface) = (MAIN_SURFACE + 1..=MAX_SURFACES).find(|id| !used(*id)) else {
            self.say(format!("{MAX_SURFACES} screens are the most there can be"));
            return;
        };
        let frames = c
            .session
            .add_surface(surface, surface_source(source, &c.displays));
        let placement =
            placement.unwrap_or_else(|| layout::next_to(&self.shared.desk.lock().placements()));
        self.show_surface(xr, surface, (source, placement), frames.frames);
    }

    fn remove_screen(&mut self, surface: SurfaceId) {
        let Some(c) = &mut self.connection else {
            return;
        };
        if surface == MAIN_SURFACE {
            self.say("The first screen stays; choose what it shows in the menu");
            return;
        }
        c.session.remove_surface(surface);
        c.videos.retain(|v| v.surface != surface);
        self.shared.desk.lock().remove(surface);
        self.store_monitors();
    }

    fn switch_screen(&mut self, surface: SurfaceId, source: Source) {
        let Some(c) = &mut self.connection else {
            return;
        };
        let Some(video) = c.videos.iter_mut().find(|v| v.surface == surface) else {
            return;
        };
        video.source = source;
        match (surface, surface_source(source, &c.displays)) {
            (MAIN_SURFACE, SurfaceSource::Display(id)) => {
                c.session.send(ClientMsg::SelectDisplay { id });
            }
            (MAIN_SURFACE, SurfaceSource::Virtual(mode)) => {
                c.session
                    .send(ClientMsg::SetVirtualDisplay { mode: Some(mode) });
            }
            (_, source) => c.session.switch_surface(surface, source),
        }
        self.store_monitors();
    }

    /// Remember the screens of the connected computer.
    fn store_monitors(&mut self) {
        let Some(c) = &self.connection else { return };
        let placements = self.shared.desk.lock().placements();
        let monitors: Vec<_> = c.videos.iter().map(|v| v.source).zip(placements).collect();
        self.config.set_monitors(&c.name, &monitors);
        self.save();
    }

    fn disconnect(&mut self) {
        *self.shared.session.lock() = None;
        self.shared.desk.lock().clear();
        self.connecting = None;
        if let Some(c) = self.connection.take() {
            c.session.close();
            let endpoint = c.endpoint;
            self.rt.block_on(async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                let _ =
                    tokio::time::timeout(Duration::from_millis(500), endpoint.wait_idle()).await;
            });
        }
    }

    /// Everything but drawing.
    fn background(&mut self, xr: &Xr) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Connected(host, c) if self.connecting.as_ref() == Some(&host) => {
                    self.connecting = None;
                    self.connected(xr, host, *c);
                }
                // Given up on in the meantime.
                Msg::Connected(_, c) => c.conn.close(0u32.into(), b"bye"),
                Msg::ConnectFailed(host, e) if self.connecting.as_ref() == Some(&host) => {
                    self.connecting = None;
                    if self.retry.is_some() {
                        self.retry = Some((host, Instant::now() + RETRY_EVERY));
                    } else {
                        self.status = Some(format!("Cannot connect to {host}: {e}"));
                        self.open_menu(true);
                    }
                }
                Msg::ConnectFailed(..) => {}
                Msg::Paired(name) => {
                    self.pairing = false;
                    self.form.paired();
                    self.load_hosts();
                    self.connect(name);
                }
                Msg::PairFailed(e) => {
                    self.pairing = false;
                    self.status = Some(format!("Pairing failed: {e}"));
                }
                Msg::Reach(name, reach) => {
                    if let Some((_, r)) = self.hosts.iter_mut().find(|(n, _)| *n == name) {
                        *r = Some(reach);
                    }
                }
                Msg::Session(number, event) => {
                    if self.connection.as_ref().is_some_and(|c| c.number == number) {
                        self.session_event(event);
                    }
                }
            }
        }
        while let Ok(command) = self.commands.try_recv() {
            self.command(xr, command);
        }
        if let Some((host, at)) = &self.retry
            && self.connecting.is_none()
            && *at <= Instant::now()
        {
            let host = host.clone();
            self.start_connecting(host);
        }
        if self.connection.is_none()
            && self.shared.desk.lock().menu_open()
            && self.probed.is_none_or(|t| t.elapsed() > PROBE_EVERY)
        {
            self.probe();
        }
    }

    fn command(&mut self, xr: &Xr, command: Command) {
        match command {
            Command::Menu => {
                let open = self.shared.desk.lock().menu_open();
                self.open_menu(!open);
            }
            Command::Recentre => self.origin = None,
            Command::Passthrough => {
                self.config.passthrough = !self.config.passthrough;
                if xr.passthrough().is_none() {
                    self.say("This headset cannot show the room");
                }
                self.save();
            }
            Command::Row => {
                self.shared.desk.lock().set_row();
                self.store_monitors();
            }
            Command::AddScreen => match self.connected_view().and_then(|c| ui::next_source(&c)) {
                Some(source) => {
                    self.add_screen(xr, source, None);
                    self.store_monitors();
                }
                None => self.say("That computer has no more displays to show"),
            },
            Command::RemoveScreen => {
                let surface = {
                    let desk = self.shared.desk.lock();
                    desk.current().map(|i| desk.panels[i].surface)
                };
                if let Some(surface) = surface {
                    self.remove_screen(surface);
                }
            }
            Command::Disconnect => {
                self.retry = None;
                self.disconnect();
                self.status = None;
                self.open_menu(true);
            }
            Command::Moved => self.store_monitors(),
        }
    }

    fn session_event(&mut self, event: UiEvent) {
        let Some(c) = &mut self.connection else {
            return;
        };
        match event {
            UiEvent::Host(HostMsg::SurfaceStarted(info)) => {
                tracing::info!(
                    surface = info.id,
                    width = info.width,
                    height = info.height,
                    codec = info.codec.name(),
                    encoder = info.encoder,
                    "screen started"
                );
                self.shared
                    .desk
                    .lock()
                    .resized(info.id, (info.width, info.height));
            }
            UiEvent::Host(HostMsg::SurfaceEnded { id }) if id != MAIN_SURFACE => {
                // Refused, or it failed (a notice says why).
                if c.videos.iter().any(|v| v.surface == id) {
                    self.remove_screen(id);
                }
            }
            UiEvent::Host(HostMsg::CursorShape(shape)) => {
                if c.shapes.len() > 64 {
                    c.shapes.clear();
                }
                c.shapes.insert(shape.id, shape);
            }
            UiEvent::Host(HostMsg::CursorState(state)) => {
                if let Some(p) = self.shared.desk.lock().panel_mut(state.surface) {
                    p.cursor = Some(state);
                }
            }
            UiEvent::Host(HostMsg::Notice { text }) => self.say(text),
            UiEvent::Closed { reason, retry } => {
                let host = c.name.clone();
                tracing::info!(retry, "connection ended: {reason}");
                self.disconnect();
                if retry {
                    self.say(format!("Connection to {host} lost, trying again…"));
                    self.retry = Some((host, Instant::now()));
                    self.status = Some("Reconnecting…".into());
                } else {
                    self.status = Some(reason);
                }
                self.open_menu(true);
            }
            _ => {}
        }
    }

    fn connected_view(&self) -> Option<ui::Connected<'_>> {
        Some(connected_view(self.connection.as_ref()?, &self.shared))
    }

    fn frame(
        &mut self,
        xr: &mut Xr,
        space: &xr::Space,
        head: &xr::Space,
        controllers: &mut Controllers,
        backdrop: &Backdrop,
        capture: Option<&PathBuf>,
    ) -> Result<()> {
        let state = xr.waiter.wait()?;
        xr.stream.begin()?;
        let time = state.predicted_display_time;
        let period = state.predicted_display_period.as_nanos();
        if period > 0 {
            self.refresh = ((1e9 / period as f64).round() as u32).clamp(30, 240);
        }
        let located = head.locate(space, time)?;
        let known = located.location_flags.contains(
            xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
        );
        if known {
            self.head = pose(&located.pose);
        }
        let origin = match self.origin {
            Some(origin) => origin,
            None => {
                let origin = upright(self.head);
                if known {
                    self.origin = Some(origin);
                    self.menu_place = None;
                }
                origin
            }
        };
        let menu_place = *self
            .menu_place
            .get_or_insert_with(|| in_front(self.head, -6.0, 0.9, 0.78, MENU));
        if self.shared.focused.load(Ordering::Relaxed) {
            let out = {
                let mut desk = self.shared.desk.lock();
                controllers.update(&xr.session, space, time, origin, menu_place, &mut desk)
            };
            match out {
                Ok(out) => self.shared.dispatch(out),
                Err(e) => tracing::debug!("controllers: {e:#}"),
            }
        }
        if !state.should_render && capture.is_none() {
            xr.stream.end(time, self.blend_mode(xr), &[])?;
            return Ok(());
        }

        let mut captures: Vec<(String, Option<Capture>)> = Vec::new();
        let smooth = self.config.smooth;
        for video in self.connection.iter_mut().flat_map(|c| &mut c.videos) {
            let new = video.frames.take(Instant::now());
            let redraw = new.is_some()
                || capture.is_some()
                || video.picture.as_ref().is_some_and(|p| p.smooth() != smooth);
            if let Some(ready) = new {
                video.painter.show(ready.picture);
            }
            let Some(size) = video.painter.size().filter(|_| redraw) else {
                continue;
            };
            if video
                .picture
                .as_ref()
                .is_none_or(|p| p.size != size || p.smooth() != smooth)
            {
                video.picture = Some(
                    Picture::new(xr, size, smooth)
                        .with_context(|| format!("a picture of {}×{}", size.0, size.1))?,
                );
            }
            let picture = video.picture.as_mut().expect("just made");
            let painter = &video.painter;
            let mut captured = None;
            picture.draw(
                xr,
                &self.blitter,
                capture.map(|_| &mut captured),
                |view, encoder| {
                    let mut pass = clear(encoder, view, wgpu::Color::BLACK);
                    painter.draw(&mut pass, [0.0, 0.0, 1.0, 1.0]);
                    Vec::new()
                },
            )?;
            if capture.is_some() {
                captures.push((format!("screen-{}", video.surface), captured));
            }
        }

        let menu_open = self.shared.desk.lock().menu_open();
        if menu_open {
            let mut captured = None;
            self.draw_menu(xr, capture.map(|_| &mut captured))?;
            if capture.is_some() {
                captures.push(("menu".into(), captured));
            }
        }
        if self
            .message
            .as_ref()
            .is_some_and(|(_, until)| *until < Instant::now())
        {
            self.message = None;
        }
        let arranging = self.shared.desk.lock().arranging();
        let text = match &self.message {
            _ if arranging && !menu_open => Some(
                "Drag: move · Right drag: size · Wheel: distance\nC: centre · L: line up · N: add · \
                 M: menu"
                    .to_string(),
            ),
            Some((text, _)) => Some(text.clone()),
            None => self
                .status
                .clone()
                .filter(|_| !menu_open && self.connection.is_none()),
        };
        match &text {
            Some(text) => {
                let place = *self
                    .message_place
                    .get_or_insert_with(|| in_front(self.head, -22.0, 1.0, 0.5, MESSAGE));
                // Turned away from it.
                let towards = (place.centre - self.head.0).normalize_or_zero();
                if towards.dot(self.head.1 * Vec3::NEG_Z) < 0.75 {
                    self.message_place = None;
                }
                self.message_surface
                    .update(xr, &self.blitter, Vec::new(), None, |ui| {
                        ui::message(ui, text)
                    })?;
            }
            None => self.message_place = None,
        }
        self.update_cursor(xr)?;

        // Put it together.
        let (_, views) = xr.session.locate_views(VIEWS, time, space)?;
        let backdrop_views = backdrop.views(&views);
        let backdrop_layer = xr::CompositionLayerProjection::new()
            .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
            .space(space)
            .views(&backdrop_views);
        let mut quads = Vec::new();
        {
            let desk = self.shared.desk.lock();
            let place = |screen: &Screen| Place {
                centre: origin.0 + origin.1 * screen.placement.centre(),
                rotation: origin.1 * screen.placement.rotation(),
                size: screen.size(),
            };
            let pointer = desk.pointer();
            for (i, panel) in desk.panels.iter().enumerate() {
                let Some(picture) = self
                    .connection
                    .iter()
                    .flat_map(|c| &c.videos)
                    .find(|v| v.surface == panel.surface)
                    .and_then(|v| v.picture.as_ref())
                    .filter(|p| p.ready())
                else {
                    continue;
                };
                let at = place(&panel.screen);
                if desk.arranging() && desk.current() == Some(i) && !menu_open {
                    quads.push(self.highlight.layer(
                        space,
                        Place {
                            size: at.size + 0.012 * panel.screen.placement.distance,
                            ..at
                        },
                        Alpha::Opaque,
                    ));
                }
                quads.push(picture.layer(space, at, Alpha::Opaque));
            }
            if menu_open && self.menu.picture.ready() {
                quads.push(
                    self.menu
                        .picture
                        .layer(space, menu_place, Alpha::Premultiplied),
                );
            }
            if let (Some(_), Some(at)) = (&text, self.message_place)
                && self.message_surface.picture.ready()
            {
                quads.push(
                    self.message_surface
                        .picture
                        .layer(space, at, Alpha::Premultiplied),
                );
            }
            if let Some(cursor) = &self.cursor {
                let spot = match pointer {
                    Pointer::Hidden => None,
                    // The middle of a pixel of the screen, its size there,
                    // and how far it is.
                    Pointer::Panel(i, at) => {
                        let screen = &desk.panels[i].screen;
                        let point = origin.0 + origin.1 * screen.point(at);
                        Some((point, place(screen).rotation, screen.scale()))
                    }
                    Pointer::Menu(at) => {
                        let off = (at / MENU - 0.5) * menu_place.size;
                        let point =
                            menu_place.centre + menu_place.rotation * Vec3::new(off.x, -off.y, 0.0);
                        Some((point, menu_place.rotation, menu_place.size.x / MENU.x))
                    }
                };
                if let Some((point, rotation, scale)) = spot {
                    // Not smaller than can be found again.
                    let distance = (point - self.head.0).length();
                    let least = 0.016 * distance / cursor.size.y;
                    let scale = scale.max(least);
                    let off = (cursor.size / 2.0 - cursor.hotspot) * scale;
                    quads.push(cursor.picture.layer(
                        space,
                        Place {
                            centre: point
                                + rotation * Vec3::new(off.x, -off.y, 0.0)
                                // Just in front, for runtimes that sort.
                                + rotation * Vec3::Z * 0.001,
                            rotation,
                            size: cursor.size * scale,
                        },
                        Alpha::Premultiplied,
                    ));
                }
            }
        }
        let mut layers: Vec<&xr::CompositionLayerBase<xr::Vulkan>> = vec![&backdrop_layer];
        // The last ones matter most.
        let skip = (quads.len() + 1).saturating_sub(xr.max_layers.max(2));
        layers.extend(quads.iter().skip(skip).map(|q| &**q));
        xr.stream.end(time, self.blend_mode(xr), &layers)?;
        if let Some(dir) = capture {
            save_captures(&xr.device, dir, captures)?;
        }
        Ok(())
    }

    fn blend_mode(&self, xr: &Xr) -> xr::EnvironmentBlendMode {
        xr.passthrough()
            .filter(|_| self.config.passthrough)
            .or_else(|| {
                xr.blend_modes
                    .contains(&xr::EnvironmentBlendMode::OPAQUE)
                    .then_some(xr::EnvironmentBlendMode::OPAQUE)
            })
            .unwrap_or(xr.blend_modes[0])
    }

    fn draw_menu(&mut self, xr: &Xr, capture: Option<&mut Option<Capture>>) -> Result<()> {
        let events = std::mem::take(&mut self.shared.desk.lock().ui_events);
        let devices = self.shared.devices.lock().clone();
        let mut form = std::mem::take(&mut self.form);
        let mut config = self.config.clone();
        let mut actions = Vec::new();
        let view = View {
            hosts: &self.hosts,
            connected: self
                .connection
                .as_ref()
                .map(|c| connected_view(c, &self.shared)),
            status: self.status.as_deref(),
            busy: self.connecting.is_some() || self.pairing,
            devices: &devices,
            passthrough: xr.passthrough().is_some(),
        };
        self.menu.update(xr, &self.blitter, events, capture, |ui| {
            ui::menu(ui, &view, &mut form, &mut config, &mut actions)
        })?;
        self.form = form;
        for action in actions {
            match action {
                Action::Close => self.open_menu(false),
                Action::Connect(host) => self.connect(host),
                Action::Disconnect => self.command(xr, Command::Disconnect),
                Action::Quit => self.quit = true,
                Action::Pair { address, pin } => self.pair(address, pin),
                Action::Add(source) => {
                    self.add_screen(xr, source, None);
                    self.store_monitors();
                }
                Action::Remove(surface) => self.remove_screen(surface),
                Action::Show(surface, source) => self.switch_screen(surface, source),
                Action::Recentre => self.command(xr, Command::Recentre),
                Action::Row => self.command(xr, Command::Row),
                Action::Save => {
                    self.config = config.clone();
                    self.shared.desk.lock().speed = config.pointer_speed;
                    self.save();
                }
            }
        }
        Ok(())
    }

    /// Have the picture of the cursor now shown.
    fn update_cursor(&mut self, xr: &Xr) -> Result<()> {
        let arrow = arrow();
        let shape = {
            let desk = self.shared.desk.lock();
            let shape = match desk.pointer() {
                Pointer::Panel(i, _) => desk.panels[i].cursor.map(|c| c.shape),
                _ => None,
            };
            shape
                .and_then(|id| self.connection.as_ref()?.shapes.get(&id))
                .filter(|s| s.width > 0 && s.height > 0)
                .unwrap_or(&arrow)
        };
        if self.cursor.as_ref().is_some_and(|c| c.shape == shape.id) {
            return Ok(());
        }
        // A border, or its edge would be cut off where it is scaled.
        let size = (shape.width + 2, shape.height + 2);
        let mut rgba = vec![0u8; (size.0 * size.1 * 4) as usize];
        for y in 0..shape.height as usize {
            for x in 0..shape.width as usize {
                let from = (y * shape.width as usize + x) * 4;
                let to = ((y + 1) * size.0 as usize + x + 1) * 4;
                let Some(px) = shape.rgba.get(from..from + 4) else {
                    continue;
                };
                rgba[to..to + 4].copy_from_slice(&premultiply(px));
            }
        }
        let texture = xr.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cursor"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        xr.queue.write_texture(
            texture.as_image_copy(),
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.0 * 4),
                rows_per_image: Some(size.1),
            },
            texture.size(),
        );
        let mut picture = match self.cursor.take() {
            Some(c) if c.picture.size == size => c.picture,
            _ => Picture::new(xr, size, false)?,
        };
        let from = texture.create_view(&Default::default());
        picture.draw(xr, &self.blitter, None, |view, encoder| {
            self.blitter.blit(&xr.device, encoder, &from, view, false);
            Vec::new()
        })?;
        self.cursor = Some(Cursor {
            picture,
            shape: shape.id,
            size: Vec2::new(size.0 as f32, size.1 as f32),
            hotspot: Vec2::new(shape.hotspot_x as f32 + 1.0, shape.hotspot_y as f32 + 1.0),
        });
        Ok(())
    }
}

fn connected_view<'a>(c: &'a Connection, shared: &Shared) -> ui::Connected<'a> {
    let desk = shared.desk.lock();
    let mut stats = c.session.stats.lock();
    let summary = stats.summary();
    ui::Connected {
        name: &c.name,
        screens: c
            .videos
            .iter()
            .map(|v| {
                let pixels = desk
                    .panels
                    .iter()
                    .find(|p| p.surface == v.surface && v.painter.size().is_some())
                    .map_or((0, 0), |p| p.screen.pixels);
                (v.surface, v.source, pixels)
            })
            .collect(),
        displays: &c.displays,
        virtual_displays: c.virtual_displays,
        several: c.several,
        stats: format!(
            "{} · {:.0} fps · {:.1} Mbit/s · decoding {:.1} ms · round trip {:.1} ms",
            stats.decoder,
            summary.fps,
            summary.mbps,
            summary.decode_ms,
            c.session.rtt().as_secs_f32() * 1000.0
        ),
    }
}

fn surface_source(source: Source, displays: &[oriel_proto::DisplayInfo]) -> SurfaceSource {
    match source {
        Source::Main => {
            SurfaceSource::Display(displays.iter().find(|d| d.primary).map_or(0, |d| d.id))
        }
        Source::Display(id) => SurfaceSource::Display(id),
        Source::Virtual(mode) => SurfaceSource::Virtual(mode),
    }
}

/// The same place, level, turned the way the head looks.
fn upright((at, rotation): (Vec3, Quat)) -> (Vec3, Quat) {
    let ahead = rotation * Vec3::NEG_Z;
    let (yaw, pitch) = layout::angles(ahead);
    // Looking straight up or down, the top of the head tells.
    let yaw = if pitch.abs() > 70.0 {
        layout::angles((rotation * Vec3::Y) * -pitch.signum()).0
    } else {
        yaw
    };
    (at, Quat::from_rotation_y(-yaw.to_radians()))
}

/// A panel before the head, `pitch` degrees up from straight ahead.
fn in_front(head: (Vec3, Quat), pitch: f32, distance: f32, width: f32, shape: Vec2) -> Place {
    let (at, rotation) = upright(head);
    let placement = Placement {
        yaw: 0.0,
        pitch,
        distance,
        width,
    };
    Place {
        centre: at + rotation * placement.centre(),
        rotation: rotation * placement.rotation(),
        size: Vec2::new(width, width * shape.y / shape.x),
    }
}

/// For blending in linear light, as the compositor does.
fn premultiply(px: &[u8]) -> [u8; 4] {
    let a = px[3] as f32 / 255.0;
    let channel = |c: u8| {
        let c = c as f32 / 255.0;
        let linear = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        } * a;
        let encoded = if linear <= 0.0031308 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round() as u8
    };
    [channel(px[0]), channel(px[1]), channel(px[2]), px[3]]
}

/// A cursor for where the host has none.
fn arrow() -> CursorShape {
    const ROWS: [&str; 16] = [
        "#          ",
        "##         ",
        "#.#        ",
        "#..#       ",
        "#...#      ",
        "#....#     ",
        "#.....#    ",
        "#......#   ",
        "#.......#  ",
        "#........# ",
        "#.....#####",
        "#..#..#    ",
        "#.# #..#   ",
        "##  #..#   ",
        "#    #..#  ",
        "      ##   ",
    ];
    let rgba = ROWS
        .iter()
        .flat_map(|r| r.bytes())
        .flat_map(|b| match b {
            b'#' => [0, 0, 0, 255],
            b'.' => [255; 4],
            _ => [0; 4],
        })
        .collect();
    CursorShape {
        id: 0,
        width: ROWS[0].len() as u32,
        height: ROWS.len() as u32,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba,
    }
}

fn save_captures(
    device: &wgpu::Device,
    dir: &PathBuf,
    captures: Vec<(String, Option<Capture>)>,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, capture) in captures {
        let Some(capture) = capture else { continue };
        let ((w, h), rgba) = capture.read(device)?;
        let path = dir.join(format!("{name}.png"));
        let file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        let mut png = png::Encoder::new(file, w, h);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header()?.write_image_data(&rgba)?;
        println!("saved {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upright_keeps_the_direction() {
        for yaw in [0.0f32, 45.0, -120.0] {
            for pitch in [0.0f32, 30.0, -85.0, 85.0] {
                for roll in [0.0f32, 20.0] {
                    let rotation = Quat::from_rotation_y(-yaw.to_radians())
                        * Quat::from_rotation_x(pitch.to_radians())
                        * Quat::from_rotation_z(roll.to_radians());
                    if pitch.abs() > 70.0 && roll != 0.0 {
                        continue;
                    }
                    let (_, q) = upright((Vec3::ONE, rotation));
                    let expected = layout::direction(yaw, 0.0);
                    assert!(
                        (q * Vec3::NEG_Z - expected).length() < 0.01,
                        "{yaw} {pitch} {roll}"
                    );
                    assert!((q * Vec3::Y - Vec3::Y).length() < 1e-4);
                }
            }
        }
    }

    #[test]
    fn what_is_in_front_faces_the_head() {
        let head = (Vec3::new(1.0, 1.6, 2.0), Quat::from_rotation_y(1.0));
        let place = in_front(head, -10.0, 1.0, 0.8, Vec2::new(4.0, 3.0));
        let to = place.centre - head.0;
        assert!((to.length() - 1.0).abs() < 1e-5);
        let hit = place.hit(head.0, to.normalize()).unwrap();
        assert!((hit - 0.5).length() < 1e-3);
        assert!((place.size.y - 0.6).abs() < 1e-6);
    }
}
