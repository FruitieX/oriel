#!/usr/bin/env bash
# Check that the viewer's window on a Mac sends keyboard and mouse input to
# the host, however it was opened. Run it on a Mac inside `nix develop`; the
# terminal needs the Accessibility permission (and Screen Recording for the
# screenshots). Logs go to the directory given (default: dist/macos-window).
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mkdir -p "${1:-dist/macos-window}" && cd "${1:-dist/macos-window}" && pwd)
bin=$(pwd)/target/${PROFILE:-release}/oriel
port=48612
export NO_COLOR=1

# poke window PID | click X Y | type X Y
cat > "$out/poke.swift" <<'SWIFT'
import AppKit

let args = CommandLine.arguments
func post(_ event: CGEvent?) {
    event?.post(tap: .cghidEventTap)
    usleep(150_000)
}
func mouse(_ type: CGEventType, _ at: CGPoint) {
    post(CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: at, mouseButton: .left))
}
if args[1] == "window" {
    // The biggest one on the screen: x, y, width, height.
    let all = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
    let own = all.filter { $0[kCGWindowOwnerPID as String] as? Int == Int(args[2]) }
        .map { $0[kCGWindowBounds as String] as! [String: Double] }
    if let b = own.max(by: { $0["Width"]! * $0["Height"]! < $1["Width"]! * $1["Height"]! }) {
        print(Int(b["X"]!), Int(b["Y"]!), Int(b["Width"]!), Int(b["Height"]!))
    }
} else {
    let at = CGPoint(x: Double(args[2])!, y: Double(args[3])!)
    for i in (0..<4).reversed() { mouse(.mouseMoved, CGPoint(x: at.x + Double(i * 6), y: at.y)) }
    if args[1] == "click" {
        mouse(.leftMouseDown, at)
        mouse(.leftMouseUp, at)
    } else {
        for down in [true, false] {
            post(CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down))
        }
    }
}
SWIFT
env -u DEVELOPER_DIR -u SDKROOT PATH="/usr/bin:$PATH" /usr/bin/xcrun swiftc -o "$out/poke" "$out/poke.swift"

trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
ORIEL_LOG=info,oriel_host::capture::test_pattern=debug ORIEL_CONFIG_DIR=$out/host \
  "$bin" host --test-pattern --listen "127.0.0.1:$port" --name mac --pin 123456 > "$out/host.log" 2>&1 &
sleep 2
export ORIEL_CONFIG_DIR=$out/client ORIEL_LOG=info,oriel_client=debug,winit=debug
"$bin" pair "127.0.0.1:$port" --pin 123456

# Wait for a line in a file.
await() {
  for _ in $(seq 40); do
    grep -q "$1" "$2" && return 0
    sleep 0.5
  done
  return 1
}

failed=0
for case in connect start-window full-screen; do
  full=false
  [ "$case" = full-screen ] && full=true
  printf 'share = false\nfullscreen = %s\n' "$full" > "$ORIEL_CONFIG_DIR/client.toml"
  log=$out/$case.log
  if [ "$case" = connect ]; then
    "$bin" connect mac > "$log" 2>&1 &
  else
    "$bin" > "$log" 2>&1 &
  fi
  pid=$!
  if [ "$case" != connect ]; then
    await "renderer ready" "$log" || true
    sleep 2
    # The first computer's tile.
    for _ in 1 2 3; do
      read -r x y _ < <("$out/poke" window "$pid")
      "$out/poke" click $((x + 130)) $((y + 200))
      sleep 1
      grep -q "oriel_client::app: connected" "$log" && break
    done
  fi
  if await "first picture" "$log"; then
    sleep 2
    before=$(wc -l < "$out/host.log")
    # No click first: the window has to have the focus by itself.
    "$out/poke" type 500 400
    sleep 1
    /usr/sbin/screencapture -x "$out/$case.png" || true
    seen=$(tail -n +$((before + 1)) "$out/host.log")
    moves=$(grep -c "event=MouseMove" <<< "$seen" || true)
    keys=$(grep -c "event=Key " <<< "$seen" || true)
    echo "$case: $moves mouse moves and $keys keys reached the host"
    [ "$moves" -gt 0 ] && [ "$keys" -ge 2 ] || failed=1
  else
    echo "$case: no picture"
    failed=1
  fi
  grep -E "first picture|window focus" "$log" | cut -c1-200 || true
  kill "$pid"
  wait "$pid" 2>/dev/null || true
done
[ "$failed" = 0 ] || echo "FAILED"
exit "$failed"
