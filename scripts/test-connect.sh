#!/usr/bin/env bash
# How long connecting takes, inside nix develop: a test pattern host and
# RUNS headless connections to it, one after another, over a link with
# RTT_MS of delay. Prints the time to each first picture and fails when the
# median is over MAX_MS. Takes about RUNS × 2 s.
# ORIEL_BIN (default: the release build; a debug build spends most of the
# time drawing and encoding the test pattern) and CLIENT_BIN can point at
# different builds. Excludes the window and the display, and what a real
# host needs to capture its screen.
set -euo pipefail
exec unshare -Urn bash -eu -o pipefail -s <<'ISOLATED'
ip link set lo up
tc qdisc add dev lo root netem delay "$((${RTT_MS:-2} * 500))us"
out=$(mktemp -d)
host=${ORIEL_BIN:-target/release/oriel}
client=${CLIENT_BIN:-$host}
export NO_COLOR=1 ORIEL_LOG=info
pin=$(printf '%06d' "$((RANDOM * 30 + RANDOM % 30))")
ORIEL_CONFIG_DIR="$out/host" "$host" host --test-pattern --encoder libx264 \
    --listen 127.0.0.1:48612 --name fast --pin "$pin" >"$out/host.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait || true; rm -rf "$out"' EXIT
export ORIEL_CONFIG_DIR="$out/client"
sleep 1
"$client" pair 127.0.0.1:48612 --pin "$pin" || { cat "$out/host.log"; exit 1; }
for _ in $(seq "${RUNS:-10}"); do
    "$client" connect fast --codec h264 --software-decode --no-audio \
        --headless 1 >"$out/run.log" 2>&1 || { cat "$out/run.log" "$out/host.log"; exit 1; }
    grep -o 'first picture after.*(.*)' "$out/run.log"
    sed -n 's/^first picture after \([0-9]*\) ms$/\1/p' "$out/run.log" >>"$out/times"
done
median=$(sort -n "$out/times" | sed -n "$((($(wc -l <"$out/times") + 1) / 2))p")
echo "median $median ms"
if [ "$median" -gt "${MAX_MS:-250}" ]; then
    echo "over ${MAX_MS:-250} ms" >&2
    exit 1
fi
ISOLATED
