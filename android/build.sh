#!/usr/bin/env bash
# Builds the Android app: the Rust library for arm64, then the APK. Run inside `nix-shell android/shell.nix`.
#   ./android/build.sh           debug APK  (android/app/build/outputs/apk/debug/app-debug.apk)
#   ./android/build.sh release   release APK, shrunk (to sign before installing)
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
variant="${1:-debug}"
CMAKE_BUILD_PARALLEL_LEVEL=4 nice -n 10 cargo ndk -t arm64-v8a -P 30 -o android/app/src/main/jniLibs \
    build --release -j 4 -p cleanroom-mobile
cd android
nice -n 10 gradle --no-daemon --console=plain "assemble${variant^}"
