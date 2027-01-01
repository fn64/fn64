# fn64 Save Format (`fn64-save-format`)

This document specifies the standalone, versioned save-state and in-game media format implemented by `crates/fn64-save-format`.

## Design & Crate Boundary

`crates/fn64-save-format` is a **strict leaf crate**:

- It depends on **no** other `fn64-*` crate (`cargo tree -p fn64-save-format` contains zero workspace crates).
- It contains **zero** live runtime structs. Every type that reaches disk lives inside `crates/fn64-save-format` with an explicit versioned wire layout.
- It uses only existing workspace dependencies (`crc32fast`, `flate2`, `serde`, `serde_json`, `sha2`, `thiserror`) with zero `unsafe` code.
- Live runtime capture and restore adapters (`fn64-abi`, `fn64-runtime`, `fn64-render-wgpu`, `fn64-session`, `fn64-shell`, `fn64-ui`) plug into this crate in a separate integration stage, keeping on-disk compatibility decoupled from emulator internals.

## Container Format 1 (`.fn64save`)

A `.fn64save` file is a restricted pure-Rust ZIP32 archive (`CONTAINER_FORMAT = 1`) parsed and written by `crates/fn64-save-format/src/container.rs`.

### Allowed Members and Canonical Order

| Order | Member | Compression | Required | Purpose |
| --- | --- | --- | --- | --- |
| 1 | `mimetype` | Stored (`0`) | Yes | Fixed ASCII `application/x-fn64-save;v=1`, uncompressed and first |
| 2 | `manifest.json` | Deflate (`8`) | Yes | Container metadata, game digest, media list, `machine` / `session` / `optional` descriptors with sizes and SHA-256 digests |
| 3 | `media/cart.{eep,sra,fla}`, `media/pak1.mpk`..`media/pak4.mpk` | Deflate (`8`) | As present | Raw in-game saves in deterministic device order, outside `machine.bin` |
| 4 | `extension.bin` | Deflate (`8`) | If named in `session` | Fixed 340-byte extension checkpoint |
| 5 | `card.json` | Deflate (`8`) | No | Optional user metadata (`title`, `note`, `saved_at_ms`, `play_time_s`), capped at 64 KiB; over-long text is refused, never silently truncated |
| 6 | `picture.rgba` | Deflate (`8`) | No | Optional 160x120 raw RGBA8 thumbnail (exactly 76,800 bytes) — no image parser on untrusted input |
| 7 | `machine.bin` | Deflate (`8`) | State archives only | Versioned machine payload (`FN64MACH`) |

### Archive Constraints & Damage Policy

- **Strict ZIP subset:** only Stored (`0`) and Deflate (`8`); no ZIP64, encryption, data descriptors, multi-disk spans, symlinks, path traversal, duplicate names, gaps/overlaps, archive comments, or trailing bytes. Local file headers and central directory headers must agree.
- **Strict JSON:** `manifest.json` and `card.json` enforce byte caps, maximum nesting depth (`16`), and unique object keys (including Unicode escape normalization) before deserialization (`crates/fn64-save-format/src/manifest.rs`).
- **Read-only refusal:** files are inspected read-only. A newer `container` or `machine.format` returns a typed `NewerVersion` error while leaving the file byte-identical. For a newer `machine.format` in container 1, verified `media/*`, `card.json`, and `picture.rgba` remain accessible.
- **Media recovery on damage:** in-game saves live outside `machine.bin`, listed by container 1 alone. Even if `machine.bin` is corrupt or truncated mid-tail (destroying the EOCD/central directory), intact media members uniquely bounded in the archive prefix and individually verified against a readable container-1 `manifest.json` are still recovered.
- **Optional member isolation:** corrupt `card.json` or `picture.rgba` yields a per-member `OptionalOutcome::Damaged` placeholder without blocking `machine.bin` state loading or media recovery.
- **Stream-preserving card edits:** `rewrite_card_preserving_streams` updates `card.json` and increments `manifest.revision` while copying `machine.bin`, `media/*`, `extension.bin`, and `picture.rgba` compressed byte streams verbatim.
- **Allowlisted export:** `sanitized_export` rebuilds an archive strictly from an allowlist (stripping unknown fields, recording no usernames, host paths, machine names, or build commits). State exports refuse partial media subsets so machine state and media cannot become inconsistent; media-only exports may select specific media.

## Machine Payload Format 26 (`F26`)

`machine.bin` starts with the 8-byte ASCII magic `FN64MACH` followed by `u32` little-endian `format_version` (`26`), then 11 fixed-order sections defined in `crates/fn64-save-format/src/v26.rs`:

1. `timing` — recorded CPU clock name and RDP retirement policy name
2. `cpu` — VR4300 GPRs, HI/LO, PC, LLbit, COP0/TLB, FPU registers, `PendingException`, `PendingFpuException`, `BranchDelay`, `GuestExit`, cache tags, and `predecessor`
3. `clocks` — master cycle count, scheduled device event queue, and VI frame/field counters
4. `rcp` — MI, VI, AI (including `PendingAi.paused_remaining`), PI (registers, transfer buffer, bus latch, `PendingPi`), RI, SI (registers, PIF RAM, `si_word_addr`/`si_word_data`, `PendingSi`), diagnostic registers, and `PendingDma`
5. `rsp` — DMEM, IMEM, SP registers, `SpDmaReadback`, scalar/vector interpreter state, and HLE task state
6. `rdp` — DPC/DPS registers, `RdpWork` (`drawing`), full-sync state, and raster/TMem/RDP command state
7. `cart` — cartridge save chip kind and volatile write/command latches (raw persistent bytes sit in `media/cart.*`)
8. `ports` — four controller port accessories, swap progress, and transfer-pak/rumble latches (raw Controller Pak bytes sit in `media/pak{1..4}.mpk`)
9. `rdram` — RDRAM size and bytes (4 MiB or 8 MiB)
10. `hidden` — hidden-bit coverage buffer and depth surface metadata
11. `residual` — explicit F26 residual compatibility fields tracked in `crates/fn64-save-format/disposition.toml`

Every wire field uses fixed-width little-endian encoding via `crates/fn64-save-format/src/codec.rs` with explicit length bounds, tag enumerations, and range checks (`v26::Machine::validate`).

### Timing Compatibility Decoupling

`crates/fn64-save-format/src/timing.rs` decouples saved timing metadata from future timing improvements:

- Exact match on CPU clock name and RDP retirement policy name -> exact load (preserves `predecessor` and cache tags).
- Different released clock or policy on a default-policy live session -> adapts to current timing, preserving CPU, memory, devices, and cache tags while resetting `predecessor` to `None`.
- A live session running a non-default developer timing switch still refuses a mismatched save.
- Every name in `RELEASED_CLOCK_NAMES` and `RELEASED_RDP_POLICY_NAMES` must retain an explicit rule in `KNOWN_CLOCK_RULES` / `KNOWN_RDP_POLICY_RULES`.

## Migration, Schema Lock & Gate

- **Step-by-step migrator (`crates/fn64-save-format/src/migrate.rs`):** every format decodes at its own version, validates, upgrades one step at a time (`upgrade_N_to_N1`), and validates after each step. Upgrade functions are pure and forbid `Default::default()` and `..` field elision so every added, removed, or meaning-changed field is handled explicitly.
- **Schema lock (`crates/fn64-save-format/schema/26.txt`):** generated directly from the wire codec (`v26::schema_text()`). `crates/fn64-save-format/tests/save_format.rs` verifies the generated schema matches the committed file byte-for-byte and proves that adding a field, reordering a field, changing an enum tag, or changing a range annotation fails the schema gate.
- **v25 Disposition Audit (`crates/fn64-save-format/disposition.toml`):** maps every path from `crates/fn64-save-format/schema/v25_baseline_shape.txt` exactly once to either a keep/residual F26 field or an exclusion naming its capture-cut predicate term.
- **CI & Local Gate (`scripts/check-save-format.py`):** wired into `.github/workflows/ci.yml` (`# local-gate: light`). Verifies append-only `RELEASED_FORMATS`, frozen released schemas/fixtures against `origin/main`, presence of current schema/fixtures/upgrade steps, absence of `Default::default()` and `..` in `migrate.rs` upgrade functions, and completeness of timing rules. Run `python3 scripts/check-save-format.py --self-test` to verify all failure modes.

## Synthetic Fixtures

All checked-in fixtures under `crates/fn64-save-format/fixtures/` are **100% synthetic** and contain zero commercial ROM bytes, titles, or hashes. They are generated deterministically by `crates/fn64-save-format/examples/generate_fixtures.rs` and indexed with SHA-256 digests and declared non-zero RDRAM regions in `crates/fn64-save-format/fixtures/fixtures_manifest.toml`.

## Removable Legacy Dev-Save Recovery

`crates/fn64-save-format/src/legacy.rs` is an isolated, removable module that reads pre-release `.fn64state` files (`fn64stat` and `fn64sta2`, formats `1`, `2`, and `25`) read-only, far enough to extract cartridge saves (`EEPROM`/`SRAM`/`Flash`) and Controller Pak banks (ports 1..=4) into a fresh media-only `.fn64save` archive:

- Legacy machine state is never loaded or converted; source files are never modified.
- Formats `3..=24` are refused cleanly without modifying the file.
- An unfinished EEPROM write recorded in the legacy file is reported via `CartridgeRecovery::UnfinishedEepromWrite` and never silently applied.
