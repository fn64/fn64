# fn64 Save Format (`fn64-save-format`)

This document specifies the standalone, versioned save-state and in-game media format implemented by `crates/fn64-save-format`.

## Design & Crate Boundary

`crates/fn64-save-format` is a **strict leaf crate**:

- It depends on **no** other `fn64-*` crate (`cargo tree -p fn64-save-format` contains zero workspace crates).
- It contains **zero** live runtime structs. Every type that reaches disk lives inside `crates/fn64-save-format` with an explicit versioned wire layout.
- It uses only existing workspace dependencies (`crc32fast`, `flate2`, `serde`, `serde_json`, `sha2`, `thiserror`) with zero `unsafe` code.
- `fn64-session` depends on the leaf crate and re-exports its machine types, migration and timing rules. With `runtime-rom`, `fn64-shell` depends on the same crate for the manifest, container and legacy reader, and supplies the `StateArchive` implementation to the session.

## Desktop capture and restore

The manual slots, offline auto-save and undo/redo entries use `.fn64save`. The private, build-specific boot cache and diagnostic checkpoints have a separate decoder. A file with a newer container or machine version is refused before replacement. Opening it never changes its bytes. Manual and auto-save writers also preserve unreadable archives because they may contain recoverable media or an unrecognized version. Move a damaged archive out of its slot before reusing that slot.

The emulation thread polls `CaptureWait` at the ordinary frame pump's parks. The first clean park through field 300 is eligible, with a 10-second wall-time limit. A timed-out request returns `CaptureTimeout` without advancing, settling or reinstalling any guest owner. Gameplay may continue normally while the request waits. In particular, initial formatting of a blank save chip may delay the first capture.

When a save and a request to leave arrive together, the emulation thread continues its field pump until that same capture succeeds or expires. It then drains the writer before the final cartridge and Controller Pak flush. Shutdown and window disconnection use the same capture deadline. A failed capture posts a notice, records the error in the runtime log and leaves the previous file intact.

The ABI reuses the save-moment census predicates in `crates/fn64-abi/src/save_moment_census.rs`. The last VI must have completed presentation on this timeline, with no subsequent guest dispatch. Clocks and the CPU must be settled, SP halted, DP publications retired, PI and SI idle, chip writes complete, and the renderer free of outstanding work and unresolved targets. Only consistent AI and VI events may remain. An installed extension needs its checkpoint at that same park. The exclusions and field mapping are recorded in `crates/fn64-save-format/disposition.toml`.

The renderer reads back against a private RDRAM copy. The session projection in `crates/fn64-session/src/save_states/projection.rs` converts the current build's in-memory owner transfer to named F26 fields and separate media. The inverse builds a detached replacement before ABI validation and installation. A slot publishes the whole verified archive by staging and atomic rename. Load, undo and redo first publish a safety capture and back up changed player files. The runtime installs mounted media with the console. The desktop verifies its cartridge and port-one Pak files separately after install and retains recovery history if persistence fails.

## Container Format 1 (`.fn64save`)

A `.fn64save` file is a restricted pure-Rust ZIP32 archive (`CONTAINER_FORMAT = 1`) parsed and written by `crates/fn64-save-format/src/container.rs`.

### Allowed Members and Canonical Order

| Order | Member | Compression | Required | Purpose |
| --- | --- | --- | --- | --- |
| 1 | `mimetype` | Stored (`0`) | Yes | Fixed ASCII `application/vnd.fn64.save`, uncompressed and first |
| 2 | `manifest.json` | Deflate (`8`) | Yes | Container metadata, game digest, media list, `machine` / `session` / `optional` descriptors with sizes and SHA-256 digests |
| 3 | `media/cart.{eep,sra,fla}`, `media/pak1.mpk`..`media/pak4.mpk` | Deflate (`8`) | As present | Raw in-game saves in deterministic device order, outside `machine.bin` |
| 4 | `extension.bin` | Stored (`0`) | If named in `session` | Fixed 340-byte extension checkpoint |
| 5 | `card.json` | Deflate (`8`) | No | Optional user metadata (`title`, `note`, `saved_at_ms`, `play_time_s`), capped at 64 KiB; over-long text is refused, never silently truncated |
| 6 | `picture.rgba` | Deflate (`8`) | No | Optional 160x120 raw RGBA8 thumbnail (exactly 76,800 bytes) — no image parser on untrusted input |
| 7 | `machine.bin` | Deflate (`8`) | State archives only | Versioned machine payload (`FN64MACH`) |

