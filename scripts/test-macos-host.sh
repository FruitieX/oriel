#!/usr/bin/env bash
# Share a Mac's real screen with a client on the same Mac, once per codec, and
# fail if no picture or the wrong one arrives. Run it on a Mac inside
# `nix develop`; the terminal needs the Screen Recording and Accessibility
# permissions. Logs and screenshots go to the directory given (default:
# dist/macos-test).
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mkdir -p "${1:-dist/macos-test}" && cd "${1:-dist/macos-test}" && pwd)
bin=$(pwd)/target/${PROFILE:-release}/oriel
port=48611
export ORIEL_LOG=${ORIEL_LOG:-info,oriel_host=debug,oriel_media=debug,oriel_audio=debug} NO_COLOR=1

# A window in known colours with something moving in it, and a tone.
cat > "$out/scene.swift" <<'SWIFT'
import AppKit
import AVFoundation

class Scene: NSView {
    var tick = 0
    override func draw(_ dirty: NSRect) {
        let colours: [NSColor] = [.red, .green, .blue, .white, .gray, .black]
        let w = bounds.width / CGFloat(colours.count)
        for (i, c) in colours.enumerated() {
            (c.usingColorSpace(.sRGB) ?? c).setFill()
            NSRect(x: CGFloat(i) * w, y: 0, width: w, height: bounds.height).fill()
        }
        NSColor.orange.setFill()
        NSRect(x: CGFloat(tick * 7 % 800), y: bounds.height - 60, width: 60, height: 40).fill()
    }
}
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x: 60, y: 120, width: 840, height: 480),
                      styleMask: [.titled], backing: .buffered, defer: false)
window.colorSpace = .sRGB
let scene = Scene(frame: window.contentView!.bounds)
window.contentView = scene
window.title = "oriel test scene"
window.level = .floating
window.makeKeyAndOrderFront(nil)
app.activate(ignoringOtherApps: true)
Timer.scheduledTimer(withTimeInterval: 1.0 / 60, repeats: true) { _ in
    scene.tick += 1
    scene.needsDisplay = true
}
let engine = AVAudioEngine()
var phase = 0.0
let format = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2)!
let tone = AVAudioSourceNode(format: format) { _, _, frames, list in
    for buffer in UnsafeMutableAudioBufferListPointer(list) {
        let samples = buffer.mData!.assumingMemoryBound(to: Float.self)
        for i in 0..<Int(frames) { samples[i] = Float(sin(phase + Double(i) * 0.0576)) * 0.2 }
    }
    phase += Double(frames) * 0.0576
    return noErr
}
engine.attach(tone)
engine.connect(tone, to: engine.mainMixerNode, format: format)
do { try engine.start() } catch { print("no sound: \(error)") }
app.run()
SWIFT
env -u DEVELOPER_DIR -u SDKROOT PATH="/usr/bin:$PATH" /usr/bin/xcrun swiftc -O -o "$out/scene" "$out/scene.swift"
"$out/scene" > "$out/scene.log" 2>&1 &
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
sleep 3
/usr/sbin/screencapture -x "$out/screen.png" || true

ORIEL_CONFIG_DIR=$out/host "$bin" host --listen "127.0.0.1:$port" --name mac --pin 123456 ${HOST_ARGS:-} \
  > "$out/host.log" 2>&1 &
sleep 2
export ORIEL_CONFIG_DIR=$out/client
"$bin" pair "127.0.0.1:$port" --pin 123456
failed=0
for codec in ${CODECS:-hevc h264 pyrowave}; do
  echo "=== $codec"
  if ! "$bin" connect mac --codec "$codec" --headless "${SECONDS_EACH:-6}" > "$out/$codec.log" 2>&1; then
    echo "FAILED"
    failed=1
  fi
  tail -n 4 "$out/$codec.log"
done
echo "=== three displays, two of them virtual"
if ! ORIEL_DEBUG_SURFACES=3 "$bin" connect mac --codec hevc --headless "${SECONDS_EACH:-6}" > "$out/displays.log" 2>&1; then
  echo "FAILED"
  failed=1
fi
grep -E "^(surface|removing|host:)" "$out/displays.log" || true
grep -E "virtual display|displays:" "$out/host.log" || true
"$bin" connect mac --codec hevc --screenshot "$out/client.png" --screenshot-after 3 > "$out/window.log" 2>&1 ||
  echo "no screenshot (see window.log)"
exit "$failed"
