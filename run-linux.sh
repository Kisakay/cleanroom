#!/usr/bin/env bash
# Starts Cleanroom: the binary shipped next to this script, otherwise built once with Cargo.
set -euo pipefail

app_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# Limits glibc's per-thread memory arenas (images are decoded in parallel).
export MALLOC_ARENA_MAX="${MALLOC_ARENA_MAX:-2}"

pause_and_exit() {
    printf '\n%s\n' "$1"
    if [ -t 0 ]; then
        read -r -p 'Press Enter to close...' _reply
    fi
    exit 1
}

is_nixos() {
    [ -e /etc/NIXOS ] && command -v nix-shell >/dev/null 2>&1
}

# Libraries loaded at run time by the interface (OpenGL, Wayland, X11, keyboard) and ffmpeg.
NIX_RUNTIME='libGL libxkbcommon wayland libx11 libxcursor libxi libxrandr ffmpeg'

find_binary() {
    for candidate in "$app_dir/cleanroom" "$app_dir/bin/cleanroom" "$app_dir/target/release/cleanroom"; do
        if [ -x "$candidate" ] && [ -f "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

# Rebuilds if the sources are newer than the locally built binary.
needs_build() {
    local built="$app_dir/target/release/cleanroom"
    [ -f "$app_dir/Cargo.toml" ] || return 1
    [ -x "$built" ] || return 0
    [ -n "$(find "$app_dir/crates" "$app_dir/Cargo.toml" -newer "$built" -print -quit 2>/dev/null)" ]
}

build() {
    printf 'Preparing Cleanroom (building, a few minutes the first time)...\n'
    local flags=""
    # rustup on NixOS: the bundled linker does not work, the system one does.
    if is_nixos; then
        flags="-Clinker-features=-lld -Clink-self-contained=-linker"
    fi
    if command -v cargo >/dev/null 2>&1; then
        RUSTFLAGS="${RUSTFLAGS:-$flags}" cargo build --release --manifest-path "$app_dir/Cargo.toml"
    elif is_nixos; then
        nix-shell -p cargo rustc gcc --run "cargo build --release --manifest-path '$app_dir/Cargo.toml'"
    else
        return 1
    fi
}

if ! find_binary >/dev/null || { [ ! -x "$app_dir/cleanroom" ] && needs_build; }; then
    build || pause_and_exit "Cleanroom is not built and Rust (cargo) cannot be found. Install Rust from https://rustup.rs or use the archive that contains the prebuilt program."
fi
binary="$(find_binary)" || pause_and_exit "The Cleanroom program cannot be found."

if is_nixos; then
    printf 'NixOS detected: preparing Cleanroom...\n'
    export CLEANROOM_BINARY="$binary"
    export CLEANROOM_ARGS="$*"
    # shellcheck disable=SC2086 # package list split on purpose
    exec nix-shell -p $NIX_RUNTIME --run '
        export LD_LIBRARY_PATH="$(for f in $NIX_LDFLAGS; do case $f in -L*) printf "%s:" "${f#-L}";; esac; done)${LD_LIBRARY_PATH:-}"
        exec "$CLEANROOM_BINARY" $CLEANROOM_ARGS'
fi

if ! "$binary" "$@"; then
    pause_and_exit "Cleanroom stopped with an error. The log (~/.local/state/cleanroom/cleanroom.log) can help with the diagnosis."
fi
