# Architecture

## Crates

| Crate | Role |
| --- | --- |
| `oriel-proto` | Wire protocol types, HID key table |
| `oriel-net` | Identity certificates, trust stores, QUIC endpoints, framing, PIN pairing |
| `oriel-media` | FFmpeg encoder/decoder (raw `ffmpeg-sys-next`) |
| `oriel-audio` | Audio capture (cpal, WASAPI loopback), Opus, jitter-buffered playback |
| `oriel-sck` | ScreenCaptureKit streams (macOS), for the screen and system sound |
| `oriel-host` | Capture backends, input injection, capture→encode pipeline, sessions |
| `oriel-client` | Viewer window (winit, wgpu, egui), decoder thread, headless mode |
| `oriel-xr` | VR viewer (Linux): OpenXR, screens in the room, evdev input |
| `oriel` | The CLI binary |

## Connection

One QUIC connection (quinn, ALPN `oriel/1`) per session. Both sides present
self-signed certificates; TLS accepts any certificate (it still proves key
possession) and the application checks the peer's SHA-256 fingerprint
against the paired devices before doing anything else.

Pairing runs SPAKE2 with the host's six-digit PIN, then both sides exchange
HMACs over *both* certificate fingerprints keyed by the SPAKE2 secret. A man
in the middle sees different certificates on each leg, so the HMACs fail.
The host disables pairing after five wrong PINs.

Streams:

- **Control** (bidirectional, client-opened): length-prefixed postcard
  `ClientMsg`/`HostMsg`.
- **Input** (unidirectional, client-opened, highest priority): ordered
  `InputEvent`s. Moves and clicks must stay ordered, so input is reliable.
- **Video**: one unidirectional stream per frame, opened in frame order with
  descending priority so older frames finish first. The client reads them
  sequentially because inter-coded video must be decoded in order. With
  protocol 21 or newer, the host can append a 1500-byte XOR parity stripe
  after the payload. A tagged extension after the unchanged frame header
  carries the original length. Protocol 23 appends a send timestamp after
  any parity metadata. It is sampled just before the first QUIC write, so
  waiting for a capture slot or preparing a frame cannot look like network
  queueing. Older clients ignore the timestamp. For older hosts the client
  estimates send time from capture time plus encode duration.
  For two seconds after packet loss, frames from 12,000 bytes up to
  (excluding) 4 MiB get parity while recent delivery reports show less
  than 25 ms of queuing. The receiver reads protected payloads by QUIC
  offset and repairs one contiguous hole of up to 1500 bytes. Header
  loss and larger gaps still rely on QUIC retransmission. Headers and
  delta frames get three round trips plus 50 ms, bounded to 120–1000 ms
  from stream acceptance. Missing the deadline triggers a keyframe request.
  Keyframe payloads retain the one-second no-progress timeout.
- **Datagrams**: cursor positions and audio host→client, `FrameAck`
  client→host.

### Time to the first picture

Nothing on the way to the first picture waits for something it does not
need:

- The client dials every address it knows at once, without waiting for the
  hub (see [hub.md](hub.md)). Once the host has proven its identity it gets
  `Hello` and `StartStream` together, before its `Welcome`.
- The viewer's window and renderer are made, hidden, while the connection
  opens (`app::Prepared`); sound devices open on their own thread.
- The host answers from an inventory of its displays, codecs and sound
  devices (`InventoryCache`), looked up again when a known client gets in
  touch. An open start window does so every 15 s.
- The host streams the display as it is first. Once the first frame is sent
  (or after one second) the session "settles": it sets the display mode the
  client asked for, switches to the virtual display (Windows, unless one is
  in use already) and starts the sound. The client therefore sees one change
  of size shortly after connecting.
- A display keeps its mode for a minute after the session (`modes::keep`),
  unless the host ended it, so a client that comes back soon sees no change.

The client logs one line per connection ("first picture after … ms") with
when each step was reached, in ms since the click (`timeline.rs`).
`scripts/test-connect.sh` measures it without a window.

## Several displays

