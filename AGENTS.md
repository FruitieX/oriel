# oriel development notes

Read [docs/architecture.md](docs/architecture.md) first.

## Environment

- Everything runs in `nix develop` (Rust with the Windows target, FFmpeg 8,
  mingw, Wine). The mingw compiler is deliberately not on
  `nativeBuildInputs`: its setup hook would set `CC` for native builds.
- `scripts/build-windows.sh [--release]` cross-builds into `dist/windows`
  with the FFmpeg DLLs. Bindgen for the Windows FFmpeg headers needs the
  mingw include paths but not GCC's intrinsics headers, and must skip
  clang's `immintrin.h`/`x86intrin.h` (AMX types break the generated
  bindings); the script handles both. If bindings look stale, `cargo clean
  -p ffmpeg-sys-next --target x86_64-pc-windows-gnu`.
- `scripts/package-windows.sh` builds the installer (NSIS,
  `packaging/windows/installer.nsi`) and a portable ZIP into `dist/`. The
  installer can be tested under Wine in a scratch `WINEPREFIX` (`/S` for a
  silent install; even the service installs and runs there).
- `scripts/package-macos.sh` (on a Mac) builds `dist/oriel.app` and a
  ZIP of it: the icon is rendered from `assets/oriel.svg`, the FFmpeg
  libraries and everything they load from the Nix store are copied into
  `Contents/Frameworks` (73 of them; two packages share library names,
  those get their package's name as a prefix) and relinked to `@rpath`,
  and everything is signed ad hoc, or with the keychain identity named by
  `ORIEL_CODESIGN_IDENTITY` (by default one named "oriel local signing",
  if the keychain has it). macOS ties an ad-hoc build's Screen Recording
  and Accessibility permissions to its hash, so each install loses them
  (and drops out of System Settings' lists); with a fixed identity they
  stay. To make that one, self-signed: `openssl req -x509 -newkey
  rsa:2048 -nodes -days 3650` with `extendedKeyUsage =
  critical,codeSigning`, then `security import` the PKCS#12 into the
  login keychain with `-T /usr/bin/codesign` (no trust setting needed). Resetting an ad-hoc
  build's permissions takes `tccutil reset PostEvent org.fruitiex.oriel`
  besides `Accessibility` and `ScreenCapture`. License texts go to
  `Contents/Resources/licenses` (`scripts/third-party-notices.sh`, which
  runs on Linux too). Not notarized: another Mac needs right-click →
  Open the first time. The bundle id `org.fruitiex.oriel` matches the
  config directory, so the app shares the CLI's pairings.
- `scripts/rust-notices.sh PACKAGE OUT TARGET...` writes the license
  notices of the Rust crates in a program (cargo-about: `about.toml`
  lists the accepted licenses, `packaging/notices/rust.hbs` the layout),
  then of the C code their build scripts compile in (libopus, AWS-LC,
  SQLite, …; add a section there when a new `-sys` crate vendors C). Every
  package ships it as `THIRD-PARTY-NOTICES-RUST.txt` (the Nix packages in
  `share/licenses/<name>`, the APK in `assets/licenses`); CI's checks
  generate it for all targets. The hub image's `/licenses` also covers
  its Nix closure (`nix/closure-notices.nix`, which fails the build on a
  store path it does not list).
- The dev shells remap the Cargo home to `/cargo` and the checkout to
  `/oriel` in Rust and C builds (`remapPathsHook` in `flake.nix`, via
  `CARGO_BUILD_RUSTFLAGS`, CFLAGS and the Windows target's RUSTFLAGS), so
  binaries carry no home paths: check with `strings … | grep /home/`. A
  new target-specific `CARGO_TARGET_*_RUSTFLAGS` must add
  `$ORIEL_REMAP_RUSTFLAGS`.
- PyroWave on macOS uses its native Metal port (`metal/` in the PyroWave
  repository, built by `nix/pyrowave.nix` on Darwin as
  `libpyrowave-metal.1.dylib`; the dev shell points `ORIEL_PYROWAVE_LIB`
  at it and the app bundles it next to the binary). It has no CPU decode
  call: the client decodes into shared R8 Metal textures and copies the
  planes out (`pyrowave.rs`, `mod metal`). Test it with a test-pattern host
  on the same Mac (`--codec pyrowave`) and `oriel connect … --headless`.
- The macOS host is tested by `scripts/test-macos-host.sh` (on a Mac, in
  `nix develop`; the terminal needs the Screen Recording and Accessibility
  permissions): it shares the real screen with a client on the same Mac, once
  per codec, and leaves logs and screenshots to compare in
  `dist/macos-test`. `macos.yml` runs it for pull requests and by hand
  (`gh workflow run macos.yml --ref <branch>`; artifact `macos-test`), not on
  pushes to `main`. The runner's virtual GPU has no PyroWave, so that falls
  back to HEVC there, and the script does not cover the virtual display or
  display modes.
- `scripts/test-macos-window.sh` (on a Mac, in `nix develop`, with the
  Accessibility permission) checks that the viewer's window sends keyboard
  and mouse input to the host, opened by `oriel connect` and by a click in the
  start window. winit detaches every open window when an event loop ends, so
  on macOS no window may outlive the loop it was made in: the start window and
  all viewers share one (`oriel-client/src/launcher/shell.rs`).
- Logs of the installed Mac app: `open --env ORIEL_LOG=info,oriel_host=debug
  /Applications/oriel.app --args --log-file /tmp/oriel.log`.
- Windows is tested on the owner's Windows PC through the Samba
  share: `dist/windows` is `Y:\projects\oriel\dist\windows` there. Once
  the owner has started `run-host.bat`, every `build-windows.sh` run
  redeploys automatically (the host restarts into the new build within
  seconds) and the host logs to `dist/host.log`. the owner's Linux
  workstation is paired with it, so `oriel connect <its paired name> --headless 5`
  (with that client's `ORIEL_CONFIG_DIR`) tests the real Windows host from here. Only
  release builds go to `dist/` (debug builds overflowed the Windows main
  thread stack).

## Steam Frame (VR viewer)

- `nix develop .#frame --command scripts/build-frame.sh` cross-compiles for
  ARM64 with `cargo zigbuild` against glibc 2.36 symbols and packages it with
  FFmpeg (BtbN's LGPL build) and `packaging/frame/install.sh`. The headers and
  libraries of ALSA, PipeWire and udev are nixpkgs' ARM64 ones, fetched from
  the binary cache; SteamOS has its own. The result runs under `qemu-aarch64`
  with those libraries (`-L` a directory with `lib/ld-linux-aarch64.so.1`,
  `-E LD_LIBRARY_PATH=...`): try `--version` and `connect --headless` after
  changing what is bundled.
- Without a headset: Monado's simulated one. Start `monado-service` with
  `XRT_COMPOSITOR_NULL=1` (its stdin must stay open, and `XDG_RUNTIME_DIR`
  short), then `XR_RUNTIME_JSON=<monado>/share/openxr/1/openxr_monado.json
  oriel vr <host> --capture DIR` saves what the screens show. With
  `XRT_COMPOSITOR_FORCE_WAYLAND=1` under a headless Weston (`--debug`),
  `weston-screenshooter` shows both eyes' view. `ORIEL_DEBUG_MENU=1` opens the
  menu.
- `scripts/test-vm.sh` (needs KVM) tests the V4L2 decoder against the kernel's
  virtual codec, and the keyboard and mouse input with uinput devices.
- `ORIEL_DEBUG_SURFACES=3 oriel connect <host> --headless N` streams three
  displays, the added ones virtual (`d1`: display 1 as the second).
- Facts about the Frame that the code relies on, from other people's
  measurements: SteamVR takes Vulkan 1.2 at most, has no passthrough extension
  (the room shows through `ALPHA_BLEND`, and only where a projection layer lies
  under the quads), and draws quads over projection layers in any order. The
  decoder is `/dev/video-dec0`; importing a DMA-BUF anew for every frame
  crashed its kernel.

## Android

- `nix develop .#android` has the SDK, NDK and Rust's Android targets.
  `scripts/build-android.sh` builds the Rust library with `cargo ndk`
  (`crates/oriel-android`, API 28+) and the launcher icon into
  `target/android`, then the Gradle project in `android/` (Kotlin, AGP;
  `./gradlew` fetches Gradle) packages them. Debug builds are debuggable
  (`run-as` works) and signed with `~/.android/debug.keystore`;
  `scripts/android-release.sh` signs with the release key from 1Password
  (op-agent, Agents vault). A release install cannot be updated by a
  debug-signed APK or the reverse: uninstall in between (which loses
  the app's pairings).
- The app is a NativeActivity: Rust runs in `android_main`, winit drives
  it. Kotlin (`android/app/src/main/kotlin`) does what the NDK lacks: soft
  keyboard text (an invisible editor view passes commits and composing
  changes on as diffs), window insets (edge to edge is forced from Android
  15), full screen, the clipboard, sharing the screen (`ShareService`:
  MediaProjection into a MediaCodec encoder) and being controlled
  (`OrielAccessibilityService`). Rust calls the activity's public methods
  over JNI (`oriel-client/src/android.rs`, `oriel-android/src/share.rs`);
  the native methods are in `oriel-android/src/app.rs`. Keep the
  signatures in step.
- Input does not come through winit, which makes touches of mice and drops
  hovering, wheels, buttons and gamepads: `onCreate` gives up the native
  input queue, `InputForwarder.kt` takes the activity's events, and
  `oriel-client/src/android.rs` sends them on as `UiEvent::Input`, as winit
  events where one exists. Android 16+ reports a mouse's back button only
  as Back (`InputForwarder.back` tells them apart). Test with virtual
  hardware: `adb root; adb shell uinput -` takes JSON commands (`register`,
  `delay`, `inject`) for a keyboard, mouse or gamepad.
- Push wake-ups (`Push.kt`) need the Firebase config from
  `google-services.json` (`ORIEL_GOOGLE_SERVICES_JSON` or
  `android/app/google-services.json`, not in git; `android-release.sh`
  fetches it from 1Password otherwise); without it push is off. A wake-up
  starts sharing unattended when the phone has the two adb grants in
  `docs/hub.md`, else shows a notification that starts it.
- The op-agent service account is rate limited: fetch 1Password items by
  ID, once per build, never in a retry loop.
- Android sends winit's `Resumed` only when its single window first
  appears: the launcher and viewer create their window on
  `StartCause::Init` when it already exists, drop the GPU surface on
  `Suspended`, and make a fresh egui context per window (egui sends each
  texture only once). Back arrives as `UiEvent::Back` from the activity's
  `OnBackInvokedCallback` (Android 13+; Android 16 no longer sends the
  key), and as `NamedKey::BrowserBack` on older versions: handle both.
- Targets API 37: reaching hosts on the local network needs the runtime
  `ACCESS_LOCAL_NETWORK` permission (asked for at start with
  notifications). Without it LAN connections fail (UDP `EPERM`); grant it
  in Settings or with `adb shell pm grant org.fruitiex.oriel
  android.permission.ACCESS_LOCAL_NETWORK`.
- Video: `oriel-media/src/android.rs` decodes with MediaCodec into an
  `AImageReader` and copies the YUV planes out (no FFmpeg on Android).
- Emulator: `avdmanager create avd -n oriel37 -k
  "system-images;android-37.0;google_apis;x86_64"`, then `emulator -avd
  oriel37 -no-window -gpu swiftshader_indirect`. Its Vulkan crashes the
  emulator on wgpu's shaders, so the app uses OpenGL ES there
  (`ro.hardware` = ranchu). A host on the emulator's machine is `10.0.2.2`
  from the emulator. `adb shell input tap/swipe/keyevent` drive it; `input text`
  sends key events, not the soft keyboard (tap its keys for that).
  The emulator's UDP forwarding (`adb emu redir add udp:…`) carries plain
  datagrams but not oriel's QUIC: test a shared phone from the emulator's
  own client (pair with 127.0.0.1), or on a real phone.
  On a busy machine its software rendering stalls the app for up to a
  second, which breaks gestures timed by the clock (long press, tap then
  drag): shrink the screen first (`adb shell wm size 432x960; adb shell wm
  density 168`, then restart the app). A `--test-pattern` host logs the
  input it receives with `ORIEL_LOG=oriel_host::capture::test_pattern=debug`.
  Shut the emulator down afterwards (`adb emu kill`).
- Logs: `adb logcat -s oriel` (tracing, debug level in debug builds).

## Testing without hardware

- `oriel host --test-pattern` streams a synthetic pattern that draws the
  input it receives (F9 toggles the "captured cursor" state).
- Use separate `ORIEL_CONFIG_DIR`s for host and client on one machine.
- `scripts/test-viewers.sh` clicks through several viewers in one client on
  a virtual X server, and leaves screenshots (its header says how to run it).
- `oriel connect <host> --headless N` streams without a window and prints
  stats once a second. It moves the host's mouse to exercise input; set
  `ORIEL_HEADLESS_STILL=1` against a real desktop, where hover effects
  would otherwise keep the screen changing.
- The window can be tested under a headless Weston
  (`weston --backend=headless --renderer=gl --socket=...`) with
  `--screenshot path.png`; `ORIEL_DEBUG_MENU=1` opens the menu at start;
  `ORIEL_DEBUG_DIALOG=settings[-<tab>]` or `host-settings[-<tab>]` (the
  first paired host) opens the settings on a tab, and
  `ORIEL_DEBUG_LAUNCHER_SIZE=420x400` sizes the start window.
  `ORIEL_DEBUG_UPDATE=1` shows the Windows-only update section elsewhere.
- On Linux, run `SCENARIO=loss scripts/test-mobile.sh` inside the dev
  shell for a headless 1080p60 H.264 stream in a private network namespace
  (requires unprivileged user namespaces and netem). Other scenarios are
  `lan` (1 Gbit/s, 2 ms RTT), `clean`, `jitter`, `drop` (50 → 5 → 50 Mbit/s) and `outage` (250 ms).
  Use a release build with `ORIEL_BIN=target/release/oriel` or optimize
  test pattern rendering with
  `mbx build -p oriel --config profile.dev.package.oriel-host.opt-level=3`.
  Check host capture and encode times before attributing stutter to the
  link. `ORIEL_HEADLESS_SMOOTHING=off` disables automatic playout.
  Compare with `SCENARIO=lan scripts/test-mobile.sh --low-latency`.
  Headless timings exclude the actual window and display.
- Time to the first picture: `scripts/test-connect.sh` (same requirements,
  a release build, `RTT_MS=40` for a slower link) fails over `MAX_MS`. It has
  no window, sound, hub or display mode change, which cost the most: for
  those read the client's "first picture after … ms" log line on real
  machines. A busy machine easily doubles the numbers.
- Bad networks on one machine: the client's `ORIEL_DEBUG_LIMIT_KBPS=N`
  emulates a slow link (automatic bitrate should cut within a second),
  `ORIEL_DEBUG_JITTER_MS=N` holds up every third frame (compare Smoothness
  off and automatic by the statistics' "shown ±" figure), and
  `ORIEL_DEBUG_BAD_NETWORK=1` fakes the numbers behind the warnings.
- Machines without a sound card: point `HOME` at a directory whose
  `.asoundrc` sets `pcm.!default { type null }`.
- Headless GNOME host: run `gnome-shell --headless --wayland
  --virtual-monitor 1920x1080`, `pipewire` and `wireplumber` from
  `nix shell nixpkgs#gnome-shell nixpkgs#pipewire nixpkgs#wireplumber
  nixpkgs#dbus -c dbus-run-session -- <script>` (tools from the dev shell
  mismatch Mutter: "Could not connect: Invalid argument").
- Something must change on that desktop to measure anything: `vkcube --wsi
  wayland --present_mode 2` (in the dev shell) works. Kill it afterwards;
  when its compositor goes it spins at 100% CPU and skews later runs.
- VAAPI hangs are per process: `journalctl -k | grep amdgpu` names the ring
  and process. See `settle_after_h264` in `oriel-media/src/encoder.rs` for
  the known one.
- Gamepads: the uinput tests (`gamepad` in oriel-host and oriel-client)
  need write access to `/dev/uinput` and skip without it. The owner's
  workstation has none; run the test binaries as root on a machine that does.
  `ORIEL_DEBUG_GAMEPAD=1` makes `--headless` send a synthetic controller,
  `ORIEL_DEBUG_MIC=1` its test tone as the microphone.
- Audio device routing: run a private `pipewire` and `wireplumber` (in
  `dbus-run-session`) with null sinks `oriel-sink-a`/`oriel-sink-b`, then
  `ORIEL_AUDIO_DEVICE_TEST=1 cargo test -p oriel-audio routing`. Keep
  `XDG_RUNTIME_DIR` short: PipeWire fails with "File name too long" on
  long socket paths.
- Do not test `av1_vaapi` on the workstation's Radeon 780M: Mesa accepts the
  encoder but the GPU context is reset.

## Conventions

- Work directly on `main`: commit and push there, without feature branches
  or pull requests. Pull request CI does not run then, so run the checks
  first: format, Clippy and tests, and `scripts/build-windows.sh --check` for
  shared or Windows code. A push that touches the apps publishes a release
  (`release.yml`). For macOS code, run `macos.yml` by hand on `main` after
  the push.
- UI: dialogs and the session menu use `theme.rs` (palette, frame,
  title bar with ✕, tab pills); settings are rows in `settings_ui.rs`, one
  panel for the defaults, a host's overrides and the live session. Add a
  setting there (and to `ClientConfig`, `HostPrefs`, `Effective`, and the
  viewer's `sync` if it can change live) rather than to a dialog.

- Media code calls FFmpeg through raw FFI; check field layouts against the
  FFmpeg version in the flake (8.1) when touching hwcontext structs.
- Protocol changes: bump `PROTOCOL_VERSION`. Peers with another version
  still connect (the client warns) and skip messages they cannot decode
  (`read_known`), so keep changes decodable where possible: add enum
  variants at the end, and add struct fields only at the end of a message
  (postcard ignores trailing bytes, so older peers read newer messages, not
  the reverse). `Hello`, `Welcome`'s first fields, `FrameHeader` and
  `ClientMsg::StartStream`'s tag (`START_STREAM_TAG`) must stay stable; a
  host that cannot read the stream settings refuses with "update both".
