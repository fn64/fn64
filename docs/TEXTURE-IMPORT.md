# Evidence-backed texture import and read-only `.nrm` inspection (Tier 3 M3)

Status: implemented on top of landed F1 local texture packs (`crates/fn64-render-wgpu/src/texture_pack/`).

This document defines the clean-room, presentation-only texture conversion and
read-only `.nrm` inspection contract implemented by Tier 3 M3. Everything in
this surface is strictly `Presentation`-scoped: it never mutates guest RDRAM,
never alters exact single-sample or compute guest rasterizers, never perturbs
`SimulationStateDigest`, and never executes or activates code payloads.

## Clean-room provenance

- **RT64 v5 TMEM hashing and `rt64.json` wire format:** MIT
  [RT64](https://github.com/rt64/rt64) port-source revision
  `d9817c68ffd7328cd0af383af124971489366e18`
  ([`docs/rt64/RT64-PORT-AUTHORITY.md`](rt64/RT64-PORT-AUTHORITY.md)),
  `src/common/rt64_tmem_hasher.h` (SHA-256
  `3267cd4a85c61e1a960df175eb64641a75dceccb8d38e680bb0fcf85912d15c5`) and
  `TEXTURE-PACKS.md`. Uses the locked `xxhash-rust` (`xxh3`, BSL-1.0, allowed
  in `deny.toml`). RT64's standalone `src/tools/texture_hasher` (GPL-derived
  Rice helper) is strictly excluded.
- **ZIP framing:** PKWARE APPNOTE sections 4.3–4.5 (ordinary single-disk Stored and
  raw Deflate subset via MIT/Apache `flate2` and `crc32fast`).
- **PNG validation and re-encoding:** W3C Portable Network Graphics
  Specification, 2nd Edition (`crates/fn64-render-wgpu/src/texture_pack/`).
- **`.nrm` container overview:** public mod-container overview (ZIP + root
  `mod.json` + optional assets), treated strictly as a read-only admission
  profile.

## M3.1 · Evidence-backed tile identification

fn64 identifies native textures by `K = SHA-256("fn64.texture.v1\0" || width_be || height_be || rgba8)[..16]`
(32 lowercase hex digits via `TextureHash::from_decoded`). Foreign identifiers
from RT64 or Rice packs are never guessed from replacement pixels, dimensions,
filenames, or pack-authored `foreign -> K` lookup tables.

### Session-local tile observation multimap

Implemented in
`crates/fn64-render-wgpu/src/texture_pack/observations.rs` and
`crates/fn64-render-wgpu/src/texture_pack/rt64_v5.rs`, wired into
`crates/fn64-render-wgpu/src/targets/triangle_pipeline/hd_textures.rs` and
`crates/fn64-render-wgpu/src/production/presentation_geometry.rs`:

- Opt-in alongside texture dumping; performs zero hot-path filesystem reads
  and never reads back rendered HD pixels.
- Captures `(D, algorithm, version, foreign_id) -> set of (K, full_source_digest, width, height)`
  and `(D, K) -> set of ObservedOriginalTile` from the exact original TMEM
  binding before any HD override substitution, including cache hits when
  observation is enabled mid-session.
- Bounded to **16,384 unique observed tiles** and **8 MiB metadata**,
  deduplicated by complete input. Overflow (count or metadata budget) or an
  explicitly dropped observation invalidates automatic foreign-hash matching
  for that scan until reset or reconfigured.
- **Admitted MIT RT64 v5 tile hashes** cover direct RGBA16, IA4/8/16
  and I4/8, split-bank RGBA32, and CI4/8 with RGBA16 or IA16 TLUT.
  Indexed IA/I aliases retain their format byte. The pinned RT64
  `src/shared/rt64_other_mode.h` and `src/hle/rt64_state.cpp` pass the
  masked high-word TLUT bits, so fn64 shifts the decoded mode left by 14
  once for the little-endian trailer.
- The pinned `TMEMHasher::hash` uses physical TMEM order. A wider stride
  skips padding and selects the odd row's partial word in physical order.
  Equal or overlapping rows form a single span. Spans may wrap within a
  bank. RGBA32 hashes the low bank before the high bank. Indexed layouts
  append all eight bytes of each used palette entry in ascending index order.
  Every byte consumed by the hash must be valid, including palette replicas.
