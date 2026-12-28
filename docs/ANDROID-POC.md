# Android ARM64 POC (`aarch64-linux-android`)

Standalone clean-IP Android ARM64 (`arm64-v8a`) proof-of-concept host for `fn64`,
living in `tools/android-poc/` (isolated from the root desktop workspace so
desktop builds and hosted CI stay independent of the Android NDK).

## Architecture

- **Activity & input:** `winit` (`android-native-activity` via `android-activity`)
  drives the `ANativeWindow` lifecycle (`resumed` / `suspended`), touch input
  (left half = virtual analog stick, right half = A / B / Start zones), and
  Android gamepad/keyboard input mapped into P1 `fn64_abi::set_controller_state`.
- **Renderer & presentation:** `fn64-render-wgpu` (`WgpuBackend`) executes guest
  RDP display lists and VI scanout; `tools/android-poc/src/presenter.rs` uploads
  each RGBA8888 post-VI field to a `wgpu` Vulkan (`Backends::VULKAN`) surface
  and presents it with a 4:3 N64 aspect-ratio blit shader.
- **Audio:** `fn64-audio` (`CpalBackend` over Android AAudio via `ndk`) handles
  guest AI DMA output, with an explicit silent fallback when running on a
  headless/muted emulator (`-no-audio`).
- **Guest execution:** A dedicated 8 MiB-stack `fn64-emu` worker thread boots
  either:
  1. a user-supplied N64 ROM pushed to app-private storage
     (`/sdcard/Android/data/app.fn64.poc/files/boot.z64`, `.n64`, or `.v64`), or
  2. a built-in clean-room synthetic N64 open-IPL3 ELF32 test ROM
     (`tools/android-poc/src/synthetic_rom.rs`) that runs real VR4300 MIPS code,
     programs 320x240 RGBA5551 VI scanout, submits animated RDP `FillRectangle`
     color bars, and drives AI DMA audio.
- **Telemetry:** All lifecycle, Vulkan adapter, audio, engine, and rolling FPS
  telemetry logs to Android `logcat` under tag `fn64-android`.
- **Android Bionic TLS key budget:** Rust's `aarch64-linux-android` target
  allocates one POSIX `pthread_key_t` per `thread_local!` static, and Android
  Bionic caps the process-wide pool at 128 keys (shared with ART, Vulkan, and
  `std`). Packing `fn64-abi` and `fn64-cpu-runtime` thread-local counters and
  hook pointers into grouped TLS structs keeps `fn64` comfortably inside the
  128-key budget on Android.

## Prerequisites (External Volume Layout)

Keep Android SDK, NDK, and AVD images on `/Volumes/External` to avoid filling
the system volume:

```bash
rustup target add aarch64-linux-android

export ANDROID_SDK_ROOT=/Volumes/External/android-sdk
export ANDROID_AVD_HOME=/Volumes/External/android-avd
mkdir -p "$ANDROID_SDK_ROOT" "$ANDROID_AVD_HOME"

yes | sdkmanager --sdk_root="$ANDROID_SDK_ROOT" --licenses
sdkmanager --sdk_root="$ANDROID_SDK_ROOT" \
  "platform-tools" \
  "platforms;android-34" \
  "build-tools;34.0.0" \
  "ndk;27.3.13750724" \
  "emulator" \
  "system-images;android-34;google_apis;arm64-v8a"
```

## Cross-Checking Core Crates

```bash
NDK=/Volumes/External/android-sdk/ndk/27.3.13750724
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/darwin-x86_64/bin"
export ANDROID_SDK_ROOT=/Volumes/External/android-sdk
export ANDROID_NDK_HOME="$NDK"
export ANDROID_NDK_ROOT="$NDK"
export CC_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android29-clang"
export CXX_aarch64_linux_android="$TOOLCHAIN/aarch64-linux-android29-clang++"
export AR_aarch64_linux_android="$TOOLCHAIN/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/aarch64-linux-android29-clang"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_AR="$TOOLCHAIN/llvm-ar"

scripts/pipeline-slot.sh --pool build --class diag -- \
  cargo check --target aarch64-linux-android \
    -p fn64-cpu-runtime -p fn64-runtime -p fn64-abi \
    -p fn64-render-wgpu -p fn64-audio -p fn64-net -p fn64-session
```

Static AOT (`recomp-rs`) cross-compile check:

```bash
scripts/pipeline-slot.sh --pool build --class diag -- \
  cargo build --target aarch64-linux-android -p fn64-abi --features recomp-rs
```

## Building the Debug-Signed ARM64 APK

`tools/android-poc/build-apk.sh` builds `libfn64_android_poc.so` for
`aarch64-linux-android` and packages/signs the APK directly with `aapt2`,
`zipalign`, and `apksigner` (no Gradle wrapper or external Maven blobs):

```bash
tools/android-poc/build-apk.sh --release --out /tmp/fn64-android-poc-debug.apk
```

Use `--debug` for faster unoptimized iteration.

## Running on an ARM64 Android Emulator or Device

Create the `arm64-v8a` AVD on `/Volumes/External/android-avd`:

```bash
export ANDROID_HOME=/Volumes/External/android-sdk
export ANDROID_SDK_ROOT=/Volumes/External/android-sdk
export ANDROID_AVD_HOME=/Volumes/External/android-avd
export AVDMANAGER_OPTS="-Dcom.android.sdkmanager.toolsdir=$ANDROID_SDK_ROOT/cmdline-tools/latest"
echo "no" | avdmanager create avd \
  -n fn64-arm64-api34 \
  -k "system-images;android-34;google_apis;arm64-v8a" \
  -d pixel_6 \
  --force
# Ensure hardware GPU acceleration is enabled in the generated AVD config:
sed -i '' 's/^hw.gpu.enabled=.*/hw.gpu.enabled=yes/; s/^hw.gpu.mode=.*/hw.gpu.mode=host/' \
  "$ANDROID_AVD_HOME/fn64-arm64-api34.avd/config.ini"
```

Boot the emulator (hardware host GPU for real Vulkan):

```bash
"$ANDROID_SDK_ROOT/emulator/emulator" \
  -avd fn64-arm64-api34 \
  -no-window -no-audio -gpu host -no-snapshot-load &
"$ANDROID_SDK_ROOT/platform-tools/adb" wait-for-device
```

Install and launch the APK:

```bash
ADB="$ANDROID_SDK_ROOT/platform-tools/adb"
"$ADB" install -r /tmp/fn64-android-poc-debug.apk
"$ADB" logcat -c
"$ADB" shell am start -n app.fn64.poc/android.app.NativeActivity
"$ADB" logcat -s fn64-android
```

### Booting a User-Supplied ROM (Optional)

Push a normalized `.z64`, `.n64`, or `.v64` cartridge image into app-private
external storage (never bundled into the APK):

```bash
"$ADB" shell mkdir -p /sdcard/Android/data/app.fn64.poc/files
"$ADB" push /path/to/your-rom.z64 /sdcard/Android/data/app.fn64.poc/files/boot.z64
"$ADB" shell am force-stop app.fn64.poc
"$ADB" shell am start -n app.fn64.poc/android.app.NativeActivity
```

Remove the file to return to the built-in clean-room synthetic test ROM:

```bash
"$ADB" shell rm -f /sdcard/Android/data/app.fn64.poc/files/boot.z64
```

### Shutting Down the Emulator Cleanly

```bash
"$ADB" emu kill
```
