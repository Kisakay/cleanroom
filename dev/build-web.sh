#!/usr/bin/env bash
# Builds the web dashboard into crates/web/dist (served by `cleanroomd --web crates/web/dist`).
# Needs the wasm32-unknown-unknown target and trunk; on NixOS trunk comes from nix-shell.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/../crates/web"
if command -v trunk >/dev/null 2>&1; then
    trunk build --release
else
    nix-shell -p trunk --run "trunk build --release"
fi
