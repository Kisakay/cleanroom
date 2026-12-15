# An Android emulator to try the app without a phone: `nix-shell android/emulator.nix`, then
#   avdmanager create avd -n cleanroom -k "system-images;android-36;google_apis;x86_64" -d pixel_7
#   emulator -avd cleanroom
# The app's Rust library must then also be built for x86_64 (cargo ndk -t x86_64 ...).
{ pkgs ? import <nixpkgs> { config = { allowUnfree = true; android_sdk.accept_license = true; }; } }:
let
  android = pkgs.androidenv.composeAndroidPackages {
    platformVersions = [ "36" ];
    buildToolsVersions = [ "37.0.0" ];
    includeNDK = true;
    ndkVersions = [ "30.0.16248370" ];
    includeEmulator = true;
    includeSystemImages = true;
    systemImageTypes = [ "google_apis" ];
    abiVersions = [ "x86_64" ];
  };
  sdk = "${android.androidsdk}/libexec/android-sdk";
in
pkgs.mkShell {
  packages = [ android.androidsdk pkgs.jdk17 pkgs.gradle pkgs.cargo-ndk ];
  ANDROID_HOME = sdk;
  ANDROID_SDK_ROOT = sdk;
  ANDROID_NDK_HOME = "${sdk}/ndk/30.0.16248370";
  JAVA_HOME = pkgs.jdk17.home;
  GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${sdk}/build-tools/37.0.0/aapt2";
}