### Archive Constraints & Damage Policy

- **Strict ZIP subset:** only Stored (`0`) and Deflate (`8`); no ZIP64, encryption, data descriptors, multi-disk spans, symlinks, path traversal, duplicate names, gaps/overlaps, archive comments, or trailing bytes. Local file headers and central directory headers must agree.
- **Strict JSON:** `manifest.json` and `card.json` enforce byte caps, maximum nesting depth (`16`), and unique object keys (including Unicode escape normalization) before deserialization (`crates/fn64-save-format/src/manifest.rs`).
- **Read-only refusal:** files are inspected read-only. A newer `container` or `machine.format` returns a typed `NewerVersion` error while leaving the file byte-identical. For a newer `machine.format` in container 1, verified `media/*`, `card.json`, and `picture.rgba` remain accessible.
- **Media recovery on damage:** in-game saves live outside `machine.bin`, listed by container 1 alone. Even if `machine.bin` is corrupt or truncated mid-tail (destroying the EOCD/central directory), intact media members uniquely bounded in the archive prefix and individually verified against a readable container-1 `manifest.json` are still recovered.
- **Optional member isolation:** corrupt `card.json` or `picture.rgba` yields a per-member `OptionalOutcome::Damaged` placeholder without blocking `machine.bin` state loading or media recovery.
- **Stream-preserving card edits:** `rewrite_card_preserving_streams` updates `card.json`, increments `manifest.revision`, preserves unknown forward-compatibility keys in `manifest.json`, and copies `machine.bin`, `media/*`, `extension.bin`, and `picture.rgba` compressed byte streams verbatim.
- **Allowlisted export:** `sanitized_export` rebuilds an archive strictly from an allowlist (stripping unknown fields, recording no usernames, host paths, machine names, or build commits). State exports refuse partial media subsets so machine state and media cannot become inconsistent; media-only exports may select specific media.

## Machine Payload Format 26 (`F26`)

`machine.bin` starts with the 8-byte ASCII magic `FN64MACH` followed by `u32` little-endian `format_version` (`26`), then 11 fixed-order sections defined in `crates/fn64-save-format/src/v26.rs`:

1. `timing` — recorded CPU clock name, RDP retirement policy name, `predecessor`, and instruction/data cache tag arrays (`512` lines each)
2. `cpu` — `pc`, `wide_pc`, VR4300 GPRs, `hi`/`lo`, `physical_fgrs`, `fcsr`, `ll_bit`, COP0 registers, and 32 TLB entries
3. `clocks` — `sim_time`, `cp0_count`, `cp0_count_phase`, `cp0_compare`, and `cp0_timer_pending`
4. `rcp` — MI, VI, AI (including `current_ai`/`queued_ai` and `PendingAi.paused_remaining`), PI (registers, transfer buffer, bus latch, status), RI, SI (registers, PIF RAM, `si_word_addr`/`si_word_data`), `DiagnosticRegisters`, SP registers/DMEM/IMEM/`SpDmaReadback`/`sp_semaphore`, and DPC registers
5. `rsp` — `RspInterpreter` (`Reset`, `Exact`, or `HleCompatibility`)
6. `rdp` — `work_drawing`, `renderer_present`, and optional `RdpRendererState` (image targets up to the 16 MiB RDP bus layout, scissor, tiles, TMEM, combiner/color/depth registers)
7. `cart` — cartridge save chip kind and volatile `FlashRegisters` (raw persistent bytes sit in `media/cart.*`)
8. `ports` — four accessories (`state`, `link`, `unlocked`, `motor_on`) and optional Pak metadata (`bank_count`, `active_bank`). The `Removed { insert, since }` and `Identified { motor_ready }` links carry swap progress. Raw Pak bytes sit in `media/pak{1..4}.mpk`.
9. `rdram` — fixed 8 MiB RDRAM (`FixedBytes<8_388_608>`)
10. `hidden` — `memory_present` and optional `HiddenRdpMemory` (`layout_bytes` up to 8 MiB and sparse 4,096-slot coverage pages)
11. `residual` — explicit F26 residual compatibility fields (scheduler `events`, `vi_manager`, `controller_manager`, `rsp_boot_images`, `loaded_rsp_task`, `rsp_task_lineages`, `rsp_overlay_registers`, `renderer_residual` with `depth_surfaces`, etc.) tracked in `crates/fn64-save-format/disposition.toml`

