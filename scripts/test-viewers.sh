#!/usr/bin/env bash
# Check several viewers at once, on a virtual X screen with real clicks and
# keys: connect to one test host, open the start window over it (shortcut),
# connect to a second one, check that both stream and that keys reach only
# the one with the focus, close them, and see the start window come back.
# Takes about half a minute. Run it inside `nix develop` as
#   nix shell nixpkgs#{xorg.xvfb,xdotool,openbox,imagemagick} \
#     -c scripts/test-viewers.sh [OUT]
# Logs and screenshots go to OUT (default: dist/viewers-test).
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:-dist/viewers-test}
rm -rf "$out/client" "$out/one" "$out/two"
mkdir -p "$out/client"
out=$(cd "$out" && pwd)
bin=${ORIEL_BIN:-$(pwd)/target/debug/oriel}
export NO_COLOR=1 HOME=$out
printf 'pcm.!default { type null }\nctl.!default { type null }\n' > "$out/.asoundrc"
unset WAYLAND_DISPLAY WAYLAND_SOCKET
trap 'kill $(jobs -p) 2>/dev/null || true; wait 2>/dev/null || true' EXIT

exec 3> "$out/display"
Xvfb -displayfd 3 -screen 0 1600x1000x24 > "$out/xvfb.log" 2>&1 &
until [ -s "$out/display" ]; do sleep 0.1; done
DISPLAY=:$(cat "$out/display")
export DISPLAY
openbox > "$out/openbox.log" 2>&1 &

port=48620
for name in one two; do
  ORIEL_LOG=info,oriel_host::capture::test_pattern=debug ORIEL_CONFIG_DIR=$out/$name \
    "$bin" host --test-pattern --encoder libx264 --listen "127.0.0.1:$port" --name "$name" \
    --pin 123456 > "$out/$name.log" 2>&1 &
  port=$((port + 1))
done
sleep 1
export ORIEL_CONFIG_DIR=$out/client ORIEL_LOG=info,oriel_client=debug
"$bin" pair 127.0.0.1:48620 --pin 123456
"$bin" pair 127.0.0.1:48621 --pin 123456
printf 'share = false\naudio = false\nmax_fps = 15\ncodecs = ["h264"]\n' > "$out/client/client.toml"

fail() {
  echo "FAILED: $*" >&2
  import -window root "$out/failed.png" || true
  tail -n 15 "$out/client.log" >&2
  exit 1
}
# The window with this title, once it is there.
window() {
  timeout 10 xdotool search --sync --onlyvisible --name "$1" | head -n 1 || fail "no window $1"
}
gone() {
  for _ in $(seq 50); do
    xdotool search --onlyvisible --name "$1" > /dev/null 2>&1 || return 0
    sleep 0.1
  done
  fail "$1 still there"
}
# Wait until COUNT windows can draw, and have drawn once.
drawing() {
  for _ in $(seq 100); do
    [ "$(grep -c "renderer ready" "$out/client.log")" -ge "$1" ] && break
    sleep 0.1
  done
  sleep 1
}
# Click at X Y in window ID.
click() {
  xdotool windowactivate --sync "$1" mousemove --window "$1" "$2" "$3" sleep 0.3 click 1
}
shot() {
  sleep 0.7
  import -window root "$out/$1.png"
}
keys() { grep -c "event=Key " "$out/$1.log" || true; }
streams() { grep -c "first picture after" "$out/client.log" || true; }

"$bin" > "$out/client.log" 2>&1 &
client=$!
start=$(window '^oriel$')
drawing 1
click "$start" 130 200
one=$(window '^one ')
gone '^oriel$'
sleep 1.5
shot 1-first

xdotool key ctrl+alt+shift+o
start=$(window '^oriel$')
drawing 3
shot 2-start-over-first
click "$start" 350 200
two=$(window '^two ')
sleep 1.5
xdotool search --name '^one ' > /dev/null || fail "the first viewer is gone"
[ "$(streams)" = 2 ] || fail "$(streams) streams"
shot 3-both

for pair in "one $one two" "two $two one"; do
  read -r name id other <<< "$pair"
  before=$(keys "$name") others=$(keys "$other")
  xdotool windowactivate --sync "$id" sleep 0.3 key a sleep 0.3
  [ "$(keys "$name")" -gt "$before" ] || fail "no key reached $name"
  [ "$(keys "$other")" = "$others" ] || fail "a key for $name reached $other"
done
echo "keys reach only the window in front"

# A computer already connected: its tile leads to its window.
xdotool key ctrl+alt+shift+o
start=$(window '^oriel$')
drawing 5
shot 4-connected-tiles
click "$start" 130 200
sleep 1
[ "$(xdotool getactivewindow)" = "$one" ] || fail "the tile did not lead to the first viewer"
[ "$(streams)" = 2 ] || fail "it connected again"

# Statistics: mini, saved for this host only.
xdotool key ctrl+alt+shift+s
shot 5-mini

# Closing the start window leaves the viewers.
xdotool windowactivate --sync "$start" key alt+F4
gone '^oriel$'
xdotool windowactivate --sync "$one" sleep 0.3 key ctrl+alt+shift+q
gone '^one '
sleep 0.5
xdotool search --onlyvisible --name '^two ' > /dev/null || fail "both viewers closed"
xdotool search --onlyvisible --name '^oriel$' > /dev/null && fail "the start window came back early"
xdotool windowactivate --sync "$two" sleep 0.3 key ctrl+alt+shift+s sleep 0.2 \
  key ctrl+alt+shift+s sleep 0.7
shot 6-full
xdotool key ctrl+alt+shift+q
start=$(window '^oriel$')
drawing 6
shot 7-back
grep -A1 'hosts\.' "$out/client/client.toml"
xdotool windowactivate --sync "$start" key alt+F4
for _ in $(seq 30); do
  kill -0 "$client" 2>/dev/null || { echo "ok"; exit 0; }
  sleep 0.1
done
fail "the app did not quit"
