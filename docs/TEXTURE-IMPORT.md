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
- **Admitted MIT RT64 v5 subset:** unwrapped `RGBA16` (`G_IM_FMT_RGBA`,
  `G_IM_SIZ_16b`), no TLUT (`lut_mode == Disabled`), contiguous full rows with
  exact original stride (`line_words * 8 == width * 2`), exact original
  unclamped `TileBindingParams` (refuses tiles modified by presentation
  row-stride clamping), and all hashed TMEM bytes valid. Every other tile
  returns a typed `Rt64V5Rejection`.

### Parsers and zero-guess join

Implemented in `crates/fn64-shell/src/game/window/textures/import/`:

- **`rt64.rs`:** strict duplicate-key-rejecting JSON parser (`<= 2 MiB`,
  depth `<= 16`, `<= 16,384` rows) accepting `configurationVersion: 3`,
  `hashVersion: 5`, and `autoPath: "rice" | "rt64"`. Explicit paths use M3
  relative-path confinement (allowing `#`, rejecting backslashes, traversal,
  symlinks, and non-PNG assets) and reject `.dds`/`.rtz`/`.htc`/`.hts`/`.htp`
  and DDS precedence conflicts explicitly. Operation hints are reported as
  ignored; non-`"none"` shift semantics (such as `"half"`) reject conversion of
  affected rows as unsupported.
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
- Rejects encryption, data descriptors, ZIP64, multidisk, extra fields,
  comments, symlinks, non-regular entries, path escapes, duplicate or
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

## Nonclaims

- A single runtime observation proves only the local observed association for
  active ROM `D` and never claims corpus coverage.
- Only unwrapped, contiguous, non-TLUT `RGBA16` tiles are admitted by the
  automatic RT64 v5 producer in v1; CI4/CI8/RGBA32/wrapped/padded tiles require
  explicit manual dump pairing or future admitted extensions.
- Standalone Rice hash computation, DDS/RTZ/HTC/HTS/HTP decoding, half-texel
  RT64 shift compensation, and `.nrm` code/patch activation are deliberately
  outside M3.
