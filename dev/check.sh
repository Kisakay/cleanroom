#!/usr/bin/env bash
# Full check: build without warnings, lint and tests. Usage: ./dev/check.sh
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
# rustup on NixOS: the bundled linker does not work, the system one does.
if [ -e /etc/NIXOS ]; then
    export RUSTFLAGS="${RUSTFLAGS:--Clinker-features=-lld -Clink-self-contained=-linker}"
fi
cargo clippy --workspace --all-targets --quiet -- -D warnings
cargo test --workspace --quiet
./dev/test-postgres.sh
