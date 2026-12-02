#!/usr/bin/env bash
# Tests that need a kernel of their own, in a virtual machine (takes KVM):
# the V4L2 decoder against the kernel's virtual codec, and the VR viewer's
# keyboard and mouse input with virtual devices. Run inside `nix develop`.
set -euo pipefail
cd "$(dirname "$0")/.."
# A package's test program, in the store with what it links to.
program() {
  local binary
  binary=$(cargo test -p "$1" --lib --no-run --message-format=json 2>/dev/null |
    jq -r --arg lib "${1//-/_}" 'select(.executable != null and .target.name == $lib) | .executable')
  nix store add --name "$1-test" "$binary"
}
media=$(program oriel-media)
xr=$(program oriel-xr)
rev=$(nix flake metadata --json . | jq -r '.locks.nodes.nixpkgs.locked.rev')
nix build --impure -L --no-link --expr "
  let pkgs = (builtins.getFlake \"github:NixOS/nixpkgs/$rev\").legacyPackages.\${builtins.currentSystem};
  in import ./nix/vm-test.nix {
    inherit pkgs;
    media = builtins.storePath $media;
    xr = builtins.storePath $xr;
  }" "$@"