- The original binding must agree with both the initial RT64 extent and
  fn64's decoded dimensions. Presentation width changes, unresolved extents
  and the separate `requiresRawTMEM` upload path in the pinned
  `src/hle/rt64_rdp_tmem.cpp` preclude automatic association. A successful
  native decode still records its key. Odd-width 4-bit rows can share a
  foreign ID because v5 rounds down with a one-byte minimum. The multimap
  preserves all candidates.

### Live texture workshop

The [workshop flags](CLI-RECOMP.md#edit-hd-textures-during-play) use the
same original bindings and admitted v5 layouts as the multimap. The
presentation-only hooks are `TexturePackControl::set_rt64_dump_dir` and
`TexturePackControl::configure_watched`. Neither runs by default.

The async dumper writes RGBA8 originals as `<16 lowercase hex digits>.png`.
Use a dedicated directory per session. The worker replaces its session
report atomically, refuses parent traversal and symlink components (except
OS-managed macOS `/tmp`, `/var`, and `/etc` root prefixes when a descendant
path is given), and publishes PNGs without overwriting existing files. If
pixels differ from an existing file, the row is ambiguous. The export is
bounded to 4,096 associations and 256 MiB of new PNGs. Queue pressure can
skip a tile until it is drawn again. The observation store still records it
synchronously.

`rt64-associations.json` has an `associations` array. Each row records
`rt64_v5`, native key `fn64`, numeric tile `format`, `bit_depth` in bits
per texel, decoded `width` and `height`, `tlut_hash`, `ambiguous` and
`unresolved`. The optional TLUT digest is XXH3-64 over the exact used
eight-byte palette entries in v5 order. It is an fn64 diagnostic.
A refused binding has a null v5 ID and no foreign PNG. Repeated bindings
with the same ID, format and dimensions share a row. Multiple originals
for one ID leave the first PNG intact and mark the association ambiguous
and unresolved. Missing evidence, invalidated observations and failed
writes also leave the row unresolved. Never infer a replacement from an
unresolved row. The report is for authoring and grants no import authority.

`TexturePackWatcher::poll` checks modification times and sizes on a worker
every 500 ms. Save changes with a fresh timestamp if the size is unchanged.
It stages local native-key files using F1 precedence, strictly decodes PNGs,
builds mipmaps and retains immutable decoded images across frames. The
watched folder allows 4,096 texture candidates and 512 MiB of decoded
images including mipmaps. Existing per-file limits apply. The worker
checks the directory again before committing against the starting generation.
Partial writes, invalid images and temporarily missing keys preserve the
previous generation. Correct the file and save again to retry. Use explicit
reload to remove a key. Switching folders ends the launch-folder watch.

### Parsers and zero-guess join

Implemented in `crates/fn64-shell/src/game/window/textures/import/`:

- **`rt64.rs`:** strict duplicate-key-rejecting JSON parser (`<= 2 MiB`,
  depth `<= 16`, `<= 16,384` rows) accepting `configurationVersion: 3`,
  `hashVersion: 5`, and `autoPath: "rice" | "rt64"`. Explicit paths normalize
  benign relative Windows `\` separators to `/` before M3 relative-path
  confinement (allowing `#`, rejecting absolute/UNC paths, colons, traversal,
  NUL bytes, trailing dots/spaces, symlinks, and unsupported formats), probe
  `<path>.png` then `<path>.ktx2` for extensionless stems, and reject
  `.dds`/`.rtz`/`.htc`/`.hts`/`.htp` and DDS precedence conflicts explicitly.
  Operation hints are reported as ignored; non-`"none"` shift semantics (such
  as `"half"`) reject conversion of affected rows as unsupported.
- **`rice.rs`:** narrow suffix grammar
  `<label>#<8hex>#<fmt>#<siz>[#<8hex>]_all.png` (and database form without
  label or suffix). Label is never a game selector. Separate alpha planes and
  CI-by-RGBA suffixes are rejected as unsupported. No standalone Rice hash is
  computed in v1; Rice assets join only through a unique RT64+Rice database row
  whose RT64 v5 key is proven for `D`, or via an independently verified local
  observation.
- **Manual dump pairing:** user selects an original fn64 dump PNG and an
  explicit replacement PNG. The importer recomputes `K` and full source digest
  from the dump pixels, requires an exact match against `D`'s observed
  originals (refusing unobserved or forged dumps), binds both exact file
  SHA-256 digests, and labels the row **manual** without reusing it
  automatically.
- **Strict join outcomes:** every input row receives a stable classification:
  `proven`, `manual`, `unmatched`, `ambiguous`, `unsupported`, `invalid`, or
  `unsafe`. Byte-identical duplicates with identical validated mappings
  coalesce with an explicit count; conflicting replacements targeting the same
  `K`, multiple observed originals, truncated-key collisions, or conflicting
  RT64/Rice observations are marked **ambiguous** (never last-wins).

