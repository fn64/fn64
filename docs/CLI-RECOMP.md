# Playing and recompiling from the command line

Run `fn64` with no arguments to open the desktop app. Existing launches such as
`fn64 --rom ~/Games/cart.z64` still work. To start directly from a frontend,
put the path to the game immediately after `play` and quote paths with spaces.

```sh
fn64 play "$HOME/Games/cart.z64" --fullscreen --no-launcher
fn64 play "$HOME/Games/cart.z64" --preset hd-widescreen --volume 60
```

`play` uses a ready native build when available. By default it starts the
dynamic engine while a missing build is prepared. Use `--build-first` to wait
or `--no-native` to disable native code for this launch. All the runtime options
in `fn64 --help` work after the path.

## Stream a homebrew debug console

```sh
fn64 play demo.z64 --isviewer
```

`--isviewer` attaches the [ISViewer debug port](../crates/fn64-abi/src/debug_port.rs)
for offline play. Write text at physical `0x13FF0020` and its byte count at
`0x13FF0014`. Guest flushes can split a line. The shell prints complete
lines to stdout alongside normal runner messages, flushing at each newline
or 64 KiB. It replaces invalid UTF-8 and removes control characters except
tabs and newlines. Without the flag the cartridge window stays open bus.
The device is visible to guest probes, so netplay rejects the flag.

## Create and check an offline mod

```sh
fn64 mod init base.z64 --patch a.ips --patch b.bps --out my-mod --name "My Mod"
fn64 mod validate my-mod/profile.toml --rom base.z64 --json
```

