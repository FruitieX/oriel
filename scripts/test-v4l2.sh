#!/usr/bin/env bash
# Test the V4L2 decoder against the kernel's virtual codec, in a virtual
# machine (needs KVM). Run inside `nix develop`.
set -euo pipefail
cd "$(dirname "$0")/.."
binary=$(cargo test -p oriel-media --lib --no-run --message-format=json 2>/dev/null |
  jq -r 'select(.executable != null and .target.name == "oriel_media") | .executable')
# In the store, with what it links to.
store=$(nix store add --name oriel-media-test "$binary")
rev=$(nix flake metadata --json . | jq -r '.locks.nodes.nixpkgs.locked.rev')
nix build --impure -L --no-link --expr "
  let pkgs = (builtins.getFlake \"github:NixOS/nixpkgs/$rev\").legacyPackages.\${builtins.currentSystem};
  in import ./nix/v4l2-test.nix {
    inherit pkgs;
    test = builtins.storePath $store;
  }" "$@"