## M3.2 · Bounded `.nrm` inspector and atomic F1 import

### Bounded single-disk ZIP member reader

Implemented in `crates/fn64-rom-intake/src/archive/inspection.rs` (separate
from the single-ROM extractor in `crates/fn64-rom-intake/src/archive.rs`):

- Ordinary single-disk ZIP only (Stored=0 and raw Deflate=8).
- Hard caps: 128 MiB container, 2 MiB central directory, 2,048 records, 64 MiB
  per member, 256 MiB total expanded, expansion ratio `<= 100:1` per member and
  total (zero compressed bytes allowed only for empty output).
- Exact EOCD ending, contiguous central directory, exact local/central header
  parity, strictly disjoint and gap-free member extents partitioning `[0, cd_offset)`,
  streamed `cap + 1` sentinels, exact deflate input consumption, and full
  CRC-32 verification before exposing bytes.
- Accepts UTF-8 text comments within the declared record lengths. The EOCD
  must be unique and end exactly at EOF including its comment. Each header
  independently validates extended timestamps (`0x5455`), Info-ZIP Unix
  UID/GID (`0x7875`) and NTFS time records (`0x000a`). Local and central
  timestamps may differ in length. Metadata never changes a path, file type
  or data size.
- Rejects encryption, data descriptors, ZIP64, multidisk, unknown, duplicate
  or malformed extra fields, symlinks, non-regular entries, path escapes, duplicate or
  case-colliding names, nested archives (by extension and decompressed magic),
  and hidden/unindexed payloads. Performs zero disk extraction and spawns zero
  external programs.

### Read-only `.nrm` inspection

Implemented in `crates/fn64-shell/src/game/window/textures/import/nrm.rs`:

- User-selected `.nrm` files (via drawer button or drop) route through M3
  inspection before F1's generic archive rejection.
- Requires exactly one root `mod.json` (`<= 256 KiB`, depth `<= 16`, `<= 4,096`
  nodes, strings `<= 4 KiB`, duplicate keys rejected) with scalar identity
  (`id` XOR `mod_id`, `game_id`, `version`), optional `display_name`,
  `description`, `authors`, and `dependencies`. Unknown fields are reported and
  never granted; missing/invalid identity or unresolved dependencies yield
  metadata-only status. Never installs by `game_id`.
- Allowlist: `mod.json`, optional root `thumb.png` (strict PNG metadata only),
  optional root `rt64.json`, and validated PNG assets (rejecting trailing bytes
  after `IEND`). Binaries, ELF/MIPS code, symbol/relocation tables, native
  libraries, WASM, scripts, patches, unsupported texture containers, and
  unrecognized entries classify the **entire** archive as **inspection-only**
  with zero importable entries.

Open **F1 → Mods & Textures** to enable a pack or choose a folder.
Expand **Advanced** for conversion, inspection, dump pairing, import approval,
and diagnostic details. The docked **Visuals & Mods** tab uses the same controls.

### Pinned preview, canonical tree, and generation-checked atomic swap

Implemented in `crates/fn64-shell/src/game/window/textures/import/proof.rs`,
`crates/fn64-shell/src/game/window/textures.rs`, and
`crates/fn64-ui/src/couch/drawer.rs`:

- Preview is strictly read-only (capped at 4,096 files, 256 MiB input, 512 MiB
  aggregate expanded RGBA8 pixel bytes including mipmaps, 128 displayed UI rows
  with exact totals and pagination) and pins `D`, starting F1 generation,
  observation revision, job ID, selected rows, and every source SHA-256 digest.
- On explicit Confirm (proven/manual rows only; subset exclusion requires
  explicit user approval; unsafe/malformed rows block the transaction; pinned
  sessions refuse hot replacement):
  1. Re-reads and verifies every pinned digest and session pin (`D`, starting
     generation, observation revision).
  2. Decodes and re-encodes fresh RGBA8 PNGs strictly as `<K>.png`.
  3. Computes canonical `fn64.pack.tree.v1` SHA-256 over sorted
     `(filename, length, file_sha)` and publishes atomically without clobber to
     `<textures-root>/<D>/imports/<tree-hash>/` (verifying existing trees
     before reuse; keeping reports outside the pack directory).
  4. Restages from final paths via `PresentationGeometryControl::stage_texture_pack_dir`
     (`allow_missing = false`), verifying that every staged file's SHA-256
     matches the expected exported tree entry digest, and pinning that digest
     for lazy override reads (`TexturePackError::OverrideDigestMismatch`).
  5. Commits on the UI owner thread inside `TextureFolder::poll` via
     `PresentationGeometryControl::commit_staged_texture_pack_if_generation`
     under `TexturePackControl`'s commit lock, bumping generation and
     invalidating presentation rasters only on success while leaving prior
     generation, folder, and active diagnostics intact on failure or late
     cancellation.