See [mod authoring](MOD-PROFILES.md#author-and-validate-a-profile) for
VCDIFF, output layout and diagnostics. Both commands use the desktop
runtime's resolver without booting or approving the profile.

## Check the installation and the image

```sh
fn64 doctor
fn64 inspect "$HOME/Games/cart.z64"
```

`doctor` reports the binary version and digest, engine revision match, compiler
availability, compiled graphics backends and cache size. It works offline.
`doctor --check-relay` also waits up to two seconds for a TCP connection to
the default relay. This checks connectivity only.

For native builds, install the matching engine from a clean checkout with
`scripts/install-desktop-app.sh "$HOME/.local/bin/fn64"`. The engine includes
`fn64-discover`, the desktop libraries and a record of the compiler used to
build them. Keep that toolchain installed. The CLI also recognizes a matching
engine installed beside the executable. Leave at least 5 GB free on the build
volume and choose an output directory outside the source checkout.

`inspect` normalizes the ROM, then shows the header, file byte order, size,
SHA-256, boot chip, inferred save hardware, texture directory and cached build
status. The full digest names the texture folder. Unknown save hardware is
reported as unknown when the boot code cannot be analyzed. Readiness means
the boot image was recognized and the compiler is installed. Only a completed
build can tell you whether the full program compiled.

## Convert battery saves

Close the game first. These desktop commands use the active player's profile.
Pass `--profile-dir DIR` to work in an isolated profile. The ROM can be a raw
image or a single-game archive. All three commands accept `--json`.

```sh
fn64 saves show cart.z64 --json
fn64 saves import cart.z64 original.sra --format project64 --chip sram
fn64 saves export cart.z64 copy.srm --format retroarch-srm
fn64 saves import cart.z64 original.mpk --format mupen64plus --port 2
fn64 saves export cart.z64 copy.pak --format everdrive --port 2
```

`show` lists the resolved chip, cartridge and four Pak paths, and the backup
count. Import reads one slot, locks the destination and verifies a new
`.import-<timestamp>.bak` copy of any old image before atomic replacement.
The original input stays untouched. Export writes one slot and preserves
the other slots when updating an existing container.

Use `--chip eeprom4k|eeprom16k|sram|flashram|pak` to override discovery for
this command. It leaves the game's [save setting](SETTINGS.md#cartridge-saves)
unchanged. A 128 KiB file alone cannot identify FlashRAM. A Pak extension
or `--port 1` through `--port 4` selects a Pak. The port selects both the
local file and the container slot, defaulting to 1. Desktop play mounts
port 1. The other paths are for exchanging images.

| Format | Interchange layout |
| --- | --- |
| `fn64` | Raw hardware bytes. EEPROM is 512 or 2048 bytes, SRAM and each Pak are 32 KiB, FlashRAM is 128 KiB. |
| `ares`, `everdrive`, `summercart64` | Console byte order for `.eep` or `.eeprom`, `.sra` or `.ram`, `.fla` or `.flash`, and `.mpk` or `.pak`. |
| `project64`, `mupen64plus` | Reverse each four-byte word in SRAM and FlashRAM. Keep EEPROM and Pak order. Accept single Paks and four consecutive Paks in a 128 KiB dump. |
| `retroarch-srm` | Mupen64Plus-Next combined image with the same word reversal for SRAM and FlashRAM. |

The default `auto` recognizes `.srm`, `.mpk` and unambiguous raw extensions.
Specify the format for `.sra` and `.fla` because both byte orders use those
names. Only explicit `project64` and `mupen64plus` imports fill a short,
nonempty EEPROM with erased bytes (`0xff`). Extra EEPROM bytes must be erased.
A new separate Pak file contains one port.

The combined layout occupies 296,960 bytes. EEPROM starts at `0x00000`
and uses 2 KiB, with 4 Kbit devices using only the first 512 bytes. Four
Paks start at `0x00800`, SRAM at `0x20800` and FlashRAM at `0x28800`.
New images start erased. Updating an existing image preserves all bytes
outside the selected device, including EEPROM padding and any trailing data.
When importing SRAM or FlashRAM from a `.srm` whose selected slot is all
`0x00` or all `0xff` while another cartridge slot contains non-blank data,
import still succeeds byte-exact and emits a non-blocking warning on stderr
(and in the optional `warnings` array under `--json`).

## Build one game or a collection

```sh
fn64 recompile "$HOME/Games/cart.v64" --out "$HOME/Native" --jobs 4 --run
fn64 recompile "$HOME/Games" --recursive --out "$HOME/Native" --jobs 4 --resume
fn64 recompile "$HOME/Games" --recursive --into-app-cache --resume
```

The first command builds and starts one game. Omit `--run` to stay in the
terminal. By default each game gets a directory under `./fn64-builds` named
after its normalized SHA-256. The executable, receipt, summary and a local
record of the source path stay together. Keep the original ROM available.

Folder builds scan the immediate directory unless you pass `--recursive`.
They accept `.z64`, `.v64`, `.n64` and single-image `.zip` files. Extract
archives with multiple games first. Copies in different byte orders count
once. A bad file gets its own error row and the next game still builds.
`--jobs` limits compiler workers per game. When omitted, `fn64 recompile` and
`fn64 pack` use `FN64_RECOMPILE_JOBS` if set, or automatic host parallelism
(all available cores up to 8, reserving 2 cores above 8). `--shard-backend`
selects the generated CPU shard compiler (`auto`, `c`, or `rust`; overrides
`FN64_SHARD_BACKEND`). The default `auto` mode prefers the fast C99 shard
backend whenever a verified host C compiler (`clang`, `clang-cl` on Windows
MSVC, or `gcc`/`cc` on Unix) is available, and falls back cleanly to Rust
shards otherwise (for example on Windows MSVC hosts without Clang). Games build
in path order so each gets the full worker budget.

`--resume` checks the build identity and executable digest before reusing a
result. A changed ROM gets its own directory. A damaged executable is rebuilt.
`--into-app-cache` uses the desktop cache instead of `--out` and reuses current
builds automatically. The app still checks a newly cached game before using
it for automatic native play.

Cached games use your profile's `fn64.toml`. To give a build its own
`--config` or `--preset`, choose `--out`. You can combine `--into-app-cache`
with `--pack-standalone` to put those defaults in the bundle alone. The
desktop app and `--run` will keep using your profile.

The summary counts proven function entries and reports the percentage of
staged instruction words covered by native code. This measures the build.
It cannot predict the fraction of a play session spent running native code
or whether a game will play through. Older builds may lack these counts.

## Carry settings from the app into a build

Tune the audio and picture in the app, save your changes, then export from
the same profile. You can also try a preset or change one setting at export.

```sh
fn64 --export-config "$HOME/playing.toml"
fn64 --preset 120hz-modern --frame-rate 60hz --export-config "$HOME/display.toml"
fn64 recompile "$HOME/Games/cart.z64" --config "$HOME/playing.toml" --out "$HOME/Native"
```

The export keeps playback settings and per-game preferences. It omits the
ROM path, debugging options and network session details. Review any local
texture paths before moving the file to another machine.

| Preset | What changes |
|---|---|
| `crt-purist` | Original camera, classic aspect, native resolution and cadence, integer scaling, scanlines |
| `hd-widescreen` | Wide camera, 16:9 presentation, 4x internal resolution, CRT filter off |
| `120hz-modern` | 120 Hz presentation, guarded 3D interpolation and low audio latency |
| `online-lockstep` | Native cadence, safe audio buffering, interpolation and instant replay off |

A preset changes presentation only. Joining an online game still requires
a room. Explicit flags take priority over a preset, which takes priority
over the settings it covers in the file. Other settings are left intact.

A small `fn64.toml` can look like this.

```toml
quick-launch = true
auto-fetch-box-art = false
# box-art-index-url = "https://example.org/art/index.json"
# hd-texture-pack = "/absolute/path/to/replacements"

[audio]
volume = 0.65
muted = false

[video]
instant-replay = true
solo-screen-crop = "off"
```

Use `--volume 65` for the same volume on the command line. `--muted` mutes
output and `--muted off` restores it. `--quick-launch`, `--auto-fetch-box-art`
and `--instant-replay` take `on` or `off`. Quick Launch still respects offline
and recording restrictions. Select a split-screen seat with
`--solo-screen-crop p1` through `p4` or use `off` for the whole picture.
`--hd-texture-pack` points directly to the replacement files. See the
[runtime options](RUNTIME-KNOBS.md) for the corresponding keys.

## Edit HD textures during play

```sh
fn64 --rom "$HOME/Games/cart.z64" --dump-textures "$HOME/Workshop/originals" \
  --hd-texture-pack "$HOME/Workshop/overrides" --watch-textures
```

Use the wgpu renderer and an enhanced render scale to see overrides. Both
workshop options are off by default, launch-only and unavailable in netplay.
Without a directory, `--dump-textures` retains the profile's native-key dump
behavior. With a directory, it exports RT64 v5 PNGs and `rt64-associations.json`.
Use a dedicated output path without user symlinks or parent traversal.

For a resolved row, open `<rt64_v5>.png` from originals and save the edited
copy as `<fn64>.png` in overrides. Keep the 32 lowercase hex digits from
the manifest. The watcher uses the active folder at launch, including the
default per-game folder if you omit `--hd-texture-pack`. If a save fails
validation, the previous image stays live. Pinned mod profiles reject
watching. See [workshop limits and file naming](TEXTURE-IMPORT.md#live-texture-workshop).

## Assemble a standalone game

```sh
fn64 pack "$HOME/Games/cart.z64" --target linux --config "$HOME/playing.toml" --out "$HOME/Bundles"
fn64 pack "$HOME/Games/cart.z64" --target macos --romless --audit-rom --preset crt-purist
fn64 recompile "$HOME/Games" --pack-standalone --target windows --romless --out "$HOME/Native" --resume
```

Run the example for your host. The packager uses Python 3.11 or newer.
The target selects the bundle layout. It does not cross-compile the game.
Use a native executable built for the target CPU and operating system.
Building a macOS app also needs the platform command-line development tools.

`pack` accepts a ROM or an executable produced by `recompile`. If you moved
the executable away from its source record, add `--rom /path/to/cart.z64`.
Bundles go to `./fn64-packages` unless you specify `--out`. An existing bundle
is never overwritten. The combined `--pack-standalone` form defaults to the
host system and puts each bundle in its game's output folder. With
`--into-app-cache`, the bundle goes under `./fn64-builds` and only the
native build goes into the cache.

Keep the hidden JSON receipt beside each bundle. On a second run,
`--resume` reuses a bundle when the executable, ROM, settings, packaging
options and bundle contents still match. If the receipt is missing or
the bundle has changed, move the existing bundle aside before trying again.

Private bundles include the normalized ROM by default. `--romless` leaves it
out. At first launch, supply the matching image to the linker or use
`--rom /path/to/cart.z64`. `--audit-rom` checks a ROM-less bundle for copied
ROM data. Recompiled and `--romless` bundles contain recompiled game code and
are for personal use only; do not redistribute them.

Both `pack` and `scripts/fn64-pack.py` accept `--config` and `--preset`.
The launcher loads the bundled `fn64.toml`. A player can still override its
values, for example with `--volume 40` or `--frame-rate native`.

## Reclaim disk space

```sh
fn64 cache list
fn64 cache clean --keep-current --dry-run
fn64 cache clean --keep-current
```

Close other versions of the app first. With `--keep-current`, cleanup prunes
superseded engines and older compiled games while retaining current builds
and Quick Launch snapshots. Omit it to also clear current game builds and
those snapshots. The running engine stays installed. Cleanup targets generated
files only. It leaves ROMs, cartridge saves, ordinary save states, unrelated
files and custom output folders alone. Use `--profile-dir DIR` to inspect or
clean an isolated profile.

## Script a batch

`inspect`, `doctor`, `cache`, `saves`, `recompile` and `pack` accept `--json`. Each writes
one JSON value to standard output. A batch returns a nonzero exit status if
any game failed, so read its report even on failure.

```sh
fn64 recompile "$HOME/Games" --into-app-cache --resume --json > build.json
python3 -c 'import json; print([r["source"] for r in json.load(open("build.json"))["results"] if r["status"] == "failed"])'
```

The report includes `built`, `resumed`, `duplicates`, `failed` and a `results`
array. Successful rows include `output`, `sha256`, `functions` and
`native_percent`. Failed rows explain the problem in `error`.

Print a completion script with `fn64 completions zsh`, `bash`, `fish` or
`powershell`. For example, run `source <(fn64 completions bash)` in a
compatible shell to enable completions for the current session.
