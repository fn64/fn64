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
  - n64-systemtest (MIT)
  - libdragon (Unlicense)
  - Same precedent as reading MIT RT64.
  - MAME remains excluded (GPL-2.0+ as a whole; its documented Lua/debugger
    interfaces are fine for black-box use).
  - ddisasm is AGPL: cite its paper's concepts, never its code.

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
