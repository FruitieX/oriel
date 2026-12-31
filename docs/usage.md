# Using oriel

The [README](../README.md) covers installing and connecting. This page goes
through what a session can do, the Windows service, settings and the Android
app in more detail.

## In a session

- Client-side cursor: the host sends cursor images, the client's own OS cursor
  draws them, so pointing feels local even with latency. When an application
  on the host hides and confines the cursor (games), the client switches to
  relative mouse input automatically.
- A menu button opens quick actions (displays, full screen, statistics,
  Ctrl+Alt+Del, disconnect, settings); its shortcut (default
  **Ctrl+Alt+Shift+M**) opens the full menu. Drag it anywhere; Settings →
  Interface picks its look (logo and shortcut, shortcut, logo) and size, or
  hides it. While either is open, keys and shortcuts (Alt+Tab) stay local.
- Several computers at once: "Other computers…" in the menu button's quick
  actions (**Ctrl+Alt+Shift+O**) opens the start window without
  disconnecting. Each computer has a window of its own; keys, controllers and
  the clipboard go to the one in front. Clicking a connected computer brings
  its window up. (Not on Android, which shows one at a time.)
- Statistics are off, mini (frame rate, latency, bitrate) or full: choose in
  the quick actions, or press **Ctrl+Alt+Shift+S** to go through them.
- The host's display can switch to a resolution for the session: one it
  lists, or this computer's screen scaled 10–100 % (the closest mode the
  display supports, preferring the same shape). The scale is remembered for
  each screen of this computer, so a laptop's own screen can use 50 % and a
  docked monitor 100 %; it follows the window between them. Windows hosts
  set the resolution again when a monitor that slept comes back in its own
  mode. The picture starts at the display's own size and switches right
  after; the display changes back a minute after you disconnect.
- System audio (Opus) from the host output you pick in the menu, played on
  the local output chosen in Settings.
- Clipboard sync of text and images (images as PNG, up to 24 MB).
- Microphone (off by default; Settings → Sound, or the menu): the host
  sees it as "oriel microphone" on Linux, and on Windows as the recording
  end of Steam Streaming Microphone or VB-Audio Virtual Cable.
