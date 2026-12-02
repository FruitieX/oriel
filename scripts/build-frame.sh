#!/usr/bin/env bash
# The Steam Frame package (ARM64 SteamOS): cross-compiles oriel and puts it
# with its libraries and an installer into dist/oriel-*-steam-frame.tar.gz.
# Run inside `nix develop .#frame`.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${ORIEL_FFMPEG_ARM64:?run inside nix develop .#frame}"

target=aarch64-unknown-linux-gnu
# Older than SteamOS' glibc (2.39), so that its updates are no concern.
glibc=2.36
export FFMPEG_DIR=$ORIEL_FFMPEG_ARM64
export PKG_CONFIG_PATH=$ORIEL_FRAME_PKG_CONFIG_PATH PKG_CONFIG_ALLOW_CROSS=1
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu="--target=aarch64-linux-gnu -isystem $ORIEL_FRAME_GLIBC_HEADERS"
# FFmpeg comes along in lib/. ALSA, PipeWire and udev are SteamOS' own; the
# ones linked against here are built for a newer glibc than `glibc`.
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="$ORIEL_REMAP_RUSTFLAGS \
  -C link-arg=-Wl,--allow-shlib-undefined -C link-arg=-Wl,-rpath,\$ORIGIN/lib"
# Not for build scripts, which run here.
unset CARGO_BUILD_RUSTFLAGS

cargo zigbuild --release --target "$target.$glibc" -p oriel "$@"

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
stage=target/package-frame/oriel
rm -rf target/package-frame
mkdir -p "$stage/lib" "$stage/licenses"
binary=target/$target/release/oriel
install -m755 "$binary" "$stage/"
install -m755 packaging/frame/{install.sh,oriel-vr} "$stage/"
resvg --width 512 assets/oriel.svg "$stage/oriel.png"
# What the program needs of FFmpeg, and those libraries in turn.
needed() { readelf -d "$1" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p'; }
queue=("$binary")
while ((${#queue[@]})); do
  file=${queue[0]}
  queue=("${queue[@]:1}")
  for lib in $(needed "$file"); do
    if [ -e "$ORIEL_FFMPEG_ARM64/lib/$lib" ] && [ ! -e "$stage/lib/$lib" ]; then
      install -m755 "$(readlink -f "$ORIEL_FFMPEG_ARM64/lib/$lib")" "$stage/lib/$lib"
      # The program's run path is not for what its libraries need.
      patchelf --set-rpath '$ORIGIN' "$stage/lib/$lib"
      queue+=("$stage/lib/$lib")
    fi
  done
done

cp LICENSE-MIT LICENSE-APACHE "$stage/licenses/"
cp packaging/frame/THIRD-PARTY-NOTICES.txt "$stage/licenses/"
cp "$ORIEL_FFMPEG_ARM64/LICENSE.txt" "$stage/licenses/FFmpeg-LICENSE.txt"
./scripts/rust-notices.sh oriel "$stage/licenses/THIRD-PARTY-NOTICES-RUST.txt" "$target"
chmod -R u+w,a+rX "$stage"

out=dist/oriel-$version-steam-frame.tar.gz
mkdir -p dist
tar --owner=0 --group=0 --sort=name -C target/package-frame -czf "$out" oriel
ls -l "$out"
