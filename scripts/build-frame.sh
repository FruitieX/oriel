#!/usr/bin/env bash
# Cross-compile oriel for the Steam Frame (ARM64 SteamOS).
set -euo pipefail
cd "$(dirname "$0")/.."
: "${ORIEL_FFMPEG_ARM64:?run inside nix develop .#frame}"
target=aarch64-unknown-linux-gnu
export FFMPEG_DIR=$ORIEL_FFMPEG_ARM64
export PKG_CONFIG_PATH=$ORIEL_FRAME_PKG_CONFIG_PATH PKG_CONFIG_ALLOW_CROSS=1
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu="--target=aarch64-linux-gnu -isystem $ORIEL_FRAME_GLIBC_HEADERS"
cargo zigbuild --release --target "$target.2.36" -p oriel "$@"
