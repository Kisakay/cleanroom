#!/usr/bin/env bash
# Builds the Android app: the Rust library for arm64, then the APK. Run inside `nix-shell android/shell.nix`.
#   ./android/build.sh           debug APK  (android/app/build/outputs/apk/debug/app-debug.apk)
#   ./android/build.sh release   release APK, shrunk (to sign before installing)
# CLEANROOM_PUBLISH_DIR=<dir> also copies the release APK and its version.json there, for the server to offer
# it to phones (GET /api/v1/apps/android, see crates/server/src/apps.rs).
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
CLEANROOM_VERSION_CODE="$(git rev-list --count HEAD 2>/dev/null || echo 1)"
export CLEANROOM_VERSION_CODE
variant="${1:-debug}"
# CLEANROOM_ANDROID_ABIS="arm64-v8a x86_64" also builds for the emulator.
targets=()
for abi in ${CLEANROOM_ANDROID_ABIS:-arm64-v8a}; do targets+=(-t "$abi"); done
CMAKE_BUILD_PARALLEL_LEVEL=4 nice -n 10 cargo ndk "${targets[@]}" -P 30 -o android/app/src/main/jniLibs \
    build --release -j 4 -p cleanroom-mobile
cd android
nice -n 10 gradle --no-daemon --console=plain "assemble${variant^}"
if [[ "$variant" == release && -n "${CLEANROOM_PUBLISH_DIR:-}" ]]; then
    mkdir -p "$CLEANROOM_PUBLISH_DIR"
    cp app/build/outputs/apk/release/app-release.apk "$CLEANROOM_PUBLISH_DIR/cleanroom.apk.new"
    mv -f "$CLEANROOM_PUBLISH_DIR/cleanroom.apk.new" "$CLEANROOM_PUBLISH_DIR/cleanroom.apk"
    printf '{"version_code": %s, "version_name": "3.0.0 (%s)"}\n' "$CLEANROOM_VERSION_CODE" "$CLEANROOM_VERSION_CODE" \
        > "$CLEANROOM_PUBLISH_DIR/version.json"
fi
