#!/usr/bin/env bash
# Downloads a JDK, the Android command-line tools and the SDK packages needed to build
# the app into android/.toolchain (git-ignored). Idempotent; about 1.5 GB after the
# first Gradle build has filled its cache.
#
# Usage: scripts/setup-toolchain.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
T="$ROOT/.toolchain"
DL="$(mktemp -d)"
trap 'rm -rf "$DL"' EXIT

JDK_URL="https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jdk_x64_linux_hotspot_21.0.13.1_2.tar.gz"
JDK_SHA256="bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e"
CMDLINE_URL="https://dl.google.com/android/repository/commandlinetools-linux-16111833_latest.zip"
CMDLINE_SHA1="e025545c62a8e64c7559119566a569fb1dec5f60"
SDK_PACKAGES=("platforms;android-37.2" "build-tools;37.0.0" "platform-tools")

mkdir -p "$T"

if [ ! -x "$T/jdk/bin/java" ]; then
  echo "== JDK 21 (Temurin)"
  curl -fsSL -o "$DL/jdk.tar.gz" "$JDK_URL"
  echo "$JDK_SHA256  $DL/jdk.tar.gz" | sha256sum -c -
  mkdir -p "$T/jdk"
  tar -xzf "$DL/jdk.tar.gz" -C "$T/jdk" --strip-components=1
fi

if [ ! -x "$T/sdk/cmdline-tools/latest/bin/sdkmanager" ]; then
  echo "== Android command-line tools"
  curl -fsSL -o "$DL/cmdline.zip" "$CMDLINE_URL"
  echo "$CMDLINE_SHA1  $DL/cmdline.zip" | sha1sum -c -
  mkdir -p "$T/sdk/cmdline-tools"
  rm -rf "$T/sdk/cmdline-tools/latest" "$T/sdk/cmdline-tools/cmdline-tools"
  unzip -q "$DL/cmdline.zip" -d "$T/sdk/cmdline-tools"
  mv "$T/sdk/cmdline-tools/cmdline-tools" "$T/sdk/cmdline-tools/latest"
fi

echo "== SDK packages: ${SDK_PACKAGES[*]}"
# Recent sdkmanager versions wrap the new "android" CLI, which unpacks itself into
# $HOME/.android; keep that inside the toolchain directory too. Installing implies
# accepting the SDK licence (https://developer.android.com/studio/terms).
mkdir -p "$T/home"
HOME="$T/home" ANDROID_USER_HOME="$T/android-home" JAVA_HOME="$T/jdk" \
  "$T/sdk/cmdline-tools/latest/bin/sdkmanager" --sdk_root="$T/sdk" "${SDK_PACKAGES[@]}" < /dev/null

echo "sdk.dir=$T/sdk" > "$ROOT/local.properties"
echo "Done. Now: . scripts/env.sh && ./gradlew assembleDebug testDebugUnitTest lint"