A session starts with one surface (`MAIN_SURFACE`). The client can add up to
three more (`ClientMsg::AddSurface`): other displays, or virtual monitors of
their own. The host runs a capture → encode pipeline for each, with its own
pacing and automatic bitrate (what the client reports about the link is
divided by each surface's share of the traffic); settings apply to all. The
client has a decoder for each. Frames of all surfaces are sent, and read, in
the order they were encoded.

Positions name their surface; buttons and keys always go with the main one.
That matters under GNOME, where each surface has a Mutter session of its own
and a press and its release have to go through the same one. Virtual monitors
are numbered by surface, so that Windows and macOS remember where each was
arranged. Displays the client adds are shown only by the VR viewer so far.

## Pacing

The client requests up to 2 MiB of UDP receive space for bursts of video
before Quinn reads the socket. Direct and relayed connections use the
same tuning. Protocol 23 clients report cumulative received UDP datagrams
once a second. After new QUIC losses the host logs transport totals at most
once per ten seconds. Compare changes over several reports. Datagrams still
in flight contribute to the gap, and QUIC can mark a delayed packet lost.

The server uses Quinn's BBR congestion controller so that isolated losses
do not repeatedly cut the transport window on radio links. While video
arrives, the client reports delivery every 50 ms. The host samples every
100 ms and remembers the highest recent rate delivered without congestion
for up to ten seconds to accelerate recovery. With fresh delivery reports,
Balanced and Tolerant require a growing or elevated video queue before
cutting for packet loss or slow frame acknowledgements. A quiet sample
can include losses from a previous burst, and frame acknowledgements also
wait for decoding. ECN marks still trigger an immediate cut. Without fresh
reports the host falls back to transport and frame acknowledgements.

Automatic bitrate also paces against the recent minimum RTT or minimum
decode turnaround, whichever is longer. This keeps a sudden RTT spike
from expanding the window while frames are already queuing.

The host encodes a frame only when the screen changed, the frame-rate slot
has come, and fewer than `ceil(RTT / frame interval) + 2` frames are
unacknowledged. With `SetLowLatency` (protocol 22), the spare allowance
drops from two frames to one. Both modes clamp the window to 2–16 frames.
At 60 fps or above, low latency lets a fresh capture use its slot up to
one interval early. Each send still advances the clock by a full interval.
Acknowledgement is the client's `FrameAck` datagram after
decoding (QUIC acks can be delayed by up to 25 ms) or the stream completing.
Skipped changes are not lost: the capturer keeps the latest image and it is
encoded at the next opportunity. Encoders run with no B-frames and an
effectively infinite GOP; keyframes come at stream start and on request
(decode errors).

## Windows host

- Desktop Duplication on the adapter that owns the output; each frame is
  copied into an owned texture and released immediately.
- NVENC and AMF get that texture zero-copy through an FFmpeg D3D11 frames
  context (BGRA; the encoder converts to YUV and signals BT.601 limited in
  the VUI). Other encoders get a CPU readback converted with swscale
  (BT.709 limited).
- The cursor image comes from Desktop Duplication; "captured" means hidden
  (`GetCursorInfo`) and clipped (`GetClipCursor`) away from the full virtual
  desktop.
- Input uses `SendInput` with set-1 scancodes so the host's layout applies,
  and follows the input desktop (lock screen, UAC) when allowed.
- A session holds a display-required power request, and its injector
  starts with a one-pixel mouse move there and back: while Windows has the
  displays off it draws nothing, not even on a virtual display made for
  the session.

## Linux host (GNOME)

Mutter's own D-Bus API (`org.gnome.Mutter.RemoteDesktop` + `ScreenCast`, as
used by gnome-remote-desktop) gives a screen cast of a monitor linked to an
input session, with no permission dialog. One session is shared by the
capturer and the injector. Frames arrive over PipeWire as BGRx, with the
cursor as `SPA_META_Cursor` metadata (client-side cursor);
input goes through `Notify*` calls with evdev key and button codes. System
sound is a PipeWire capture of the default sink, or of the sink the client
chose (`target.object`). Other desktops would use
xdg-desktop-portal (ScreenCast + RemoteDesktop) behind the same interfaces.

