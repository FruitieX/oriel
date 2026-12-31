//! The network side of a streaming session: control messages, video
//! frames, datagrams and input. Runs on the tokio runtime and reports to
//! the UI through a callback.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use oriel_net::{ControlStream, read_frame, read_known, write_msg};
use oriel_proto::{
    ClientMsg, Datagram, HostMsg, InputEvent, MAIN_SURFACE, StreamSettings, SurfaceId,
    SurfaceSource, fec,
};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::{decode, stats::Stats};

pub enum UiEvent {
    Host(HostMsg),
    CursorPosition {
        surface: SurfaceId,
        x: i32,
        y: i32,
    },
    FrameReady,
    /// Android: typed text, insets or the keyboard changed (see
    /// `crate::android`).
    Platform,
    /// Android: Back (button or gesture), which arrives as a callback
    /// rather than a key from Android 13 on (see `OrielActivity`).
    Back,
    /// Android: touches, the mouse, keys (see `crate::android`).
    #[cfg(target_os = "android")]
    Input(crate::android::Input),
    /// Background work (the hub account) has news for the launcher.
    Refresh,
    /// Keys were taken by the Windows keyboard hook.
    HookKeys,
    /// The connection ended. `retry` when it was lost (timeout, network)
    /// rather than closed on purpose.
    Closed {
        reason: String,
        retry: bool,
    },
}

/// An event in the app's loop, which the start window and the viewers share.
pub struct AppEvent {
    /// The viewer it is for; none for the start window (or, on Android,
    /// whichever has the window).
    pub viewer: Option<u64>,
    pub event: UiEvent,
}

/// How long a frame stream may make no progress before it is skipped.
const FRAME_STALL: Duration = Duration::from_secs(1);

pub type Sink = Arc<dyn Fn(UiEvent) + Send + Sync>;

/// Handle the UI uses to talk to the session.
#[derive(Clone)]
pub struct Session {
    pub conn: quinn::Connection,
    ctl: mpsc::UnboundedSender<ClientMsg>,
    input: mpsc::UnboundedSender<InputEvent>,
    /// The main surface's frames and statistics.
    pub frames: decode::FrameSlot,
    pub stats: Arc<Mutex<Stats>>,
    decoders: Decoders,
    sink: Sink,
    pub clock: Arc<Mutex<crate::stats::ClockSync>>,
    /// When the host last answered a ping.
    pub last_pong: Arc<Mutex<Instant>>,
    /// The renderer offers zero-copy decoding here once it exists.
    pub interop: decode::InteropSlot,
    /// Gamepads are forwarded only while the viewer window has focus.
    pub focused: Arc<std::sync::atomic::AtomicBool>,
    /// Decode in hardware where possible; the decoder follows changes.
    pub hardware_decode: Arc<std::sync::atomic::AtomicBool>,
    mic: Arc<Mutex<Microphone>>,
    speaker: Arc<Mutex<Speaker>>,
    gamepads: Arc<Mutex<Gamepads>>,
    rt: tokio::runtime::Handle,
}

impl Session {
    pub fn send(&self, msg: ClientMsg) {
        let _ = self.ctl.send(msg);
    }

    /// Stream another display as well, as surface `id` (the host speaks
    /// [`oriel_proto::MULTI_SURFACE_PROTOCOL`] or later).
    pub fn add_surface(&self, id: SurfaceId, source: SurfaceSource) -> SurfaceFrames {
        let surface = self.spawn_decoder(id);
        self.send(ClientMsg::AddSurface { id, source });
        surface
    }

    /// Show something else on an added surface.
    pub fn switch_surface(&self, id: SurfaceId, source: SurfaceSource) {
        self.send(ClientMsg::AddSurface { id, source });
    }

    pub fn remove_surface(&self, id: SurfaceId) {
        self.send(ClientMsg::RemoveSurface { id });
        self.decoders.lock().remove(&id);
    }

