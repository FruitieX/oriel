#!/usr/bin/env bash
# Linux, inside nix develop. Shape only the private namespace's loopback.
# ORIEL_BIN and CLIENT_BIN can point at different builds for compatibility tests.
set -euo pipefail
exec unshare -Urn bash -eu -o pipefail -s -- "$@" <<'ISOLATED'
ip link set lo mtu 1500 up
# Drop individual packets, not whole UDP segmentation batches.
export ORIEL_DEBUG_NO_GSO=1
out=$(mktemp -d)
host=${ORIEL_BIN:-target/debug/oriel}
client=${CLIENT_BIN:-$host}
export ORIEL_LOG=${ORIEL_LOG:-info,oriel_client::session=debug} NO_COLOR=1
pin=$(printf '%06d' "$((RANDOM * 30 + RANDOM % 30))")
ORIEL_CONFIG_DIR="$out/host" "$host" host --test-pattern --encoder libx264 \
    --listen 127.0.0.1:48611 --name mobile --pin "$pin" >"$out/host.log" 2>&1 &
pid=$!
trap 'kill "$pid" ${shaper:-} 2>/dev/null || true; wait || true; rm -rf "$out"' EXIT
export ORIEL_CONFIG_DIR="$out/client"
sleep 1
"$client" pair 127.0.0.1:48611 --pin "$pin" || { cat "$out/host.log"; exit 1; }
# Separate the return path so video cannot queue its own acknowledgements.
tc qdisc add dev lo root handle 1: prio bands 2 priomap 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1
tc filter add dev lo parent 1: protocol ip u32 match ip sport 48611 0xffff flowid 1:1
delay=15ms
if [[ ${SCENARIO:-loss} == lan ]]; then delay=1ms; fi
tc qdisc add dev lo parent 1:2 netem delay "$delay"
shape() {
    tc qdisc replace dev lo parent 1:1 handle 10: netem limit 128 delay "$delay" "${2:-0ms}" loss "${3:-0%}" rate "$1" seed 42
}
case ${SCENARIO:-loss} in
    lan) shape 1gbit ;;
    clean) shape 50mbit ;;
    loss) shape 50mbit 0ms "${LOSS:-1%}" ;;
    jitter) shape 50mbit 5ms
        tc qdisc add dev lo parent 10:1 pfifo limit 128 ;;
    drop) shape 50mbit
        (sleep 3; shape "${LOW_RATE:-5mbit}"; sleep 5; shape 50mbit) &
        shaper=$! ;;
    outage) shape 50mbit
        (sleep 3; shape 50mbit 0ms 100%; sleep 0.25; shape 50mbit) &
        shaper=$! ;;
    *) exit 2 ;;
esac
"$client" connect mobile --codec h264 --software-decode --no-audio --fps 60 \
    --bitrate "${KBPS:-20000}" --headless "${SECONDS_EACH:-15}" "$@"
if [[ -n ${shaper:-} ]]; then
    wait "$shaper"
    unset shaper
fi
tc -s qdisc show dev lo
# Socket drops happen after netem. Distinguish them from shaped loss.
nstat -asz | grep -E '^Udp(RcvbufErrors|SndbufErrors)' || true
grep -E 'automatic bitrate cut|frame send failed|stream transport totals' "$out/host.log" || true
ISOLATED
