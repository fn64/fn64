# Settings and command-line options

The examples use `fn64` for the executable. Substitute `~/.local/bin/fn64`
after a [source install](../README.md#install-from-source) if `~/.local/bin` is not on `PATH`, or use your Cargo build.

[Launching](#launching) | [Configuration](#configuration) | [Saves](#cartridge-saves) |
[Shortcuts](#shortcuts) | [Video](#video) | [Audio](#audio) |
[Controllers](#controllers) | [Recording](#recording) | [Linked builds](#linked-builds)

## Launching

```sh
fn64                              # open the library
fn64 --rom game.z64               # also accepts .n64, .v64 and single-game ZIPs
fn64 --rom game.z64 --no-native   # use compatibility fallback once
fn64 --demo                       # try the window without a ROM
fn64 --help                       # list flags for this build
```

With the native engine installed, fn64 defaults to **build-first Native AOT**
(`play-while-building = false` under `[native]` in `fn64.toml`): when a game
does not have a cached native build yet, fn64 compiles and runs a short trial
with live progress UI before launching straight into Native AOT. Newly imported
ROMs and downloaded Free Games are also pre-warmed in the background when
automatic native builds are enabled. Set `concurrency = "auto"` (default: 2
concurrent builds on 8+ logical cores, 1 on fewer than 8 cores), `"1"`, or `"2"`
under `[native]` in `fn64.toml` (or from the **Build Queue** / **Settings ->
Native Engine** concurrency selector) to bound parallel batch builds while
splitting shard compiler jobs across active slots; foreground Play launches
always preempt to #1 with full cores. Pass `--no-build-first` or set
`play-while-building = true` under `[native]` in `fn64.toml` to launch on the
dynamic fallback while compiling, or open **Per-Game Settings -> Advanced /
Compatibility Fallback** for a single game. A ready build takes effect at
launch. Switching engines during play requires a restart.

To join an [online room](NETPLAY.md#entering-a-room), paste the complete invite
into **Multiplayer → Join**. The source installer creates a standalone executable,
so opening a link in a browser may leave the app closed. You can also use
`fn64 --room-invite <code>` to review the room before joining.

## Configuration

For settings with multiple sources, the first available value wins.

1. **A command-line flag.** `fn64 --render reference`.
2. **`fn64.toml`.** `--config <path>` if you give one, otherwise the first that
   exists of `fn64.toml` beside the shard root, `$XDG_CONFIG_HOME/fn64/fn64.toml`,
   or `<platform config dir>/fn64/fn64.toml` — the same directory the input and
   video configs already live in.
3. **The matching `FN64_*` environment variable**, where supported.
4. **The built-in default.**

For example, `FN64_RENDER=wgpu fn64 --render reference` uses the reference renderer.
Run `fn64 --render wgpu --hud --print-config` to inspect the resolved TOML without
launching a game. Save the output to reuse it. This excerpt shows the HUD override
and the default relay.

```toml
[video]
hud = true

[netplay]
relay-url = "wss://relay.fn64.app"
```

Commented-out settings are unset. The dump includes `input-overlay`,
`render-scale`, `upscale-style`, `sprite-filter`, `anisotropic-filtering`,
`texture-filter`, `color-32bit`, `geometry-precision`, `msaa`, `anti-aliasing`,
`vi-deblur`, `crt`, `integer-scale`, `hdr`, `remaster-lighting`, `widescreen-mode`,
`motion-interpolation` and `frame-rate` only when set on
the command line or in `fn64.toml`.
Otherwise the saved video settings apply.
For example, `--render-scale 2x` adds `render-scale = "2x"` under `[video]`.

## Online cheats

Rooms start with **Cheats: Off (host disallowed)**. To share cheats, save and
enable them in the game's Offline Cheats panel before hosting. In the lobby,
review the names and choose **Enable Host-Synced Cheats**. Only the host can
do this. Selecting another game resets the choice. With no eligible codes,
the lobby explains why cheats stay off.

Guests review the live policy before joining. **Join with Host Cheats** accepts
the displayed list. Cancel to leave. If the host enables cheats later, players
must accept them before play. Local files never override the room. During play,
the active count appears on screen. Open **F1** for the read-only names or
**Cheats: Off**. End the match before changing the policy.

Only constant writes, repeaters and memory conditions can be shared. GS button
codes (`88` and `89`) depend on local input and are refused. See
[Host-synced cheats](NETPLAY.md#host-synced-cheats) for limits and validation.

## Cartridge saves

The desktop app [detects the save chip](../crates/fn64-discover-core/src/host_bindings/save_chip.rs)
from the N64 Advanced Homebrew ROM Header (`"ED"` at `0x3C..=0x3D`) when present,
or from the cartridge's boot code (libultra and libdragon EEPROM, SRAM and FlashRAM
drivers). Standard drivers normally need no configuration. The separate
[embedded accessory table](../crates/fn64-shell/src/cartridge_accessories.rs)
helps select a controller accessory.

If the driver is hidden in compressed code, detection can miss it. Open
**Manage Saves** from the game menu in the Library or **Save States** in the
Quick Drawer to pick a per-game **Save Chip** (`Auto`, `EEPROM 4k`,
`EEPROM 16k`, `SRAM`, `FlashRAM`, or `None`) without editing `fn64.toml` by
hand, or click **Show Save Files** to open the saves folder in your file
manager. To override the result manually in `fn64.toml`, replace `<sha256>`
with the normalized ROM's SHA-256:

```toml
[game."<sha256>".settings]
save-type = "eeprom4k"   # none, eeprom4k, eeprom16k, sram, flash
```

Use [the save tools](CLI-RECOMP.md#convert-battery-saves) to find, import
or export battery images. Desktop play and room hosts use the normalized
ROM digest for the active player's `.sav` and `.p1.mpk` files. Only linked
games migrate old filename-based SRAM saves. During play the mounted save
stays in memory. External edits do not enter guest reads or online checks.

On opening an existing cartridge save, fn64 tries to keep five recent
pre-session images in `<digest>.sav.copies/session-<number>.bak`. If the cartridge
cannot flush on clean exit, or a game wrote to temporary memory, fn64 tries
to verify a new `.unsaved-<timestamp>.sav` in `recovered` beside `saves`,
then in the system temporary folder under `fn64-recovered`. Check the exit
log for the path or failure. Confined profiles keep recovery inside their
own saves folder. A crash or panic skips exit recovery.

Before replacing an automatic state from a different format version,
fn64 keeps a copy beside it as `auto.v<version>-<digest>.fn64state`.
This does not upgrade the state. For an intact format 24 state, the session
library's `InGameSaves::salvage` writes the decoded cartridge and available
Pak images to a new directory without loading the state into a game.

## Shortcuts

| Key | During play |
| --- | --- |
| **F1** | Open the Quick Drawer to save or load a slot, choose a look, change widescreen or adjust game audio. It also opens display and latency settings, controllers, texture packs, online play and full Settings. |
| **F2** | Save a screenshot at the displayed size, aspect and filter. It includes the game's HUD and excludes the shell UI and black bars. |
| **F3** | Toggle the performance HUD. Pass `--hud` to show it at launch. |
| **F4** | With the HUD visible and geometry controls available, cycle Native, 2×, 4× and Auto if the key is unbound. |
| **F5**, **F9** | Save or load the active state slot. **F9** always loads the active state slot even when Instant Replay is enabled. |
| **F6**, **F7** | Cycle the host frame rate or toggle the last Solo screen selection. |
| **F10** | Save an Instant Replay clip if enabled and the key is unbound. |
| **F11** | Toggle fullscreen. |
| **Esc** | Exit fullscreen first if fullscreen; otherwise toggle the Quick Drawer (never quits the game silently). Quit from **Quit** in the Quick Drawer (online matches require confirmation). |
| **V** | Hold for Push-to-Talk in online room voice chat (rebindable to any free key or gamepad button in **Controllers & Paks** or **Online Room**). |

Loading a state replaces the cartridge save after copying the current file to
`.pre-load.bak`. Save states are unavailable online and in linked builds.
In Settings, **F1**, **F2** and **F3** select Input, Video and Audio. **Esc**
cancels key capture or closes the current panel.

## Video

Open **F1 → Display & Latency** or **Settings → Video**.

### Frame rate and motion

`--frame-rate native|30hz|60hz|120hz` or `[video] frame-rate` sets the host
presentation target. **F6** changes it during play and shows the new target on screen. Game logic and audio keep
their original timing. A higher target can repeat frames.

**Smooth 3D motion** is a separate opt-in control. Use
`--motion-interpolation guarded-3d` to interpolate supported 3D scenes.
It adds one game frame of visual delay (about 17–50 ms). The default is
`off`, even at 120 Hz. Online matches lock smooth motion and camera changes.

### Resolution and filters

**Display filter** controls how the GPU scales the game image to the window. **Sharp** preserves pixel
edges and **Smooth** blends adjacent pixels when the image is enlarged. When
the image is larger than the window, both filters average every source pixel
that a window pixel covers. The selection is saved for the
next launch. **3D resolution** controls how densely the GPU draws supported
geometry. **Native**, **2x**, **4x** and **Auto** are offered for every ROM under the
wgpu renderer and saved per ROM. Interactive desktop launches default to
**Auto** (fitting HD resolution to the window); scripted, headless, and capture
runs stay at deterministic 1x unless overridden. Menus and fields that cannot be
reconstructed use the game's own VI image, so some ROMs show no change. A single
launch accepts `--render-scale 1x|2x|4x|auto`. The same values work for
`render-scale` under `[video]` in `fn64.toml`. A saved `8x` setting loads as 4x.

The Quick Drawer Look Presets offer **Original**, **Crisp HD**, **Remaster**
(Auto HD, subtle Remaster Lighting, 32-bit color debanding, and 16x anisotropic
filtering), and **Studio CRT**.

**Upscale style** chooses how that image is shown.
**Crisp HD** (the default) shows the GPU image directly. **Native Match** keeps
each original pixel's average color, at 2× and 4× only. A single launch accepts
`--upscale-style crisp-hd|native-match`, or `upscale-style` under `[video]`.

**2D HUD filter** changes how the game's pixel-art HUD and sprites look at
2× and 4×. **Edge Smooth** (the default) rounds stair-step diagonals while
straight strokes stay sharp, **Smart 2D** applies edge-aware pixel-art
upscaling (45° and 2:1 directional AA with sharp 90° corners and exact tile-edge
clamping) strictly to 2D texture-rectangle HUD, fonts, and sprites while leaving
3D perspective geometry untouched, **Smooth** blends neighboring pixels, and
**Off** keeps the console's square pixels. **MSAA** controls 4x hardware multisampling for 2x and 4x 3D geometry
(**4x** by default on native builds, or **Off** for single-sample; compatibility
dynamic fallback conservatively caps auto scale to 2x with MSAA Off unless
explicitly overridden).
**Anti-aliasing** defaults to **Off** so hardware MSAA is never stacked with
FXAA by default; enable **FXAA** to soften jagged edges across the whole image
before it is scaled to the window.

**VI de-blur** sharpens the native 1× picture. On wgpu titles with
presentation geometry control, it bypasses the N64 VI horizontal
blur, dither restore, divot, and VI edge anti-aliasing (so raw 16-bit dither
can be visible). On other native 1× fields it sharpens blurred horizontal
transitions in a post-pass. Enhanced 2× and 4× fields keep their MSAA edges
untouched.

**CRT shader** adds optional **Scanlines** anchored to the game's
vertical line grid, **Aperture Grille** (vertical RGB phosphor mask at display
pixel resolution), or **Studio Monitor CRT** (calibrated 2.4→2.2 CRT gamma,
luminance-modulated Gaussian scanlines, HiDPI integer-aligned aperture-grille
triads, and subtle bright-only phosphor halation). The drawer’s **CRT** preset
uses Studio Monitor CRT.

**Integer scaling** locks the viewport height
to the largest whole-number multiple of the source field height that fits the
window, falling back to the normal aspect fit when 1× does not fit.

**HDR output** (**Auto** or **Off**) uses an HDR display surface when supported
(lifting bright game highlights up to 1.5× while keeping the settings UI at
standard brightness) and falls back to SDR otherwise.

**Remaster lighting** adds subtle contact shadows and soft bloom around bright
highlights. Switch between **Subtle** and **Off** during play. The default,
**Off**, skips those passes and allocates no extra textures. These effects
leave guest memory and simulation state unchanged.

A single launch accepts `--sprite-filter off|smooth|edge-smooth|smart-2d`
(`smart-2d` / `smart2d` applies edge-aware pixel-art upscaling strictly to 2D
texture-rectangle HUD, fonts, and sprites at 2×/4× while leaving 3D perspective
geometry untouched),
`--anisotropic-filtering off|4x|8x|16x`,
`--texture-filter authentic|nearest|bilinear`, `--color-32bit off|auto|on`,
`--geometry-precision standard|high-precision`, `--msaa off|4x`,
`--anti-aliasing off|fxaa`, `--vi-deblur true|false`,
`--crt off|scanlines|aperture-grille|studio-monitor`, `--integer-scale true|false`,
`--hdr off|auto`, and `--remaster-lighting off|subtle`, or the matching keys
under `[video]` in `fn64.toml`.

### Widescreen and split screen

Use **Aspect** in the Visuals drawer, `--widescreen-mode classic|16:9|21:9`
or `widescreen-mode` under `[video]`. At 16:9 or 21:9 the renderer draws
supported 3D scenes at a minimum of 2× and keeps the HUD centered in 4:3.
Pure 2D scenes and raw RDP output retain the original 4:3 image with side bars.
A game with its own camera profile ignores this setting to avoid widening twice.

For split-screen play, open **F1 → Display & Latency** and choose **Solo screen**.
**F7** toggles the last selection during play. **Auto (My Seat)** follows the
local room seat, using top/bottom for two players and quadrants in reading
order for three or four. Without an assigned seat, Auto shows the full frame.
Use the manual left/right choices for vertical splits. The crop affects only
your display and stays available during online matches.

Set `solo-screen-crop = "p2"` under `[video]` or pass `--solo-screen-crop p2`
for one launch. Choices are `off` (offline default), `auto` (default in online
multiplayer rooms unless explicitly overridden), `p1`, `p2`, `p3`, `p4`,
`2p-top`, `2p-bottom`, `2p-left`, and `2p-right`. To hide divider bars, set
`crop-inset-px = 2` or pass `--crop-inset-px 2` to trim two source pixels
from each edge (default zero). Fill stretches the selection. Other aspect
settings preserve its proportions. Use `--print-config` to check overrides.

### Texture packs

Presentation-only **HD texture overrides** load automatically from
`<data_dir>/fn64/textures/<rom_sha>/<hash>.{ktx2,png}` (`.ktx2` takes
precedence over `.png`) during 2× and 4× GPU presentation (`--hd-textures false`
disables them). Pass `--debug-ui` and toggle **Dump Textures** in the Debug
tab (or pass `--dump-textures`) to save deduplicated decoded TMEM textures as
PNGs under `<data_dir>/fn64/textures/<rom_sha>/dumps/` off the render thread.
Neither feature alters guest RDRAM or simulation digests.

## Audio

Open the **F1** Quick Drawer to adjust **Game Volume** or **Mute** game audio
without affecting room voice.

Host audio overrides include `volume`, `music-volume`,
and `sfx-volume` (0.0–1.0), `muted`, `mute-on-unfocus`, `limiter` (0.85-knee
soft peak compression), and `audio-pack` (custom soundtrack packs indexed from
`<data_dir>/fn64/audio/<rom_sha>/<track_id>.{flac,wav,ogg}`, with optional
`pack.json` loop points). Custom audio packs require a title plugin's
`AudioPackHook` to select active tracks (no linked title opts in yet). Both
custom audio packs and Music/Game-audio balance run on the host side only and
never alter guest AI timing or simulation digests.

[Room voice](NETPLAY.md#built-in-room-voice-chat) starts muted. Use the lobby
to select a microphone. The **Tab** drawer also has controls during play.

## Controllers

Gamepads use the right stick for C directions and South and West for A and B.
The **Modern Dual-Stick** preset also binds the two spare face buttons (East
and North) to C-Down and C-Left alongside the right stick so players have both
digital and stick C-button access out of the box. In **Controllers & Paks**,
use the **Port 1..4** selector to inspect and rebind any player port, and use
the **Push-to-Talk** row to bind a keyboard key (default `V`) or gamepad button
for mid-game room voice chat.

**N64 controllers.** On Windows and macOS, fn64 recognizes these pads by
USB vendor and product ID and reads their own button numbers. All 14 buttons
are mapped without setup, and each port keeps the layout of its own pad, so an N64
pad and a DualSense can play together.

| Maker | Recognized IDs |
| --- | --- |
| Nintendo Switch Online N64 | `057e:2019` |
| 8BitDo | `2dc8:9002`, `2dc8:3830`, `2dc8:2869`, `2dc8:3019` |
| Hyperkin | `2e24:200b`, `2e24:0bff`, `0079:954e` |
| Mayflash | `2f24:00f4`, `2f24:00f5`, `0079:1879` |
| Raphnet | `289b:003c`, `289b:0061`, `289b:0063`, `289b:0064` |
| Adaptoid, RetroPort | `06f7:0001`, `1234:0004` |

- **Bindings.** Your own bindings take priority. Built-in presets that a port
  only inherits from P1, and the two extra C bindings of **Modern
  Dual-Stick**, do not apply to an N64 pad. The C buttons can be rebound in
  **Controllers & Paks**. An unbound C direction returns to its own C button,
  so it cannot be switched off.
- **Menus.** A confirms, B goes back and C-Left opens options. B also cancels
  while fn64 waits for a button to rebind. Home opens the menu. On a pad
  without Home, hold **L+Start** for 1 second. Holding R as well cancels
  this, because L+R+Start recenters an N64 stick.
- **Stick.** The pad's own octagonal gate already limits the stick, so
  `octagonal_gate` does not reshape it.
- **Rumble.** gilrs 0.11.2 has no rumble for these pads on macOS, or on
  Windows when it reads them as raw controllers.

The layouts come from the mappings shipped with gilrs 0.11.2 and are checked
in unit tests, not yet with a physical pad. See
[entry 73](HARDWARE-AMBIGUITY.md#73-c-up-and-c-down-on-the-switch-online-n64-pad)
for the open question about C-Up and C-Down on Windows. Combined Raphnet GameCube and N64 adapters
(`289b:0032`, `289b:0060`) are not in the table because the ID does not say
which pad is plugged in.

Linux and unlisted pads use the SDL mapping. If its name has an `N64` token
and it has no West button, East substitutes for the missing West binding. With
West and all four spare digital controls present, North, East, LeftThumb and
RightThumb give C up, down, left and right, and the menu buttons follow the
N64 layout above. An SDL mapping of your own that includes West also takes
this path on a recognized pad. Explicit bindings take priority.

The `gamepad::database::stock_database_reachability` test checks 52 N64
and 28 ordinary gamepad mappings. The fixture is a selection from
SDL_GameControllerDB shipped with gilrs 0.11.2 (see the accompanying
[license](../crates/fn64-shell/src/gamepad/LICENSE)). Run with `--nocapture`
to see missing controls per entry. This checks routing through SDL mappings,
not hardware or the direct N64 layouts above. Twenty-eight stock entries use
signed right-stick halves for digital C buttons, and gilrs drops the sign.
On Linux these need a digital SDL override, and Settings cannot rebind those
C buttons because they arrive as axes. Windows and macOS read the buttons of
recognized pads directly and need no override.
Two Android Admiral mappings lack D-pad entries, four combined Raphnet
mappings lack L and one Windows Mayflash mapping lacks R.

**Controller calibration.** The NSO N64 pad uses a fixed stick calibration on
macOS (SDL GUID `030000007e0500001920000001000000`) and on Windows
(`030000007e0500001920000000000000`). It was measured on macOS only. A
12-second rest and full-travel check on one Bluetooth controller gave
the following HID readings against a declared range of 0–65535. The
center is the median during the first half-second at rest.

| Axis | Negative direction | Center | Positive direction |
| --- | ---: | ---: | ---: |
| X (right positive) | 10608 | 32288 | 53536 |
| Y (up positive) | 54719 | 31471 | 8655 |

The shell centers and scales each direction before gilrs and game dead
zones. A push to 95% of the measured distance from rest reaches full
scale. Gain is limited to 2×. Another unit with the same center can
fall 5% short of the measured travel and still reach full scale. Shorter
travel undershoots. Longer travel saturates earlier, always within the
configured gate. A different center shifts those thresholds. This seed
stays fixed throughout play, recording and netplay. Other mappings keep
their usual input range. macOS cannot distinguish USB from Bluetooth by
this GUID. A USB unit with wider travel can reach full speed early. A
second controller with the same GUID shares the measured center, while a
different firmware GUID can miss the calibration entirely.

To calibrate P1, open **Input** in Settings (including standalone
`--settings`), release the stick and select **Calibrate stick**. Circle the
edge slowly and hold each direction briefly, then select **Save for next
game**. Leaving Input discards an unfinished sweep. Identical controllers
share a calibration. Each direction needs at least 40% travel from center.
The 2× gain limit means travel below 50% can still fall short of full speed.
Input suggests calibration after repeated short travel below 80%.
A sustained larger range on a calibrated pad can widen the next game's
range. This takes at least three consecutive axis reports. Calibration
never changes mid-game. Recording and netplay cannot update it. Restore
defaults clears saved calibrations for the next game.

Controller bindings live in `<config_dir>/fn64/input.toml`, supporting P1–P4
gamepad hot-plug, optional per-port binding overrides (`[port_gamepads.p2]` /
`p3` / `p4`), `stick_sensitivity` (`0.5..=2.0`, default `1.0`), and
`octagonal_gate` (default `true`, projecting circular thumbsticks onto the N64
octagonal boundary; N64 pads ignore it). Hold **Start+Select** for 1 second on
a gamepad, or **L+Start** on an N64 pad, to open the settings overlay without a
keyboard or mouse. Enable **Show input overlay**
in the Video tab (or pass `--input-overlay true`, or set `input-overlay = true`
under `[video]` in `fn64.toml`) to draw a live N64 controller schematic in the
bottom-left corner showing the controller state and rumble bit the guest reads
for your local port. Like the F3 HUD, keeping the input overlay on runs the
egui pass every frame (bypassing the plain-blit present cache and excluding
frames from `game_surface` census checks) without changing guest memory or
simulation timing.

## Recording

**Instant replay** is off by default. Enable it for one launch with
`--instant-replay`, or persist it with `instant-replay = true` under `[video]`
or the **Instant Replay** toggle in **Display & Latency** or **Visuals & Mods**.
Press **F10** when unbound or choose
**Save Last 15s Clip** in the Quick Drawer to export the available history to `screenshots/`
(or `--screenshot-dir`). Turning replay off discards the buffer.

Capture samples the game viewport without menus at up to 320×240 and 15 fps.
With the original aspect ratio, two-player Solo screen clips keep the wide
or tall shape of the selected half.
The last 15 seconds include 48 kHz stereo output, with silence when unavailable.
Capture uses up to 55 MB, with another 55 MB during a background save.
Saving requires `ffmpeg` on PATH with libx264 and AAC support. It writes a
fast-start H.264 (yuv420p) MP4 in the background. Allow about 55 MB of
temporary disk space plus the clip. Turning replay off or quitting cancels an
unfinished export, stops the encoder, and removes the temporary files. Wait for
the save notice to keep the clip.

### Controller replay

For a repeatable playthrough, pass `--controller-replay /path/to/route.schedule`
to the launcher or the bundled executable. The shell reads the
`fn64.controller-input-schedule.v1` file once, then samples it for each
successful controller read on each port. The log records input changes and
final read counts. Older replay harnesses updated input between guest steps
and could miss a button edge when two reads occurred in one step. Compare a
known in-game scene and clock when replaying an archived route. With
`--settings`, choose **Play** to begin the route.

### Offline export

Use `--frame-dump` to archive raw VI samples for renderer comparisons.

To export an `fn64.flight-recorder.v1` replay bundle to `.mp4` or `.webm`
without opening a window, pass `--replay-flight <bundle.json>` together with
`--export-video <out.mp4|out.webm>` (plus `--rom <path>`, and
`--boot-context <path>` for linked Rust builds). The exporter steps the session on the
guest clock using an isolated in-memory save copy, writes every committed VI
field and guest audio buffer to `ffmpeg` (requiring `libx264`/`aac` for MP4 or
`libvpx-vp9`/`libopus` for WebM), and checks any recorded state digests.
Override the encoder with `--ffmpeg-bin`. Use `--export-video-max-fields <N>` to cap
long runs. Missing tools, digest mismatches, or unsupported containers stop the
export with a non-zero exit status. Live `--record-flight` capture is not wired
into the interactive shell yet, so bundles must start at boot and automated
verification currently covers synthetic guests rather than a recorded retail
run.

## Linked builds

The following tools are for developers testing a private, game-linked executable.
They live in [scripts](../scripts/). Run the commands from the repository root.
For ordinary library play, use the [desktop app](../README.md#quickstart).

### Launcher

The linked launcher builds the Rust recompiler and wgpu renderer. Set these
variables to the matching tools for the linked game before using the examples.

| Variable | Script in the repository’s scripts directory |
| --- | --- |
| `launcher` | `play-*.sh` |
| `capture` | `capture-*-widescreen.py` |
| `check` | `check-*-widescreen.py` |
| `playback` | `check-*-playback.py` |

The launcher requires a ROM, its Rust host lookup table and an identity-checked
IPL3 boot context. Supply all three locally. Override with `ROM=`,
`RECOMP_RS_HOST_LOOKUP=`, `FN64_BOOT_CONTEXT=`, or `FN64_RENDER=reference` to
compare against the software oracle. Any flag you pass reaches the shell
verbatim and wins over the script's own — `"$launcher" --hud`, or
`--print-config` to see what a launch resolves to without launching it. Pass
`FN64_SKIP_EMIT=1` to reuse an
already-emitted crate and skip the recompile. Reuse requires the private
scratch receipt written by the original emission. It revalidates the exact
config, ROM, recompiler, fn64 worktree, and rewritten generated tree without
putting paths, ROM bytes, or generated output in git. A missing, malformed,
stale, or mutated receipt/tree fails before the shell build. The launcher
resolves an ambient
absolute or relative `CARGO_TARGET_DIR` once and uses that exact directory for
both builds and artifact selection. It prints the selected executable's
SHA-256 before starting and rejects a file that changes before launch. Reusing
a linked shell additionally requires `FN64_EXPECT_SHELL_SHA256` to name the
exact regular, non-symlink executable rather than accepting anything left at
that path. `--check-shell-reuse` performs that content-free preflight without
loading a ROM.

The `[fn64-stack]` banner at startup and exit shows the execution mode and
resolved renderer. If it says `reference-fallback`, check the preceding line
for the reason wgpu failed to initialize.

### Camera and playback checks

For a supported linked camera profile, choose **Widescreen 16:9** or
**Ultrawide 21:9** in Video settings. Choose **Original 4:3** to restore the
original view. Live 21:9 HUD placement remains unverified.

For a single launch, pass `--camera widescreen`, `--camera ultrawide`, or
`--camera original`.
To set the camera in `fn64.toml`, add `camera = "widescreen"`,
`camera = "ultrawide"`, or `camera = "original"` under `[video]`. The
command-line choice takes precedence over that file.

Use the widescreen capture script with the installed game bundle. Set
`APP` to the absolute path of your private app.

```sh
python3 "$capture" --app "$APP" --out /path/to/new-private-output
```

For a standalone linked executable, use `--shell /path/to/fn64 --rom /path/to/original.z64 --boot-context /path/to/boot-context.json` in place of `--app`.
The command runs both cameras on the same controller schedule. To compare a later
build at the recorded pose, add `--baseline /path/to/earlier/pair.json`. Both
modes must reach that controller read, swap, VI origin, camera state and
submitted vertex data. The comparison requires byte-identical guest and
post-VI pixels for both cameras. To recheck
the saved evidence without launching the game, run
`python3 "$check" /path/to/pair.json` and keep the
original ROM and schedule accessible at their recorded paths. The input
receipts retain the executable and boot-context digests for each run. The check
matches the input, swap and submitted model vertices, verifies the projection
and newly visible arena edges, then compares both health meters and the clock
at equal display height. The full check passes only when the scene and all three
HUD elements pass. Add `--render-scale 2x` or `--render-scale 4x` to record
and recheck genuine GPU detail at the selected density. The grader checks a
tagged enhanced field against its native pixels and reports whether both
cameras captured the same pose. At the verified 00:02 widescreen pose it
also measures straightness and placement of the diagonal ring rope. Use `--camera-only` for a camera-only result.
Run `scripts/review-gate.sh --playback` for the fast ROM-free capture,
grading and pacing tests. The regular local review gate also runs them.

To check a candidate on macOS, run the installed game through the same
widescreen match at Native, 2× and 4×. Allow about 4½ minutes and keep
the game visible. The run protects player saves and settings.

```sh
python3 "$playback" verify \
    --app "$APP" \
    --out "$HOME/playback-$(date +%Y%m%d-%H%M%S)"
```

The command verifies one runtime hash, stops at the first failing scale, and saves
`verified.json` with the log and launch receipt for each measured window.
Native and 2× each run for 4,300 guest fields, 4× for 7,400. The local
budgets require at least 58 fields/s, a maximum 100 ms host field interval
and zero missing or dropped audio slots. The local 2× and 4× gates also
require 48 and 28 distinct enhanced fields per second during the fight,
respectively. Repeated surface submissions do not raise this rate. Use
`record` and `check` separately to investigate one scale or regrade an
existing run. For a short diagnostic capture, pass e.g. `--pumps 600` to
`record`. Match grading requires at least 4,300 pumps and the match
checkpoint. Use `--min-pumps` on `check` to require a longer run.
The report brackets every increase in missing or dropped audio
slots between observed guest swaps, including losses after the last heartbeat.
The check grades wall-clock pump cadence and final audio loss, reports guest
swap spacing separately, and requires the requested enhanced density to reach
the surface throughout the match. At every scale the window must stay visible
from the first match heartbeat at or after controller read 1260 through the
final read. Its occlusion counter detects visibility changes between heartbeats.
Optional AppKit samples also detect a fully covered window and report boot
occlusion separately. The paired camera and HUD check above verifies the pixels.

### Private packaging

On macOS, build a private Finder app with the same linked game and controls:

```sh
"$launcher" --package-app "$HOME/Applications"
```

The app includes your ROM, its boot context and the linked runtime. You can
move it to another folder. Finder and the Dock use the game's generated icon
and title. The ROM keeps its filename so the app opens the same saves as the
terminal launcher. Double-click the app to open Video settings, then choose
**Play**. During a match, **F1** opens the Quick Drawer (with full **Settings**
inside). The linked launcher and
generic macOS packager both inherit the default banded rasterizer
(`FN64_PARALLEL_RASTER=1`). Pass `--raw-raster inline` or
`--raw-raster parallel` to `scripts/package-macos-game.py` to set the
bundle's `FN64RawRaster` metadata. An explicit runtime
`FN64_PARALLEL_RASTER` takes precedence. Pass
`--romless` (plus `--audit-rom <ref.z64>`) to produce a bundle that
prompts for a local ROM through the pre-boot ROM Linker. Keep game-specific
output private even when the bundle omits ROM bytes.
For cross-platform standalone bundles (`macos`, `linux`, `windows`), use
`scripts/fn64-pack.py --target <os> --mode standalone`. Building the macOS
bundle requires the macOS command line tools and an output directory without an
existing app of that name. Keep the resulting game bundle outside version
control.

### Plugin hooks

Title plugins can register read-only RDRAM watchers through
`TitlePlugin::rich_presence_hook` and `TitlePlugin::achievement_hook` to format
Discord `SET_ACTIVITY` JSON payloads and track edge-triggered achievement
unlocks. The shell polls registered watchers once per pump when `vi_swap_count()`
advances (coalescing multi-swap pumps), passing only an immutable RDRAM slice.
No linked title registers a watcher hook yet, and live Discord IPC socket
transport is not wired.
