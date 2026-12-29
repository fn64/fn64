# Clean-room protocol — exceptions, observations, and provenance

Status: live operating contract referenced from [`AGENTS.md`](../AGENTS.md).

fn64 is a clean-room reimplementation. Reading GPL runtime implementation code
(ultramodern/librecomp internals, or any GPL runtime) is disallowed — not for
"inspiration," not to "check one thing." If a behavior is only knowable from
that code, run a black-box differential experiment against the reference
runtime (trace it, don't read it). Every design claim states which allowed
source it came from.

## Allowed sources and verified licenses

- Our own design docs and behavioral specs in `docs/` (they cite their
  provenance — keep it that way).
- The public libultra manuals (cite section names).
- The MIT recompiler source ([fn64/n64recomp](https://github.com/fn64/n64recomp))
  and the C it generates — that's the ABI we serve.
- Public hardware documentation.
- Permissively-licensed N64 references, licenses verified from their LICENSE
  files 2026-07-18 (`docs/DISCOVER-PLAN.md` "Research intake" records the
  verification):
  - ares (ISC)
  - paraLLEl-RDP (MIT — its Angrylion reference lineage is unlicensed and stays
    excluded)
  - n64-systemtest (MIT) and its official successor,
    [thelemmy/nemu64-test](https://github.com/thelemmy/nemu64-test) (MIT, its
    LICENSE and package metadata read 2026-12-24 at commit
    `747bf57cd015a78e08d7e28f6f01dc7808f1fa56`; the old repository is marked
    deprecated in its favour). The built test ROM is downloaded by
    `tools/ares/fetch-systemtest.sh`, stays in a private directory and never
    enters git.
  - libdragon (Unlicense)
  - Same precedent as reading MIT RT64.
  - MAME remains excluded (GPL-2.0+ as a whole; its documented Lua/debugger
    interfaces are fine for black-box use).
  - ddisasm is AGPL: cite its paper's concepts, never its code.

## Renderer evidence

The [parity runner](rt64/RT64-PARITY.md) grades only its RT64-authoritative
partition. The reference renderer supplies a diagnostic comparison. Generated
streams report agreement and refusals without assigning hardware correctness.

Two comments in the archived `native-renderer-rdram-sync` copy of
`fn64-render-reference/src/raster/draw.rs` cite the excluded reference.
Those citations are withdrawn. The [build receipt](rt64/RT64-PORT-PARITY.md)
binds the original source bytes to the retained binary. Keep the snapshot
intact until that evidence is rebuilt and registered. Use the live sources
and the allowed references above for any new work.

## Dated project-owner exceptions

### N64LoaderWV (2026-07-28)

By project-owner decision 2026-07-28, N64LoaderWV may be executed, reviewed,
and maintained in a separate fork despite its repository having no declared
license. That exception is for loader/tool engineering, not N64 behavioral
authority: its mappings and analysis remain candidate evidence, and its code
does not enter fn64's MIT/Apache distribution.

### Measured ROM observations from decomp/RE projects (2026-08-01)

By project-owner decision 2026-08-01, **measured observations about a ROM may
be read from any decompilation or reverse-engineering project regardless of
its declared license**, including projects with none. An observation is a
fact about the cartridge that anyone disassembling the same bytes would
derive identically: function boundaries and addresses, segment ROM/VRAM
maps, overlay geometry, struct offsets, symbol names bound to addresses.
These are not the project's expression to license, and they are how the
discovery corpus is graded (zeldaret/oot, zeldaret/mm, SM64, Kirby 64,
pmret/papermario).

The distinction is what you extract, not what the repository's LICENSE says:

- **Allowed** — reading its addresses, layout tables, and splat/linker
  configuration; citing them as answer keys, gradings, or measurements.
- **Not allowed** — copying, adapting, or transcribing its *code* into fn64,
  or letting its implementation choices become fn64's design. GPL runtime
  implementations stay excluded outright; the observation allowance never
  reopens them.

Record each project used this way in `docs/DISCOVER-PLAN.md` "Research
intake" with the date and what was taken. An observation still needs a
citation like any other design claim.

## Generic behavior only

Every fn64 improvement models hardware or OS behavior that applies to all ROMs. Product code
never branches on which ROM is loaded: no per-title special case, no per-ROM patch, no tuning
keyed on a ROM's identity. If one game misbehaves, the model of the hardware or of libultra is
wrong or incomplete, and that is what gets fixed.

`scripts/lint-per-rom.py` (CI docs job and `local-gate.sh`) fails non-test Rust code that:

- matches on, or compares against, a 64-hex SHA-256 literal (`"<hex>" =>`, `== "<hex>"`);
- compares a ROM header field (game code, internal name, CRC1/CRC2, cart id, title id) to a nonzero
  literal, matches on it, or applies a string predicate such as `starts_with` to it;
- holds an IPL3 boot-chip digest outside the allowlisted module.

The failure message is "per-ROM behavior is not allowed; fix the hardware/OS model generically (see
docs/CLEAN-ROOM.md)". Verification, receipts and identity plumbing are fine, for example
`rom_sha256 != expected` against a recorded value, and so are digest tables that are plain data.
Tests, examples and `evidence/` are out of scope.

The one allowlisted exception is the IPL3 boot-chip digest table. It identifies a hardware class
(a handful of CIC variants), not a ROM. It is listed in `.github/ci/per-rom-allowlist.json` and
lives in a single module (`fn64-runtime` `boot_globals.rs`); a second copy anywhere else fails the lint.

## No retail titles in git

Retail game titles, cartridge ids and ROM file names do not appear in tracked files, in code,
comments, test or fixture names, strings, docs or paths. Refer to a ROM by a neutral id: a role id
(`rom-6fcc`, a prefix of its content digest recorded in the private index) or a description of the
behavior under test. The compatibility registry (`docs/compat.toml` and the doc generated from it)
is the one place that names titles, by the owner's decision.

`scripts/lint-clean-room-names.py` (CI docs job and `local-gate.sh`) matches every tracked file's
content and path against a private denylist, ignoring case and punctuation, on word boundaries. The
denylist is built by `scripts/gen-title-denylist.py` from the authorized ROM index and lives
outside git (`~/.local/state/pm/fn64-corpus-audit/clean-room/`, mode 0600), like the gate canaries
file; common-word names go in `title-exclusions.txt` beside it. On the Studio a missing denylist
fails the gate. GitHub-hosted CI cannot hold the list and skips with a notice;
`FN64_TITLE_LINT=skip` does the same on a host without the index and the Studio gate still enforces
it when the branch lands.

The denylist also holds each ROM's 4-character cart ID (header game code), matched as a whole token
ignoring case. A cart ID identifies a title as well as its name does, so it stays out of tracked files
and out of GitHub issues; the lint reads git only, so issue text is the author's job. IDs that are
ordinary words (found in `/usr/share/dict/words`, or listed in the private `cart-id-exclusions.txt`) are
left out. Adding them raised the baseline once (`--allow-raise`, a new kind of name, never a way past a
new hit); the compatibility registry, the one exempt place, still lists them.

Hits that predate the rule sit in a ratchet, `.github/ci/clean-room-names-baseline.json`
(`sha256(path)[:16]` to allowed count, so the file holds no titles). It only goes down: a new hit
fails, and `--write-baseline` after a scrub refuses to raise any count (only `--allow-raise`, used when the denylist gains a new kind of name). Do not add baseline entries
to get a change through.

The remaining counts include historical documents, registered evidence,
discovery fixtures and legacy command-line and environment names. Changing
a public spelling needs a compatibility migration. Remove obsolete allowances
with the same downward-only scan after each cleanup.

## Excluded tools

- **m2c is excluded from this toolchain:** do not install, invoke, vendor,
  read, or build an adapter for it.

## Historical provenance (`ABI-SURFACE.md`)

`ABI-SURFACE.md` (in the legacy aki-recomp checkout) is cited ~45 times across
this repo as clean-room provenance — "this claim came from that allowed
source." Those citations are history and stay honest whether or not you can
reach the file. It was a live oracle while the surface was being transcribed;
it is not one now, and you do not need it to work here. Don't go hunting for
it (see `docs/ROADMAP.md` Phase H).
