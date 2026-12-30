# Mod Profiles (`fn64.mod-profile.v1`), RFC 3284 VCDIFF & Ordered Patch Stacks

fn64 provides a clean-room, deterministic, offline-only mod profile system
(`fn64.mod-profile.v1`) for composing ordered binary patch stacks, isolated
title settings, validated M1 memory rules, and F1 verified HD texture packs
under a single content-addressed cryptographic receipt. Zero commercial game
titles, zero ROM keys, and zero bundled mod packages exist anywhere in the
repository.

## Dependency-Free RFC 3284 VCDIFF & Ordered Patch Stacks (`fn64-rom-intake`)

- **Pure-Rust VCDIFF decoder (`apply_vcdiff`):** implements RFC 3284 Sections 2–5
  (deriving the 256-entry default code table from Section 5.6) plus RFC 1950
  Section 2.2 Adler-32 and xdelta3's documented opaque application header
  (`hdr_indicator` flag `0x04`, up to 64 KiB, skipped without interpreting
  embedded filenames) and per-window Adler-32 checksum (`win_indicator` flag `0x04`).
  - Enforces strict bounds: source `<= 64 MiB`, patch `<= 65 MiB`, checked
    MSB-first base-128 integers (`<= 10` bytes, rejecting leading `0x80`
    overlong encodings, overflow, and truncation), header flags `0` or `4` only
    (rejecting secondary compression, custom code tables, reserved bits, and
    non-zero versions), `1..=4,096` windows, target window `1 B..=16 MiB`,
    cumulative target `<= min(cap, 64 MiB)`, `<= 16,777,216` executed ops,
    per-window NEAR/SAME cache reset, forward self-overlapping copy expansion,
    exact target window length, and exact Adler-32 check when present.
  - Because VCDIFF does not carry an authenticated source checksum,
    `PatchFormat::Vcdiff::verifies_source_checksum()` returns `false`. VCDIFF
    is profile-only at the shell boundary: single-patch `--patch` and home
    soft-patch launches refuse VCDIFF loudly (`PatchError::VcdiffRequiresProfile`)
    while preserving legacy single BPS/IPS behavior.
- **Ordered patch stacks (`apply_patch_stack`):** executes a declared sequence
  of `BPS | IPS | VCDIFF` steps atop the normalized canonical big-endian `.z64`
  source image (`B`) without mutating the source file on disk.
  - Every step verifies exact input SHA-256, exact patch SHA-256, and exact
    output SHA-256, and refuses swapped header magic, duplicate patch digests,
    per-step no-ops, or cycles returning to an earlier image.
  - Empty stacks require `source == output`. Cumulative caps: at most 32 steps,
    256 MiB total patch bytes, and 512 MiB total intermediate/final outputs.

## Author and validate a profile

Use a desktop build with `runtime-rom` for both commands.

```sh
fn64 mod init base.v64 --patch first.ips --patch second.bps --patch last.vcdiff --out my-mod --name "My Mod"
fn64 mod validate my-mod/profile.toml --rom base.v64 --json
```

Repeat `--patch` in application order. The output directory must be new or
empty. `init` normalizes the source ROM, detects patch formats by magic,
computes all input, patch and output hashes in memory, and checks the staged
profile with the launch resolver. It publishes numbered copies such as
`step-00.ips` alongside `profile.toml`. Neither ROM is written. Keep these
files together when moving the profile. The default ID is `local-mod`.
`--name` lowercases ASCII letters, replaces whitespace with hyphens and
prefixes numeric starts with `mod-`. The resulting ID must begin with a
letter and contain at most 64 lowercase letters, digits, dots, underscores
or hyphens.

`validate` uses the same confined reads, ordered patch checks, derived boot
discovery, settings, memory rules, texture checks (wgpu) and permission
checks as offline preview. It exits zero on success. With `--json`, stdout
contains the profile ID, source, derived and receipt SHA-256 values, patch
and rule counts, permissions and `"valid": true`. Failure returns a nonzero
exit status and an `error` string. Patch steps are numbered from zero.
Neither command launches the game, grants approval or creates child storage.

## Share a romless mod bundle

Use a desktop build with `runtime-rom`. To share a v1 profile, first check
it against your own base ROM. Then build the bundle and send only the
`.fn64mod` file.

```sh
fn64 mod validate my-mod/profile.toml --rom base.v64
fn64 mod build my-mod
fn64 mod build my-mod/mod.toml --out releases/my-mod.fn64mod --force
```

The first build writes `my-mod.fn64mod` beside the directory. The last
command shows an alternative for a manifest named `mod.toml` and an existing
`releases` directory. Build accepts either manifest path or a directory.
In a directory it looks for `mod.toml` first, then the `profile.toml` made
by `mod init`. The archive always uses `mod.toml`. Use `--force` to replace
an existing output. The report includes the path, file count, archive size
in bytes and SHA-256. Identical inputs produce identical archives.

Only the manifest, referenced patches, memory rules (including `.gs`),
texture files, optional `README.md` and a flat `docs/` folder of `.md` or
`.txt` files are included. A referenced flat ZIP of native textures is
expanded into a folder at the same relative path before texture validation.
Keep ROMs out of the package. Build and install reject ROM extensions and
all three N64 byte-order signatures, links, unsafe paths and case aliases.