Frames stay on the GPU where they can: the stream offers DMA-BUFs in the
layouts (format modifiers) that `oriel-media/src/dmabuf.rs` found to work.
VAAPI cannot list those, so it takes Vulkan's list for the GPU and sends a
small test image in each layout through VAAPI, once per process (about
150 ms). VAAPI then imports each captured buffer, converts it to NV12 and
encodes it; PyroWave samples the buffer in its Vulkan device. A buffer goes
back to Mutter when the next frame has replaced it and nothing encodes from
it any more. Without VAAPI and Vulkan on the same GPU (NVIDIA, software
rendering), or with `ORIEL_NO_ZERO_COPY=1`, frames come in shared memory
and are converted on the CPU, as before. `ORIEL_RENDER_NODE` picks another
GPU than the first one with a VAAPI driver.

Virtual monitors (the client as an extra display) use `RecordVirtual` with
`is-platform`, so the monitor behaves like a real one. Mutter sizes it from
the negotiated PipeWire format: a fixed `VideoSize` and a variable frame
rate (0/1) whose `maxFramerate` becomes its refresh rate (asking for a fixed
rate fails with "no more input formats"). Input follows whichever session
is current, so it moves with display switches.

On Windows the virtual monitor comes from the SudoVDA indirect display
driver (`capture/sudovda.rs`): IOCTLs on its device interface add a
monitor with a fixed GUID (so Windows remembers its placement) and return
its adapter LUID and target id, which DisplayConfig maps to the
`\\.\DISPLAYn` that Desktop Duplication captures. The host keeps one such
monitor, so sessions that ask for the extra display share it: a second
client gets it in the mode the first created it in. Sessions that create
or resize it claim a mode (`sudovda::Claim`); the newest claim is in
force, and when its session ends or leaves the display, the display goes
back to the mode of the claim before. Capture reopens at the new size.
Windows only offers the driver's own modes (all 16:9) and scaled versions of
the one the monitor was added with, so for any other mode (1920×1200, say)
the monitor is removed and added again. With "This screen" the client
puts its screen's size in the start settings (from the start window's
monitor), so the monitor is added at that size to begin with.
The driver drops all its monitors when not pinged within its watchdog
timeout, so a thread pings it while any exist. The pipeline keeps the
monitor across capture restarts (desktop switches) and resizes, and
releases it before switching to a physical display.

Testing without a desktop: run PipeWire, WirePlumber (plus a null sink for
audio) and `gnome-shell --headless --wayland --virtual-monitor 1920x1080`
inside `dbus-run-session`, then `oriel host` there (`XDG_CURRENT_DESKTOP=GNOME`).

## macOS host

ScreenCaptureKit (`oriel-sck`, `capture/macos.rs`) delivers BGRA frames in
IOSurfaces, only when the screen changed, and they stay on the GPU:

- H.264 and HEVC: `oriel-media/src/videotoolbox.rs` hands them to a
  low-latency VideoToolbox session. It does not go through FFmpeg, whose
  wrapper holds back a frame and cannot change the bitrate of a running
  encoder.
- PyroWave: a `VTPixelTransferSession` converts them to full-range NV12 for
  the Metal encoder.

Frames are relabelled from sRGB to BT.709 first (`PixelBuffer::new`).
VideoToolbox otherwise converts between the two curves, which darkens the
midtones.

System sound comes from a second ScreenCaptureKit stream
(`oriel-audio/src/mac.rs`), so it needs no permission of its own; a chosen
output device is recorded through cpal instead. Input is posted as Quartz
events (`input/macos.rs`), which macOS drops silently without the
Accessibility permission. `server::run_with` asks for the permissions when
sharing starts, as later there may be nobody at the Mac.

The virtual display is CoreGraphics' undocumented `CGVirtualDisplay`
(`capture/virtual_display.rs`), looked up at run time. As on Windows, the
session switches to it when no display shows a picture
(`Event::NoPicture`). While the lid is closed the built-in display does
not count as a display (macOS briefly turns it on after each wake, then
off again for want of an external one), so a session goes straight to the
virtual display, which macOS keeps on as it would an external monitor. A
session holds `PreventSystemSleep` (honoured on power only) and wakes the
displays when macOS darkens them anyway. With `ClientMsg::SetMirror` the
Mac's own displays mirror the virtual one (`CGConfigureDisplayMirrorOfDisplay`
for this process only), so the windows already open are on it at the
client's size; the built-in display has only 16:10 modes.