## Direct community HD texture pack loading (native fn64 & MIT RT64 `.rtz` / `.zip` / `.dds`)

In addition to M3 evidence-backed offline conversion into canonical `<K>.png`
trees, `fn64-render-wgpu::texture_pack` (`rice.rs`, `dds_codec.rs`,
`zip_pack.rs`, `zstd_decode.rs`, `community.rs`) supports direct, strictly
`Presentation`-only runtime loading of native `fn64` packs (`.ktx2`/`.png`)
and MIT-clean-room **RT64 `.rtz` / `.zip` / `rt64.json` packs** dropped onto
`fn64` or selected via **Add Pack...** / **Choose Folder...** in the Couch
drawer:

- **RT64 `.rtz` / `.zip` / `rt64.json` packs (Stored, Deflate, and Zstd method 93):**
  - Reads `.rtz` / `.zip` Central Directories lazily without unpacking multi-GB
    packs into memory; decompresses Stored (0), raw Deflate (8), and
    Zstandard (93, via fn64's clean-room RFC 8878 streaming decoder in
    `zstd_decode.rs`) off the render thread on `"fn64-texture-loader"`.
  - Walks nested subdirectories cleanly (depth `<= 16`, up to `65,536` files),
    rejects symlink escapes and zip-slip traversal (`..`, leading `/`/`\`,
    Windows drive prefixes, NUL/control bytes), and enforces `64 MiB`
    per-entry, `4 GiB` total archive, and `4096x4096` dimension caps.
  - Honors `rt64.json` `autoPath` (`"rice"` and `"rt64"`): empty `"path": ""`
    rows join `hashes.rice` to Rice-named files (`.dds`/`.png`, including
    merging paired `_rgb` + `_a` files into RGBA8 off the render thread) and
    index them under their verified MIT RT64 v5 `hashes.rt64` key; explicit
    `.png` or extensionless paths automatically probe shipped `.dds`, `.ktx2`,
    and `.png` assets.
  - Pure-Rust clean-room DDS decoder (`dds_codec.rs`, Microsoft DDS spec +
    Khronos DFS v1.3) supports uncompressed `RGBA8`/`BGRA8`/`RGBX8`/`BGRX8`/
    `RGB24`/`BGR24` and block-compressed **BC1/DXT1**, **BC2/DXT3**,
    **BC3/DXT5**, and **BC7** (modes `0..=7`, all 64 2-subset and 3-subset
    partitions), failing cleanly with typed `TexturePackError::DdsCodec` on
    unsupported DXGI formats.
- **Clean-room boundary on standalone Rice packs:**
  - `fn64` does **not** ship the GPL Rice runtime texture hasher. Rice
    filename parsing is used strictly to resolve Rice-named assets inside
    MIT RT64 `rt64.json` (`autoPath: "rice"`) packs into verified RT64 v5 keys.
    Standalone Rice folders or `.zip` archives without `rt64.json` index zero
    overrides and are refused cleanly without disturbing the active pack.
- **Per-game persistence & live toggle:**
  - Active custom packs register per ROM in `<textures-root>/pack-registry.json`
    and reload automatically on next launch; toggling **Enable overrides** off
    restores exact native 1x textures immediately with zero guest RDRAM writes
    and zero `SimulationStateDigest` perturbation.

## Nonclaims

- A single runtime observation proves only the local observed association for
  active ROM `D` and never claims corpus coverage.
- A valid ZIP can still be inspection-only under M3 `.nrm` inspection. Only
  observed, uniquely proven rows in eligible `.nrm` packs can be converted
  automatically into canonical `<K>.png` trees. Raw-TMEM and unresolved
  geometry require separate evidence or manual pairing.
- Standalone GPL Rice runtime hashing, `.htc`/`.hts`/`.htp` cache containers,
  unsupported DDS DXGI formats (such as BC4/BC5/BC6H), half-texel RT64 shift
  compensation, and `.nrm` code/patch activation remain outside scope.
