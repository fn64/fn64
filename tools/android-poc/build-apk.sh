#!/usr/bin/env bash
# Build and debug-sign the standalone fn64 Android ARM64 POC APK without Gradle.
#
# Uses standard Android SDK tools (aapt2, zipalign, apksigner) and NDK 27 clang.
# Keeps all SDK/build caches outside `/` (defaults to /Volumes/External/android-sdk).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

PROFILE="release"
OUT_APK=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --debug) PROFILE="debug"; shift ;;
    --release) PROFILE="release"; shift ;;
    --out) OUT_APK="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--release|--debug] [--out PATH]"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

ANDROID_SDK_ROOT="${ANDROID_SDK_ROOT:-/Volumes/External/android-sdk}"
NDK_DIR="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_SDK_ROOT"/ndk/27.* 2>/dev/null | sort -V | tail -n 1)}"
BUILD_TOOLS="${ANDROID_BUILD_TOOLS:-$ANDROID_SDK_ROOT/build-tools/34.0.0}"
PLATFORM_JAR="$ANDROID_SDK_ROOT/platforms/android-34/android.jar"

[[ -n "$NDK_DIR" && -d "$NDK_DIR" ]] || { echo "NDK 27.x not found under $ANDROID_SDK_ROOT/ndk" >&2; exit 1; }
[[ -x "$BUILD_TOOLS/aapt2" ]] || { echo "aapt2 not found in $BUILD_TOOLS" >&2; exit 1; }
[[ -f "$PLATFORM_JAR" ]] || { echo "android.jar not found at $PLATFORM_JAR" >&2; exit 1; }

HOST_TAG="$(uname -s | tr '[:upper:]' '[:lower:]')-x86_64"
TOOLCHAIN="$NDK_DIR/toolchains/llvm/prebuilt/$HOST_TAG/bin"
[[ -d "$TOOLCHAIN" ]] || { echo "NDK LLVM toolchain not found at $TOOLCHAIN" >&2; exit 1; }

export ANDROID_SDK_ROOT
export ANDROID_NDK_HOME="$NDK_DIR"
export ANDROID_NDK_ROOT="$NDK_DIR"
export CC_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android29-clang"
export CXX_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android29-clang++"
export AR_aarch64_linux_android="$TOOLCHAIN/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/aarch64-linux-android29-clang"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR="$TOOLCHAIN/llvm-ar"

CARGO_FLAGS=(--manifest-path "$SCRIPT_DIR/Cargo.toml" --target aarch64-linux-android)
if [[ "$PROFILE" == "release" ]]; then
  CARGO_FLAGS+=(--release)
fi

# Respect fn64's pipeline slot and build-root discipline when available.
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
if [[ -x "$REPO_ROOT/scripts/pipeline-slot.sh" ]]; then
  # Resolve the shared build root so we know where cargo puts the .so.
  source "$REPO_ROOT/scripts/pipeline-build-root.sh"
  fn64_build_root_setup
  TARGET_DIR="$CARGO_TARGET_DIR"
  "$REPO_ROOT/scripts/pipeline-slot.sh" --pool build --class diag -- \
    cargo build "${CARGO_FLAGS[@]}"
else
  cargo build "${CARGO_FLAGS[@]}"
fi

SO_PATH="$TARGET_DIR/aarch64-linux-android/$PROFILE/libfn64_android_poc.so"
[[ -f "$SO_PATH" ]] || { echo "Built shared library not found at $SO_PATH" >&2; exit 1; }

WORK_DIR="$TARGET_DIR/android-poc-apk-$PROFILE"
rm -rf "$WORK_DIR"
mkdir -p "$WORK_DIR/res_compiled" "$WORK_DIR/staging/lib/arm64-v8a"

cp "$SO_PATH" "$WORK_DIR/staging/lib/arm64-v8a/libfn64_android_poc.so"

"$BUILD_TOOLS/aapt2" compile \
  --dir "$SCRIPT_DIR/android/res" \
  -o "$WORK_DIR/res_compiled/resources.zip"

"$BUILD_TOOLS/aapt2" link \
  -I "$PLATFORM_JAR" \
  --manifest "$SCRIPT_DIR/android/AndroidManifest.xml" \
  -o "$WORK_DIR/unsigned.apk" \
  "$WORK_DIR/res_compiled/resources.zip"

# Add native ARM64 shared library uncompressed (standard for fast mmap/align).
(
  cd "$WORK_DIR/staging"
  zip -q -0 -u "$WORK_DIR/unsigned.apk" lib/arm64-v8a/libfn64_android_poc.so
)

"$BUILD_TOOLS/zipalign" -f -p 4 "$WORK_DIR/unsigned.apk" "$WORK_DIR/aligned.apk"

KEYSTORE="$ANDROID_SDK_ROOT/fn64-debug.keystore"
if [[ ! -f "$KEYSTORE" ]]; then
  keytool -genkeypair -v \
    -keystore "$KEYSTORE" \
    -storepass android \
    -alias fn64debug \
    -keypass android \
    -keyalg RSA \
    -keysize 2048 \
    -validity 10000 \
    -dname "CN=fn64 Android POC,O=fn64,C=US" >/dev/null 2>&1
fi

FINAL_APK="${OUT_APK:-$WORK_DIR/fn64-android-poc-debug.apk}"
mkdir -p "$(dirname "$FINAL_APK")"
"$BUILD_TOOLS/apksigner" sign \
  --ks "$KEYSTORE" \
  --ks-key-alias fn64debug \
  --ks-pass pass:android \
  --key-pass pass:android \
  --out "$FINAL_APK" \
  "$WORK_DIR/aligned.apk"

"$BUILD_TOOLS/apksigner" verify --print-certs "$FINAL_APK"
ls -lh "$FINAL_APK"
echo "APK ready: $FINAL_APK"