## Client

The decoder thread prefers VAAPI (Linux), D3D11VA (Windows) or VideoToolbox
(macOS) and queues decoded frames for playout. Automatic smoothing uses
the 95th percentile of excess capture-to-decode time over the last second,
capped at 25 ms. When the central 90% of those times span at most 3 ms,
the target falls to zero even if a much faster frame set the baseline.
After a second without frames, automatic smoothing starts again at zero.
At each redraw the newest due frame wins. Low latency bypasses playout
delay and draws on the frame notification. It prefers Immediate over
Mailbox when the surface supports both, falling back to FIFO when needed. On Linux with Vulkan, VAAPI
frames stay on the GPU: each is mapped to DRM PRIME (which waits for the
decode) and its NV12 planes are imported into wgpu as DMA-BUF textures,
once per decoder surface; the renderer holds the last three shown frames so
their surfaces are not reused while still sampled. Elsewhere frames are
downloaded to NV12/I420 and uploaded. The shader converts with the frame's
own matrix and range. `ORIEL_NO_ZERO_COPY=1` forces the copying paths.

The Windows host sends nothing while the screen is unchanged: Desktop
Duplication reports a frame for every present, so presents without dirty or
move rectangles are skipped. Once the screen has been still for 150 ms the
host encodes the unchanged image 30 more times: each P-frame refines the
previous lossy one (about +5 dB on text after scrolling; a keyframe under
the same rate control is far worse). PyroWave frames need no refresh.
Audio stops after 100 ms of digital silence without advancing the sequence
number, so the client sees no loss and simply re-primes its buffer. The window cursor is set to the host's cursor image; in relative mode
the pointer is locked and raw motion is sent.

On ARM (the Steam Frame) decoding goes through V4L2's stateful decoder
interface (`oriel-media/src/v4l2.rs`), in lockstep: one access unit in, its
picture out. The picture buffers are exported as DMA-BUFs once, when they are
allocated, and imported like VAAPI's; one goes back to the decoder when the
renderer drops it.

## VR viewer

`oriel vr` finds the OpenXR runtime itself (`runtime.rs`; there is no Khronos
loader on SteamOS) and has it create the Vulkan device that wgpu then uses.
Each display is drawn into a swapchain only when a new frame has been
decoded, and is shown as a quad layer, which the runtime samples once at the
latest head position. Below them is an empty projection layer, where SteamVR
shows the room (`ALPHA_BLEND`). The cursor, the menu and messages are quads
too.

Keyboards and mice are read from `/dev/input` on a thread of their own, which
sends input to the host without waiting for the frame loop. They are grabbed
while the session is focused. The pointer is the viewer's own: `desk.rs` moves
it across the screens as they are placed in the room and sends the host
absolute positions.

## Reconnecting

A connection that is lost (not closed by the host) is made again inside the
viewer (`reconnect.rs`): the window keeps the last picture, dimmed under a
"Reconnecting…" card, and a new `Session` replaces the old one with the
current settings and selected display. The card goes when the new session's
first picture arrives. Input stays local meanwhile. The same card shows
before the connection times out (10 s) when the host stops answering, and
right after this computer slept: `Instant` stands still during sleep on
Linux and macOS, so a wall clock that ran ahead of it gives sleep away.

## Input only

`StreamSettings::input_only` (the per-host "Input only" setting, `oriel
connect --input-only`) asks for a session without picture or sound, for a
computer whose own screen is in view. The host starts no capture pipeline
or audio capture and ignores display, resolution and sound requests; the
injector, clipboard, gamepads and microphone run as usual. On GNOME the
session holds a Mutter remote desktop session itself (the capturer
normally does), since input goes through it. With no picture to point
into, the client always captures the pointer and sends relative motion;
the menu shortcut releases it. The host only reads the flag when the
session starts, so the viewer reconnects when it changes.

## Microphone