- Gamepads: the client's controllers appear on the host as Xbox 360 pads,
  with rumble, while the viewer has focus. Windows hosts need the
  [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver; Linux
  hosts need write access to `/dev/uinput`.
- Use the client as an extra display: the host creates a virtual monitor
  in the mode you pick in the menu (default: the client's screen). GNOME
  hosts work as they are; Windows hosts need the
  [SudoVDA](https://github.com/SudoMaker/SudoVDA) driver (installed by
  [Apollo](https://github.com/ClassicOldSong/Apollo/releases)'s installer;
  oriel only needs the driver, not Apollo). The client draws the host's
  cursor when the host's own mouse moves it onto that display.
- Text on a Windows host's extra display is as large as on the client's
  screen, at any resolution: use the full one for sharp text rather than a
  lower one for large text. Session settings → Text size picks another size
  or leaves the host's own. A Mac makes large extra displays Retina ones by
  itself.
- Shortcuts for the menu, fullscreen, next/previous display, statistics,
  other computers and disconnecting; rebind them in Settings → Input.
- Codecs: HEVC/H.264/AV1 through FFmpeg, and, experimentally,
  [PyroWave](https://github.com/Themaister/pyrowave) for fast LANs
  (`--codec pyrowave`, or `--codec auto` to switch between PyroWave and HEVC
  as the link allows).
- Automatic bitrate (on by default): the host lowers the bitrate within a
  fraction of a second when the network cannot carry it, and raises it again
  up to the chosen bitrate once the link is clean. The client reports how
  frames arrive: a one-way delay that climbs steadily (a queue filling up,
  unlike jitter), what the link delivered while frames waited (the cut goes
  straight there), together with ECN congestion marks, and loss only where
  it comes with a queue. "Bitrate reacts" (Settings → Video) trades
  responsiveness for steadiness on links that jitter (5G); Quickly is the
  original round-trip-based behaviour. NVENC, Quick Sync and x264 change the
  bitrate on the fly; other encoders are reopened (a keyframe), at most
  every 2 s. PyroWave keeps its own fallback to HEVC.
- **Low latency** (Settings → Video) is for Ethernet and fast, stable
  Wi-Fi. It bypasses Smoothness, submits the latest frame as soon as it
  is ready and prefers immediate display where supported. This can cause
  tearing. An updated host also allows one fewer frame in flight, which
  can make stutter more visible on uneven links. Automatic bitrate and
  loss recovery stay available. Switch it off to restore your Smoothness
  choice, or try it for one connection with `oriel connect HOST --low-latency`.
- Smoothness (Settings → Video) defaults to Automatic for new settings.
  It adds 0–25 ms of buffering as jitter changes. Off shows the newest
  frame immediately. Fixed buffers of 10–100 ms remain available. Saved
  choices, including Off, are preserved.
- On lossy links, updated hosts and clients automatically use parity to
  repair missing video data where possible. Statistics show how many
  frames were repaired. Bitrate adaptation and repair leave the desktop
  and video dimensions unchanged.
- Warnings that explain a slow stream while it lasts: a link that cannot
  carry the bitrate, packet loss, jitter, high latency, sound dropouts, a
  host that stops answering, slow encoding or decoding, and a host on
  another oriel version (which still connects), each with what to try
  (Settings → Interface: detailed, short or off).
  `ORIEL_DEBUG_BAD_NETWORK=1` fakes a bad network to see them.

## Windows installer and service

On Windows, install with the setup program: every push to `main` that
touches the app publishes one as a GitHub prerelease
(`oriel-windows-x64-setup-main-<build>-<sha>.exe`, see
[release.yml](../.github/workflows/release.yml)), and
`scripts/package-windows.sh` builds it locally. It is not code-signed, so
SmartScreen asks to confirm (More info → Run anyway). Running a newer one
updates an existing install, and so does the app itself: it asks GitHub for
a newer build when it starts and once a day (Settings → App → Check for
updates automatically turns that off; Check for updates asks right away) and
offers it in the start window and the tray menu. Update now downloads the
newest installer from GitHub, checks it against its published SHA-256 and
runs it with the same folder and components (Windows asks for administrator
rights). The setup program installs for every user in
Program Files and, by default, the hosting service (shares this computer
from startup, including the sign-in, lock and UAC screens, with a firewall
rule for UDP 48600 on private networks, and for the local subnet on
networks Windows calls Public) and the tray app at sign-in. The
app then shows and controls the service: the user who installed it can
start and stop sharing and allow pairing without a UAC prompt (others are
asked for administrator rights), and quitting the app leaves the service
running. Each pairing PIN pairs one device within ten minutes. The service
takes over the installing user's identity and paired clients, so clients
paired before keep working. A portable ZIP is built too.

Without the installer, the service can be set up by hand (in an
Administrator terminal):

```powershell
oriel.exe service install      # copies to Program Files, opens UDP 48600
oriel.exe service pair         # prints a single-use PIN valid for ten minutes
```

The service keeps its own identity and pairings in `C:\ProgramData\oriel`
(logs: `oriel-service.log`, `oriel-host.log`).

## Sharing a Mac

Build `oriel.app` on the Mac with `scripts/package-macos.sh` (in
`nix develop`), move it to Applications and click Share. macOS then asks for
two permissions, under System Settings → Privacy & Security:

- **Screen & System Audio Recording** for the picture and sound
- **Accessibility** for the mouse and keyboard

While one is missing, the app lists it with a button that opens its
settings. Quit and reopen oriel after allowing them. `oriel host` in a
terminal uses the terminal's permissions instead.

The app is signed ad hoc, so macOS may take each new build for another app:
the switches look on but nothing works. Reset them and allow oriel again:

```sh
tccutil reset ScreenCapture org.fruitiex.oriel
tccutil reset Accessibility org.fruitiex.oriel
```

What differs from other hosts:

- The extra display uses an undocumented part of macOS, which an update may
  break. It is also streamed when no display shows a picture.
- oriel keeps the displays on during a session, but does not keep a MacBook
  awake when its lid is closed.
- The app runs in your session, so there is nothing to connect to before you
  log in.
- Gamepads and the client's microphone are not passed on.
- macOS does not tell when a game captures the mouse: switch to captured
  mouse mode yourself.

## Managing pairings

Without `--pair`, the host only accepts already paired clients. `oriel hosts`,
`oriel clients`, `oriel forget`, `oriel unpair` manage pairings; `oriel info`
shows the identity, encoders and displays.

## Settings

Settings are one set of defaults plus per-computer overrides, edited in
the same panel everywhere: Settings in the start window (the defaults),
a computer tile's ⋯ menu → Settings (that computer), and the menu while
connected (that computer, applied immediately). Settings → App can start
oriel at login (in the tray on Windows, minimized elsewhere). They are
stored in `client.toml` in the config directory (`oriel info` prints it),
overrides under `[hosts.<name>]`:

```toml
menu_shortcut = "Ctrl+Alt+Shift+M"
bitrate_kbps = 50000
max_fps = 120
codecs = ["hevc", "h264"]
mouse = "auto"      # or "desktop", "captured"
audio = true

[hosts.my-desktop] # overrides for one computer
max_fps = 144
resolution = "2560x1440"  # or "client" with resolution_scale = 0.5
                          # (resolution_scales holds those set per screen)

[shortcuts]         # defaults shown; "" disables one
fullscreen = "Ctrl+Alt+Shift+F"
next_display = "Ctrl+Alt+Shift+Right"
previous_display = "Ctrl+Alt+Shift+Left"
stats = "Ctrl+Alt+Shift+S"
computers = "Ctrl+Alt+Shift+O"
disconnect = "Ctrl+Alt+Shift+Q"
```

## Android

The Android app (Android 9 and newer) connects to computers, and can also
share the phone's own screen. Video decodes in hardware (MediaCodec, asking
for low-latency decoding); PyroWave is desktop-only.

- What touches do is up to you, in the quick menu (for this computer) or
  Settings → Input (also for all of them):

  | | Tap and drag | Tap and scroll | Touchpad |
  | --- | --- | --- | --- |
  | Tap | click there | click there | click at the pointer |
  | Drag | hold the left button | scroll | move the pointer |
  | Drag with the left button | drag | hold, then drag | tap, then drag |
  | Long press | right click | right click (on lifting) | right click |

- In all of them a two-finger tap right clicks and a three-finger tap
  middle clicks.
- Two fingers pinch to zoom and pan the picture (zoom is local; the
  quick menu resets it); while the whole picture fits, they scroll. Three
  fingers scroll. On the touchpad two fingers always scroll or zoom, and a
  zoomed picture follows the pointer, which moves more finely the further
  you zoom in. "Pointer speed" is in Settings → Input.
- Scrolling goes on after a flick; a touch stops it (without clicking). The
  phone vibrates when a long press counts and when a drag starts on the
  touchpad, if touch feedback is on in Android's settings.
- "Mouse buttons" (quick menu, for the touchpad) shows a left, a middle and
  a right button: hold one while another finger moves the pointer.
- With "input only" (no picture) the whole screen is a touchpad.
- The keyboard button (bottom left) shows the phone's keyboard; what it
  types goes to the host as text, whatever the host's keyboard layout. A
  row above it adds Esc, Tab, arrows and Ctrl/Alt/Shift/Win, which latch
  for the next key (Ctrl, then C). "Key row" in the quick menu keeps it on
  the screen without the keyboard, and Settings → Input changes its keys,
  for all computers or for one: F-keys, or combinations such as Ctrl+C and
  Alt+Tab.
- A mouse, touchpad or keyboard connected to the phone works as on a
  computer, with the host's pointer shape, all mouse buttons, the wheel and
  oriel's shortcuts. When a game on the host captures the pointer, so does
  the app. Android keeps some keys for itself, such as Alt+Tab and the
  Windows key: put those on the key row.
- Gamepads connected to the phone work as on a computer, with rumble where
  Android can drive it. The microphone (Settings → Sound) works after
  Android asks for permission; there is no echo cancellation, so use
  headphones.
- Back opens or closes the menu; "Fill the screen" hides the system bars.
- "Landscape" (quick menu, or Settings → Display) keeps the screen sideways
  while connected, however you hold the phone, so a resolution that follows
  "This screen" stays landscape too. Android 16 and newer ignore it on
  tablets and unfolded phones.
- The clipboard's text syncs both ways.
