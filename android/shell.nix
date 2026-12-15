# Android build environment: `nix-shell android/shell.nix`, then `./android/build.sh`.
# Building Android apps needs the Android SDK, whose licence nixpkgs asks to accept explicitly (below).
{ pkgs ? import <nixpkgs> { config = { allowUnfree = true; android_sdk.accept_license = true; }; } }:
let
  android = pkgs.androidenv.composeAndroidPackages {
    platformVersions = [ "36" ];
    buildToolsVersions = [ "37.0.0" ];
    includeNDK = true;
    ndkVersions = [ "30.0.16248370" ];
    includeEmulator = false;
    includeSystemImages = false;
  };
  sdk = "${android.androidsdk}/libexec/android-sdk";
in
pkgs.mkShell {
  packages = [ android.androidsdk pkgs.jdk17 pkgs.gradle pkgs.cargo-ndk ];
  ANDROID_HOME = sdk;
  ANDROID_SDK_ROOT = sdk;
  ANDROID_NDK_HOME = "${sdk}/ndk/30.0.16248370";
  JAVA_HOME = pkgs.jdk17.home;
  # The aapt2 that Gradle downloads is a generic Linux binary that NixOS cannot run: use the SDK's.
  GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${sdk}/build-tools/37.0.0/aapt2";
}