The client captures its microphone like host sound (10 ms Opus,
silence suppressed) and sends `Datagram::Microphone`. On the first packet
the host starts a jitter-buffered player into a virtual microphone: on
Linux a PipeWire stream that is itself a source node (`media.class =
Audio/Source`, "oriel microphone"); on Windows the playback end of a
virtual cable (Steam Streaming Microphone, else VB-Audio CABLE Input),
since a virtual audio device needs a driver.

## Gamepads

The client reads controllers with gilrs and, while the viewer has focus,
sends each pad's full XInput-style state as a datagram on change and every
100 ms (a per-pad sequence number drops reordered ones). The host plugs in
a virtual Xbox 360 pad when a pad first reports: ViGEmBus on Windows, a
uinput device that looks like the kernel's xpad on Linux (vendor 045e,
product 028e, so SDL and games map it). Rumble goes back as
`HostMsg::Rumble` on the reliable stream: ViGEm reports motor levels;
on Linux the virtual pad accepts games' uploaded rumble effects and reports
when they play and stop.

## PyroWave and automatic codec switching

PyroWave is loaded at runtime from its C API library (built by
`nix/pyrowave.nix`; `ORIEL_PYROWAVE_LIB` overrides the path). A frame's
payload is its PyroWave packets, each prefixed with a little-endian `u32`
length. Output is full-range BT.709 4:2:0.

- Windows host (zero-copy): the captured texture is copied on the GPU into
  a D3D11 texture shared by NT handle with a PyroWave Vulkan device on the
  same adapter (LUID); a shared D3D11 fence imported as a timeline
  semaphore orders the copy before `encode_gpu_scaled`, which converts
  BGRA on the GPU.
- Client (zero-copy, Vulkan): plane textures are created in wgpu's Vulkan
  device with exportable memory, imported into a PyroWave device on the
  same GPU (device/driver UUID) and decoded into directly (a ring of three
  sets; the decoder thread waits on a timeline semaphore before handing a
  set to the renderer).
- Otherwise frames go through the CPU (swscale BGRA→YUV420P and
  `encode_cpu`; `decode_cpu_buffer_synchronous`).

With `auto_codec`, the host uses PyroWave while the RTT is below 3 ms and
falls back to the next listed codec when fewer than 75% of the captured
frames could be sent for two seconds in a row because frames were waiting on
the client. It retries PyroWave after 30 s, doubling up to 10 min.

## Windows service

`oriel service install` registers `oriel service run` as a LocalSystem
service. The service (session 0) starts `oriel host` in the active console
session with a duplicate of its SYSTEM token, restarts it when it exits or
the console session changes, and calls `SendSAS` when the host signals the
`Global\oriel-secure-attention` event. As SYSTEM the host can open the
Winlogon desktop, so capture and input follow the lock screen and UAC
prompts. Pairing is allowed for ten minutes after `oriel service pair`
writes a PIN to `pairing-pin` in the data directory.

## App, tray and development hosts

`oriel` is one app: the launcher window, the viewer, and (on Windows) a
tray icon owned by the same winit event loop. Closing the window keeps the
app in the tray; the tray lists connected clients (with disconnect),
toggles sharing and allows pairing. Sharing runs the host in-process
(`HostControl` exposes status, clients, kick and pairing). `oriel host` on
Windows is this app started hidden with sharing on.

An installed Windows app updates itself (`oriel-client/src/update.rs`,
`oriel-net/src/release.rs`) when the user agrees to: it checks at start and
daily (`check_updates`) while the launcher's loop runs, so not during a
viewer session, and failed automatic checks are only logged. A release is
newer if its tag has a higher commit count than the build (`ORIEL_BUILD`).
The installer runs elevated with `/S /RESTART`; it stops the service and
the app, replaces them and opens the app again through Explorer, so that it
is not elevated. The portable ZIP only links to the release.

Development hosts run with `--update-from <dir>`: when a new `oriel.exe`
appears there, the running copy renames its own files aside, copies the new
build next to itself and relaunches. `dist/windows/run-host.bat` installs
the build into `%LOCALAPPDATA%\oriel-dev` and starts it that way, so
`scripts/build-windows.sh` deploys to the test PC without user action.