## Install and play a bundle

```sh
fn64 mod install my-mod.fn64mod
```

This verifies the bundle and prints the installed directory and launch
command. Replace `base.z64` in that command with your own matching ROM.
The default directory is `<user-data>/fn64/mods/<profile-id>/` or
`<profile-dir>/mods/<profile-id>/` with `--profile-dir`. Reserved names
are prefixed with `mod-` and trailing dots are removed. To pick a directory
and check the installed profile before playing, use

```sh
fn64 mod install my-mod.fn64mod --dest installed
fn64 mod validate installed/mod.toml --rom base.v64
fn64 --mod-profile installed/mod.toml --rom base.v64
```

Choose a new or empty directory. **Install with `--force` replaces the
entire destination**, including local edits, only after the staged copy
passes verification. Replacement requires atomic directory exchange on
the destination filesystem (macOS or Linux).

Both commands check the closed manifest, patch formats, hashes and declared
chain, settings, memory rules, textures and permissions without a ROM.
Only validation with `--rom` or launch can check the actual base, apply
the patches and verify the resulting image. Neither bundle command grants
approval. Only install mods from trusted sources. Internal checksums catch
corruption but do not identify the publisher.

The format is ZIP32 with sorted forward-slash names, Stored entries, mode
0644 and a fixed timestamp of 1980-01-01 00:00:00. The generated
`bundle-sha256.txt` lists every other file in path order, one lowercase
SHA-256, two spaces, path and LF per line. Install also accepts bounded
Deflate entries. Limits include 4,096 entries, 65 MiB per entry, 512 MiB
total expanded, 516 MiB on disk and 100:1 expansion. The profile limits
below also apply.

## Closed Manifest Schema (`fn64.mod-profile.v1`)

A mod profile is a single UTF-8 TOML file (`<= 256 KiB`, nesting depth `<= 16`,
no extra fields, no duplicate keys, no includes, no globs, and no environment
interpolation):

```toml
schema = "fn64.mod-profile.v1"
id = "synthetic-example"
source_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
output_sha256 = "2222222222222222222222222222222222222222222222222222222222222222"

[[packages]]
id = "core-patch"
version = "1.0.0"
dependencies = []
permissions = ["image.patch"]
settings = []
memory_rules = []

[[packages.patches]]
path = "patches/step1.vcdiff"
sha256 = "1111111111111111111111111111111111111111111111111111111111111111"
format = "vcdiff"
input_sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
output_sha256 = "2222222222222222222222222222222222222222222222222222222222222222"
```

### Bounds, Confinement, Ordering & Permissions

- **Global caps:** up to 32 packages, 128 dependency edges, 32 patches
  (256 MiB total input / 512 MiB total output), 128 settings, 16 memory rule
  files (`<= 1 MiB` each, `<= 4,096` total rules), and at most 1 flat F1
  texture pack (`<= 4,096` files, `<= 256 MiB` encoded, `<= 512 MiB` decoded
  including mip chains). Empty profiles are rejected.
- **Path confinement (`RelPath`):** every referenced path is relative to the
  manifest directory with no symlinks, no `.` or `..` components, no traversal,
  no Windows reserved device names, no trailing dots/spaces, and no case-fold
  aliases.
- **Explicit execution order:** package array order followed by intra-package
  patch array order is authoritative (no implicit topological sort). Every
  dependency must match an exact declared package version, be acyclic (cycles
  report the exact chain), and appear earlier than its consumer.
- **Exact permission set equality:** each package must declare the exact set of
  capabilities it uses from `{image.patch, settings.simulation,
  settings.presentation, memory.read, memory.write, textures.present}` —
  missing or surplus grants fail closed.
- **Isolated settings, rules, and textures:**
  - Title settings resolve in memory against the derived ROM's pure discovery
    declarations only (never inheriting outer `fn64.toml` `[game.<sha>.settings]`
    and rejecting `save-type`, `flash-handle-vram`, unknown keys, and
    duplicates). Once booted, profile settings, P1 accessory, and texture
    folder controls are frozen for the session.
  - Memory rule files merge into a single `MemoryRuleGroup` with dense global
    `sequence_number`s (`package/file-index/rule-id`), rejecting pairwise
    physical RDRAM writer span overlaps across KSEG0/KSEG1 aliases and `U8`/`U16`
    widths even for disabled or predicated rules.
  - Texture packs validate strict flat F1 staging (canonical native PNG/KTX2
    filenames only, no subdirectories/symlinks/competing formats), compute the
    sorted `fn64.pack.tree.v1` digest, require the `wgpu` renderer, and commit
    atomically from immutable verified bytes cached under the child profile.

## Canonical Receipts, Child Profile Isolation & Save-State Bit-5 Gating

Four distinct SHA-256 newtypes prevent identity confusion:

- `B` (`SourceRomDigest`): normalized canonical `.z64` base ROM SHA-256.
- `D` (`DerivedRomDigest`): final post-stack derived ROM SHA-256.
- `S` (`ProfileSimPolicyDigest`, domain `fn64.mod.sim.v1`): canonical
  big-endian hash of derived ROM identity, patch stack, save chip, TV type,
  active simulation settings, and active M1 memory rules digest.
- `R` (`ProfileReceiptDigest`, domain `fn64.mod.receipt.v1`): canonical
  big-endian hash of the complete resolved profile (manifest metadata, packages,
  ordered patches, resolved settings, rules, texture pack tree hash, and `S`).

### Child Profile Layout & Local Approval

- Local approvals are stored owner-only (`0600` on Unix) under the outer data
  root at `<outer-saves-parent>/mods/approvals/<R>` containing the exact
  canonical receipt bytes.
- The isolated child profile lives at `<outer-saves-parent>/mods/v1/<B>/<R>`
  with its own `saves/<D>.sav`, `saves/<D>.p1.mpk`, `states/<D>/` (including
  undo/redo), `config/`, `textures/<D>/`, and `receipt.bin` (recomputed and
  verified on reuse).
- Previewing a profile never writes approvals or materializes the child
  profile. Lock or storage failures under a mod profile abort launch instead of
  falling back to volatile saves or outer files. Derived ROM bytes never enter
  the ROM shelf or global ROM store.
- **Native AOT caching & Quick Launch:** Legacy `--patch` soft-patched ROMs
  (`.bps`/`.ips`) and approved patch-bearing mod profiles (`.bps`/`.ips`/
  `.xdelta`/VCDIFF with `D != B`, no memory rules, and no WASM extension)
  compile, trial, cache, and execute native AOT builds keyed cleanly by the
  post-patch effective normalized ROM SHA-256 (`aot-cache/<D>/fn64-<D>`),
  recording provenance metadata in `fn64-<D>.json` while leaving base ROM files
  untouched on disk and keeping derived builds isolated from unpatched base ROM
  caches and online room negotiation. Settings-only mod profiles (`D == B`) and
  mod profiles declaring memory rules or WASM extensions remain on the
  dynamic-mapped runtime and never read or write `aot-cache/<B>/`. Before
  executing native code, `enter_native_build` pins `--approved-mod-receipt <R>`
  across `exec`, `Shell::boot` re-verifies the pinned `<R>` against the
  recomputed receipt and local approval store, and `InstalledRom::start`
  verifies `generated.rom_digest == D`, re-validates `ModProfileProvenance`
  chain integrity (`verify_for_rom(D)`), and checks `expected_provenance`
  (`B`, `D`, `R`, `S` or `B`, `P`, `D`). Quick Launch snapshots are stored
  under `<child>/states/<D>/` (or `<states>/<D>/` for legacy `--patch`) and
  gated by the same `D`/`R`/`S` save-state policy.

### Save-State Header Bit 5 (`FLAG_MOD_PROFILE`)

Save-state slot metadata (`fn64_session::save_states::meta`) uses bit 5
(`1 << 5`) to record `R` followed by `S` (64 bytes) when and only when a mod
profile is active. Unprofiled save-state encodings remain 100% byte-identical.
Slot summaries, `try_load`, `UndoRing::read_state`, `usable_now`, safety
backups, and undo/redo all enforce exact `D`, `R`, `S`, M1 rules digest, and
active `WriteOnce` latch compatibility.

## CLI, `fn64.toml` & Home UI

Pass `--mod-profile <PATH>` on the command line or `mod-profile = "<PATH>"` at
the top level of `fn64.toml` (there is no environment-variable override):

```sh
fn64 --rom path/to/source.z64 --mod-profile path/to/profile.toml
```

- Pass `--no-mod-profile` to ignore a `mod-profile` configured in `fn64.toml`.
- Combining `--mod-profile` with `--patch`, `--memory-rules`, `--netplay-*`,
  `--room-link`, `--record-flight`, `--replay-flight`, `--export-video`, or
  `--demo` fails closed. Native AOT lifecycle flags (`--finish-native-build`,
  `--trial-start`) and CLI `fn64 recompile` / `fn64 pack` / `fn64 inspect`
  accept `--patch` (`.bps`/`.ips`) and `--mod-profile` (mutually exclusive) and
  key outputs by the post-patch effective normalized ROM SHA-256 (`D`).
  `fn64 recompile --mod-profile` and `fn64 pack --mod-profile` require prior
  local receipt approval and native-AOT eligibility (`D != B`, no memory rules,
  no WASM extension), while `fn64 inspect --mod-profile` remains open for
  read-only inspection.
- The Home UI previews packages, permissions, `B`/`D`/`R` prefixes, and child
  profile path before asking for explicit confirmation, provides a separate
  "Launch Unmodified" action, and passes internal `--approved-mod-receipt <R>`
  (which acts strictly as a comparison pin against the local approval store).
- Switching ROMs, returning home, launching clean/legacy-patched games, or
  spawning online room runners strips `--mod-profile` and
  `--approved-mod-receipt` and emits `--no-mod-profile`.
- Netplay and mod profiles enforce a bidirectional session interlock in
  addition to CLI rejection; `fn64-net/src/fingerprint.rs` is unchanged.