    fn spawn_decoder(&self, id: SurfaceId) -> SurfaceFrames {
        let surface = SurfaceFrames::default();
        let decoder = decode::spawn(
            id,
            self.conn.clone(),
            self.ctl.clone(),
            surface.frames.clone(),
            surface.stats.clone(),
            self.hardware_decode.clone(),
            self.interop.clone(),
            self.sink.clone(),
        );
        self.decoders.lock().insert(id, decoder);
        surface
    }

    pub fn input(&self, event: InputEvent) {
        let _ = self.input.send(event);
    }

    /// Start or stop sending the microphone, from `device`.
    pub fn set_microphone(&self, on: bool, device: Option<String>) -> Result<()> {
        let mut mic = self.mic.lock();
        if mic.device != device {
            mic.device = device;
            mic.capture = None;
        }
        mic.set(on)
    }

    /// Play the host's sound on `device`, or (`None`) stop it.
    pub fn set_speaker(&self, device: Option<Option<String>>) -> Result<()> {
        self.speaker.lock().set(device)
    }

    pub fn audio_stats(&self) -> Option<oriel_audio::PlayerStats> {
        // Locked for as long as the device takes to open.
        Some(*self.speaker.try_lock()?.player.as_ref()?.0.stats.lock())
    }

    /// Forward gamepads (while the window has focus) or not.
    pub fn set_gamepads(&self, on: bool) {
        self.gamepads.lock().set(on);
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    pub fn close(&self) {
        self.send(ClientMsg::Bye);
        let conn = self.conn.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.close(0u32.into(), b"bye");
        });
    }
}

/// The decoder of each surface streamed.
type Decoders =
    Arc<Mutex<std::collections::HashMap<SurfaceId, crossbeam_channel::Sender<decode::Job>>>>;

/// An added surface's decoded frames and statistics.
#[derive(Clone, Default)]
pub struct SurfaceFrames {
    pub frames: decode::FrameSlot,
    pub stats: Arc<Mutex<Stats>>,
}

/// What a session asks for and uses locally.
pub struct SessionOptions {
    pub settings: StreamSettings,
    /// `settings` were sent already, when connecting.
    pub started: bool,
    /// The renderer's zero-copy decoding, when there is a renderer yet.
    pub interop: decode::InteropSlot,
    pub hardware_decode: bool,
    /// Local output for the host's sound (`None`: the default device).
    pub playback_device: Option<String>,
    /// Forward local gamepads while the viewer has focus.
    pub gamepads: bool,
    /// Send the microphone from the start.
    pub microphone: bool,
    /// Which input (`None`: the default one).
    pub microphone_device: Option<String>,
}

/// Where the host's sound plays.
struct Speaker {
    player: Option<(oriel_audio::Player, Option<String>)>,
}

impl Speaker {
    fn set(&mut self, device: Option<Option<String>>) -> Result<()> {
        let Some(device) = device else {
            self.player = None;
            return Ok(());
        };
        if self.player.as_ref().is_some_and(|(_, d)| *d == device) {
            return Ok(());
        }
        // Close the old output before opening the new one.
        self.player = None;
        let player = oriel_audio::Player::start(oriel_audio::Output::Device(device.clone()))?;
        self.player = Some((player, device));
        Ok(())
    }
}

/// Gamepad forwarding, started on first use.
struct Gamepads {
    conn: quinn::Connection,
    ctl: mpsc::UnboundedSender<ClientMsg>,
    focused: Arc<std::sync::atomic::AtomicBool>,
    enabled: Arc<std::sync::atomic::AtomicBool>,
    rumble: Option<crate::gamepad::RumbleSender>,
}

impl Gamepads {
    fn set(&mut self, on: bool) {
        self.enabled.store(on, std::sync::atomic::Ordering::Relaxed);
        if on && self.rumble.is_none() {
            self.rumble = Some(crate::gamepad::spawn(
                self.conn.clone(),
                self.ctl.clone(),
                self.focused.clone(),
                self.enabled.clone(),
            ));
        }
    }
}