Every wire field uses fixed-width little-endian encoding via `crates/fn64-save-format/src/codec.rs` with explicit length bounds, tag enumerations, range checks, and the 32 MiB encoded payload cap enforced by `v26::Machine::validate`.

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

## Synthetic & Historical Fixtures

All checked-in fixtures under `crates/fn64-save-format/fixtures/` contain **zero commercial ROM bytes, titles, or hashes**:

- F26 `.fn64save` fixtures (`v26_state_basic`, `v26_state_rich`, `v26_media_only`, `v26_older_clock`, `v99_future_machine`) and the unfinished-EEPROM edge-case fixture (`v25_unfinished_eeprom.fn64state`) are generated deterministically by `crates/fn64-save-format/examples/generate_fixtures.rs`.
- The four historical legacy fixtures (`v1_fn64stat.fn64state`, `v1_fn64sta2.fn64state`, `v2_fn64sta2.fn64state`, `v25_fn64sta2.fn64state`) were emitted by the real writers at commits `ef8d212c8`, `926b1ecf3`, `a589d3876`, and `ea58d5163` running `fn64-session`'s own synthetic kernel with patterned synthetic cartridge saves and Controller Paks.
- Every fixture is indexed with its SHA-256 digest, declared non-zero RDRAM regions, and expected recovered media hashes in `crates/fn64-save-format/fixtures/fixtures_manifest.toml`.

The separate desktop replay fixture `crates/fn64-shell/src/save_states/session/tests/synthetic_v26.fn64save` captures the shell test's synthetic counter loop after its first NTSC field, with patterned EEPROM and a single Pak. The replay test checks all stored owner bytes on install. It runs 120 VI fields with the CPU parked, then compares two 120-field executions driven by guest CPU steps. The timeout control runs the same 300 fields with and without polling, dispatching the CPU after each field to invalidate that capture opportunity.

## Removable Legacy Dev-Save Recovery

Select **Recover** on a damaged or development slot to copy verified in-game saves to a new `slot-N.recovered.fn64save`. For a standalone file, including one with a newer machine in a known container, run `fn64 recover-save <path>`. The command creates a sibling with the extension `.recovered.fn64save`. Neither route replaces an existing recovery or changes the source. The output holds media only. Unknown containers cannot be recovered. A damaged or truncated `machine.bin` leaves independently verified media available.

`crates/fn64-save-format/src/legacy.rs` is an isolated, removable module that reads pre-release `.fn64state` files (`fn64stat` and `fn64sta2`, formats `1`, `2`, and `25`) read-only, far enough to extract cartridge saves (`EEPROM`/`SRAM`/`Flash`) and Controller Pak banks (ports 1..=4) into a fresh media-only `.fn64save` archive:

- Legacy machine state is never loaded or converted; source files are never modified.
- Formats `3..=24` are refused cleanly without modifying the file.
- An unfinished EEPROM write recorded in the legacy file is reported via `CartridgeRecovery::UnfinishedEepromWrite` and never silently applied.