/// The local microphone, sent to the host while on.
struct Microphone {
    conn: quinn::Connection,
    device: Option<String>,
    /// Continues across on/off, so the host never sees stale packets.
    seq: Arc<std::sync::atomic::AtomicU32>,
    capture: Option<oriel_audio::Capture>,
}

impl Microphone {
    fn set(&mut self, on: bool) -> Result<()> {
        if !on {
            self.capture = None;
            return Ok(());
        }
        if self.capture.is_some() {
            return Ok(());
        }
        let (conn, seq) = (self.conn.clone(), self.seq.clone());
        self.capture = Some(oriel_audio::start_capture(
            oriel_audio::CaptureSource::Microphone(self.device.clone()),
            64_000,
            move |data| {
                let seq = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Ok(bytes) = oriel_proto::encode(&Datagram::Microphone { seq, data }) {
                    let _ = conn.send_datagram(bytes.into());
                }
            },
        )?);
        Ok(())
    }
}

pub fn start(
    rt: &tokio::runtime::Handle,
    conn: quinn::Connection,
    ctl: ControlStream,
    options: SessionOptions,
    sink: Sink,
) -> Session {
    let SessionOptions {
        settings,
        started,
        interop,
        hardware_decode,
        playback_device,
        gamepads,
        microphone,
        microphone_device,
    } = options;
    let mic = Arc::new(Mutex::new(Microphone {
        conn: conn.clone(),
        device: microphone_device,
        seq: Default::default(),
        capture: None,
    }));
    let _guard = rt.enter();
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<InputEvent>();
    let stats = Arc::new(Mutex::new(Stats::default()));
    let frames = decode::FrameSlot::default();
    let hardware_decode = Arc::new(std::sync::atomic::AtomicBool::new(hardware_decode));
    let decoder = decode::spawn(
        MAIN_SURFACE,
        conn.clone(),
        ctl_tx.clone(),
        frames.clone(),
        stats.clone(),
        hardware_decode.clone(),
        interop.clone(),
        sink.clone(),
    );
    let decoders: Decoders = Arc::new(Mutex::new([(MAIN_SURFACE, decoder)].into()));

    let speaker = Arc::new(Mutex::new(Speaker { player: None }));
    // Opening audio devices can take a while; the picture does not wait.
    let play = settings.audio.then_some(playback_device);
    if play.is_some() || microphone {
        let (speaker, mic) = (speaker.clone(), mic.clone());
        std::thread::Builder::new()
            .name("oriel-audio-open".into())
            .spawn(move || {
                if let Some(device) = play
                    && let Err(e) = speaker.lock().set(Some(device))
                {
                    tracing::warn!("no audio output: {e:#}");
                }
                if microphone && let Err(e) = mic.lock().set(true) {
                    tracing::warn!("no microphone: {e:#}");
                }
            })
            .expect("spawn audio thread");
    }

    let ControlStream { mut send, mut recv } = ctl;
    if !started {
        let _ = ctl_tx.send(ClientMsg::StartStream(settings));
    }
    tokio::spawn(async move {
        while let Some(msg) = ctl_rx.recv().await {
            if write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });

    // Clock sync: ping once a second, keep the tightest round trip.
    let clock = Arc::new(Mutex::new(crate::stats::ClockSync::default()));
    let pings: Arc<Mutex<std::collections::HashMap<u64, Instant>>> = Default::default();
    let ping_tx = ctl_tx.clone();
    let ping_times = pings.clone();
    tokio::spawn(async move {
        for id in 0u64.. {
            ping_times.lock().insert(id, Instant::now());
            if ping_tx.send(ClientMsg::Ping { id }).is_err() {
                break;
            }
            ping_times.lock().retain(|k, _| id.saturating_sub(*k) < 10);
            tokio::time::sleep(Duration::from_millis(if id < 5 { 100 } else { 1000 })).await;
        }
    });

    let focused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pads = Arc::new(Mutex::new(Gamepads {
        conn: conn.clone(),
        ctl: ctl_tx.clone(),
        focused: focused.clone(),
        enabled: Default::default(),
        rumble: None,
    }));
    pads.lock().set(gamepads);
    let rumble_pads = pads.clone();

    // Images on the clipboard (text goes through the window system).
    let image_tx = ctl_tx.clone();
    let clipboard = oriel_clipboard::start(
        oriel_clipboard::Options {
            text: false,
            active: Some(focused.clone()),
        },
        move |content| {
            if let oriel_clipboard::Content::Image(png) = content {
                let _ = image_tx.send(ClientMsg::ClipboardImage { png });
            }
        },
    );

    let reader_sink = sink.clone();
    let reader_clock = clock.clone();
    let last_pong = Arc::new(Mutex::new(Instant::now()));
    let reader_pong = last_pong.clone();
    tokio::spawn(async move {
        while let Ok(Some(msg)) = read_known::<HostMsg>(&mut recv).await {
            if let HostMsg::Pong { id, host_us } = msg {
                *reader_pong.lock() = Instant::now();
                if let Some(sent) = pings.lock().remove(&id) {
                    reader_clock.lock().sample(sent, Instant::now(), host_us);
                }
                continue;
            }
            if let HostMsg::ClipboardImage { png } = msg {
                if png.len() <= oriel_clipboard::MAX_IMAGE {
                    let _ = clipboard.set.send(oriel_clipboard::Content::Image(png));
                }
                continue;
            }
            if let HostMsg::Rumble { pad, strong, weak } = msg {
                if let Some(r) = &rumble_pads.lock().rumble {
                    let _ = r.send((pad, strong, weak));
                }
                continue;
            }
            reader_sink(UiEvent::Host(msg));
        }
    });

    let input_conn = conn.clone();
    tokio::spawn(async move {
        let result: Result<()> = async {
            let mut stream = input_conn.open_uni().await?;
            // Input jumps the queue ahead of anything else we send.
            stream.set_priority(i32::MAX)?;
            while let Some(event) = input_rx.recv().await {
                let mut batch = oriel_proto::encode_framed(&event)?;
                while let Ok(more) = input_rx.try_recv() {
                    batch.extend(oriel_proto::encode_framed(&more)?);
                }
                stream.write_all(&batch).await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::debug!("input stream ended: {e:#}");
        }
    });

    let recovery = ctl_tx.clone();
    let frame_conn = conn.clone();
    let frame_decoders = decoders.clone();
    let frame_stats = stats.clone();
    let frame_clock = clock.clone();
    // Debugging aid: emulate a link of this many kbit/s.
    let limit_kbps: Option<u64> = std::env::var("ORIEL_DEBUG_LIMIT_KBPS")
        .ok()
        .and_then(|v| v.parse().ok());
    // Debugging aid: hold up every third frame this many ms (jitter).
    let jitter_ms: Option<u64> = std::env::var("ORIEL_DEBUG_JITTER_MS")
        .ok()
        .and_then(|v| v.parse().ok());
    // Where the frame reader is, for the stall log below.
    let reading: Arc<Mutex<(Instant, String)>> = Arc::new(Mutex::new((
        Instant::now(),
        "waiting for a frame stream".into(),
    )));
    {
        let reading = reading.clone();
        let conn = frame_conn.clone();
        tokio::spawn(async move {
            let mut stalled = false;
            while conn.close_reason().is_none() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let (since, what) = reading.lock().clone();
                let stats = conn.stats();
                let path = stats.path;
                // Once per second, including quiet periods when the host
                // can compare totals with few packets in flight.
                if let Ok(bytes) =
                    oriel_proto::encode(&Datagram::ReceivedDatagrams(stats.udp_rx.datagrams))
                {
                    let _ = conn.send_datagram(bytes.into());
                }
                // A still screen sends nothing: only a stream that stops
                // midway is a stall. Waiting for streams is logged at
                // debug, with the link's state either way.
                let midway = !what.starts_with("waiting");
                if !stalled && since.elapsed() > Duration::from_secs(2) {
                    stalled = true;
                    // The host reports being held up by flow control
                    // (DATA_BLOCKED: the whole connection; STREAM_DATA_BLOCKED:
                    // one stream; STREAMS_BLOCKED: no stream ids left).
                    let msg = format!(
                        "frame reader {what} for {:.1} s (rtt {:?}, cwnd {}, lost {} of {} packets, \
                         congestion events {}; host blocked by flow control: connection {}, \
                         stream {}, stream ids {}; we granted max_data {} max_stream_data {} \
                         max_streams {})",
                        since.elapsed().as_secs_f32(),
                        path.rtt,
                        path.cwnd,
                        path.lost_packets,
                        path.sent_packets,
                        path.congestion_events,
                        stats.frame_rx.data_blocked,
                        stats.frame_rx.stream_data_blocked,
                        stats.frame_rx.streams_blocked_uni,
                        stats.frame_tx.max_data,
                        stats.frame_tx.max_stream_data,
                        stats.frame_tx.max_streams_uni,
                    );
                    if midway {
                        tracing::warn!("{msg}");
                    } else {
                        tracing::debug!("{msg}");
                    }
                } else if stalled && since.elapsed() < Duration::from_secs(1) {
                    stalled = false;
                    tracing::debug!("frame reader moving again");
                }
            }
        });
    }
    tokio::spawn(async move {
        let at = |what: String| *reading.lock() = (Instant::now(), what);
        // How frames arrive, for the host's automatic bitrate.
        let mut delivery = crate::delivery::DeliveryTracker::default();
        let epoch = Instant::now();
        let result: Result<()> = async {
            'frames: loop {
                at("waiting for a frame stream".into());
                let mut stream = frame_conn.accept_uni().await?;
                at(format!("reading the header of stream {}", stream.id()));
                // Keep enough time for retransmission. An obsolete delta
                // frame must not pin the whole decoder behind it.
                let budget = (frame_conn.rtt() * 3 + Duration::from_millis(50))
                    .clamp(Duration::from_millis(120), FRAME_STALL);
                let deadline = tokio::time::Instant::now() + budget;
                let prefix = match tokio::time::timeout_at(deadline, read_frame(&mut stream)).await
                {
                    Ok(Ok(Some(bytes))) => bytes,
                    Ok(_) => continue,
                    Err(_) => {
                        tracing::warn!(stream = %stream.id(), "frame header missed deadline");
                        // It does not say of which surface.
                        for &id in frame_decoders.lock().keys() {
                            let _ = recovery.send(decode::keyframe_request(id));
                        }
                        continue;
                    }
                };
                let Ok((header, mut protected, sent_us)) = fec::parse(&prefix) else {
                    continue;
                };
                at(format!(
                    "reading frame {} (stream {})",
                    header.seq,
                    stream.id()
                ));
                let started_us = epoch.elapsed().as_micros() as i64;
                let local_us = frame_clock.lock().local_us(Instant::now());
                frame_stats.lock().arrived(header.capture_us, local_us);
                // Keyframes may be large and are our recovery point.
                // Give those the original no-progress timeout.
                let mut data = Vec::new();
                loop {
                    let until = if header.keyframe {
                        tokio::time::Instant::now() + FRAME_STALL
                    } else {
                        deadline
                    };
                    let read = stream.read_chunk(1 << 20, protected.is_none());
                    match tokio::time::timeout_at(until, read).await {
                        Ok(Ok(Some(chunk))) => {
                            if let Some(pic) = protected.as_mut() {
                                let offset =
                                    usize::try_from(chunk.offset)?.checked_sub(4 + prefix.len());
                                match offset.and_then(|off| pic.push(off, &chunk.bytes)) {
                                    Some(fec::Progress::Waiting) => continue,
                                    Some(fec::Progress::Repaired) => {
                                        tracing::debug!(seq = header.seq, "repaired video frame");
                                        frame_stats.lock().repaired += 1;
                                    }
                                    Some(fec::Progress::Complete) => {}
                                    None => continue 'frames,
                                }
                                data = protected.take().unwrap().finish();
                                break;
                            }
                            data.extend_from_slice(&chunk.bytes);
                            if data.len() > 256 * 1024 * 1024 {
                                anyhow::bail!("frame {} is too large", header.seq);
                            }
                        }
                        Ok(Ok(None)) if protected.is_some() => continue 'frames,
                        Ok(Ok(None)) => break,
                        Ok(Err(quinn::ReadError::ConnectionLost(e))) => return Err(e.into()),
                        Ok(Err(e)) => {
                            tracing::warn!(seq = header.seq, "frame lost: {e}");
                            continue 'frames;
                        }
                        Err(_) => {
                            tracing::warn!(seq = header.seq, "frame missed deadline");
                            let _ = recovery.send(decode::keyframe_request(header.surface));
                            let _ = stream.stop(0u32.into());
                            continue 'frames;
                        }
                    }
                }
                drop(stream); // Stop any outstanding retransmission after repair.
                if let Some(ms) = jitter_ms
                    && header.seq.is_multiple_of(3)
                {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                if let Some(kbps) = limit_kbps {
                    let secs = data.len() as f64 * 8.0 / (kbps as f64 * 1000.0);
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                }
                let now = Instant::now();
                delivery.arrived(&header, sent_us, data.len(), started_us, now);
                // Hosts before protocol 17 ignore it.
                if let Some(report) = delivery.report(now)
                    && let Ok(bytes) = oriel_proto::encode(&Datagram::Delivery(report))
                {
                    let _ = frame_conn.send_datagram(bytes.into());
                }
                let Some(decoder) = frame_decoders.lock().get(&header.surface).cloned() else {
                    // Of a surface removed just now.
                    continue;
                };
                if decoder.send((header, data, now)).is_err() {
                    anyhow::bail!("the decoder stopped");
                }
            }
        }
        .await;
        match result {
            Err(e) if frame_conn.close_reason().is_none() => {
                tracing::warn!("frame receiver ended: {e:#}")
            }
            _ => tracing::debug!("frame receiver ended: {result:?}"),
        }
    });

    let dg_conn = conn.clone();
    let dg_speaker = speaker.clone();
    let dg_sink = sink.clone();
    tokio::spawn(async move {
        // Audio packets per 10 s (debug), to tell "none sent" from "not
        // played".
        let mut audio = (Instant::now(), 0u32);
        while let Ok(bytes) = dg_conn.read_datagram().await {
            if audio.0.elapsed() >= Duration::from_secs(10) {
                tracing::trace!(packets = audio.1, "audio packets received in the last 10 s");
                audio = (Instant::now(), 0);
            }
            match oriel_proto::decode(&bytes) {
                Ok(Datagram::CursorPosition { surface, x, y }) => {
                    dg_sink(UiEvent::CursorPosition { surface, x, y })
                }
                Ok(Datagram::Audio { seq, data }) => {
                    audio.1 += 1;
                    // Locked while the device opens: that sound is lost.
                    if let Some(speaker) = dg_speaker.try_lock()
                        && let Some((p, _)) = &speaker.player
                    {
                        p.push(seq, data);
                    }
                }
                _ => {}
            }
        }
    });

    let closed_conn = conn.clone();
    let closed_sink = sink.clone();
    tokio::spawn(async move {
        let reason = closed_conn.closed().await;
        let (reason, retry) = match reason {
            quinn::ConnectionError::ApplicationClosed(c) => {
                (String::from_utf8_lossy(&c.reason).into_owned(), false)
            }
            quinn::ConnectionError::LocallyClosed => ("disconnected".into(), false),
            quinn::ConnectionError::TimedOut => ("connection timed out".into(), true),
            other => (other.to_string(), true),
        };
        closed_sink(UiEvent::Closed { reason, retry });
    });

    Session {
        conn,
        ctl: ctl_tx,
        input: input_tx,
        frames,
        stats,
        decoders,
        sink,
        clock,
        last_pong,
        interop,
        focused,
        hardware_decode,
        speaker,
        gamepads: pads,
        mic,
        rt: rt.clone(),
    }
}
