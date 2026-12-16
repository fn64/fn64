# Hardware ambiguity log

Status: live decision log. Some values fn64 must pick are not settled by any
allowed source (docs/CLEAN-ROOM.md). Each such choice is recorded here, so the
next lane doesn't argue it again and a capture can settle it later.

## Rules

- An entry is required when code picks a value or behavior that no allowed
  source settles. Add or update it in the same commit as that code.
- Each entry gives the decision and where it lives in code, the alternatives,
  the sources checked, the ROMs affected (12-character sha256 prefixes, never
  titles) and the capture that would settle it.
- A reference-emulator value is evidence, not a settlement. Name the core,
  its build and its mode. A single-stepped core's clock is that core's model.
- When a capture settles an entry, change the code to match. Then mark the
  entry settled with the capture's provenance. Keep the entry.
- Angrylion is excluded (docs/CLEAN-ROOM.md). Don't read, cite or quote its
  source, here or anywhere. An earlier argument that rested on it counts as no
  source at all: restate it from an allowed source, or log the choice here.
- Not entries: behavior a public manual settles (VR4300 CPI and interrupt
  rules, RSP DMA bank select, libultra semantics). Cite the manual in the
  commit instead.

## 1. Shade on a texture rectangle or an unshaded raw triangle

- **Decision:** zero. Neither command carries shade coefficients. Texture
  rectangles read 0 first (docs/rt64/RT64-GUARD-AUDIT.md A1). A raw-DPC
  triangle without shade coefficients has admitted `SHADE`/`SHADE_ALPHA` and
  read 0 since c06ce1845, in the combiner admission of
  `crates/fn64-render-wgpu/src/targets/fragment/shading.rs`.
- **Alternatives:** the last shade the previous primitive left in the
  pipeline; or a refusal, which was the old behavior and aborted the whole
  render task.
- **Sources:** n64brew (Reality Display Processor/Commands, texture
  rectangle hazards) lists "always 0" and "the last value from previous
  primitives" and marks both unverified. RT64 (MIT) feeds zero vertex colour
  to every rectangle (`hle/rt64_rdp.cpp`, cited in RT64-GUARD-AUDIT A1), which
  shows what an implementation does, not what the RDP does. An earlier audit
  argued from Angrylion code, both for the rectangle zero and for refusing
  the triangle case. That argument was removed (2026-12-15) and counts for
  nothing.
- **Renderer parity:** `fn64-render-reference` has no raw-DPC triangle path.
  Its rectangle validation still rejects `SHADE`
  (`crates/fn64-render-reference/src/backend/validate.rs`), where wgpu reads 0.
- **ROMs:** fad992120c1e (`G_CC_DECALRGB`, alpha `D = SHADE`; the task
  aborted at about field 370). It is filed under the #359 signature, which
  #358 shares in form. The ledger cuts both signatures at 160 characters,
  before the refused selector, so the other ROMs under them are not yet split
  between shade and texel refusals.
- **Settle:** a raw-DPC silicon vector (docs/RDP-SILICON-VECTORS.md). Draw a
  shaded triangle with a known shade, then an unshaded triangle whose
  combiner outputs `SHADE`. Read back the framebuffer. Repeat with a different
  first shade: a result that tracks it means stale, and a constant black means
  zero.

## 2. TEXEL0 on an untextured raw triangle

- **Decision:** refuse, loudly. `texel0_available` is false for an untextured
  raw triangle, so a program that selects `TEXEL0`/`TEXEL0_ALPHA` fails
  admission (`crates/fn64-render-wgpu/src/targets/fragment/shading.rs`).
- **Alternatives:**
  - Sample the current tile at S = T = 0. The command carries no texture
    coefficients, so the interpolants would read 0, as shade does in entry 1.
  - Sample at the coordinates the previous primitive left.
  - Read a zero texel.

  With perspective correction on, W is also 0, so S/W has no defined value.
  The S = T = 0 reading may then hold only with perspective off.
- **Sources:** none found that states the value.
- **ROMs:** not established. Candidates are the #358/#359 signature ROMs
  that still refuse at c06ce1845 or later, after entry 1 removed the shade
  refusals. Rerun them with `--diag-census` and read the refused
  `render_mode` ids before you name any ROM.
- **Settle:** a raw-DPC silicon vector. Load a tile whose texel (0,0) differs
  from every other texel. Draw a textured triangle with distinct S/T, then an
  untextured triangle that selects `TEXEL0`. Run it with perspective
  correction off and again with it on.

## 3. CP0 Count at game entry

- **Decision:** 0. `derive_cic_boot_context` (`tools/corpus-reel/src/boot.rs`)
  leaves Count unset in the derived boot context.
- **Alternatives:**
  - A value measured at the IPL3 handoff: one constant per IPL3 variant, since
    each CIC's IPL3 runs different code. Never one value per ROM.
  - The boot-capture context from a reference core.
- **Sources:** no allowed document states Count at the handoff. From ares'
  source (ISC): Count is 0 at power-on and advances through the real PIF and
  IPL3 code, with no fixed value at the handoff. The mupen64plus-core
  debugger build, single-stepped, reads 12,044,508 at entry on c5b7cf3523de
  (#413). That is the core's boot model, not hardware.
- **ROMs:** 3190fbb3e565 and c5b7cf3523de under GuestKernel (#412, #413).
  - Before timer init, `osContInit` compares raw Count with its 0.5 s
    threshold (23,437,500 ticks). Below it, `osContInit` calls `osSetTimer`
    on a timer list that is not yet initialized. A TLB fault follows, and the
    idle thread spins.
  - HostKernel hides this because the host `osContInit` never calls the
    guest's `osSetTimer`.
  - Even the reference stays under the threshold at `osContInit`
    (17,838,726). The fix may also need the time from entry to `osContInit`
    (2.5M ticks in fn64 against 5.8M in the reference), for example IPL3 PI
    DMA duration.
- **Settle:** on hardware, a test ROM (libdragon, Unlicense) that reads Count
  in its first instruction, booted through each IPL3 variant. Or an ares GDB
  session (tools/ares/README.md) that breaks at the entry PC and at
  `osContInit` and reads Count at both. Tried 2026-12-15 on ares v148 with
  HLE boot (no PIF firmware) on both ROMs plus 1a4672323200. The game runs,
  but entry-PC breakpoints never fired, so no value was captured (#413). Then seed one documented value per
  IPL3 variant and rerun the two ROMs and controls40 under GuestKernel.

## 4. DPC counter rates (CLOCK, BUFBUSY, PIPEBUSY, TMEM)

- **Decision on main (18965621c, #415):** `DpcRegisters::accrue` in
  `crates/fn64-runtime/src/device/mod.rs`, called from
  `DeviceFabric::move_now_to`, the only place device time moves.
  - CLOCK advances floor(2t/3) over master-cycle time t, because the RCP
    clock is 62.5 MHz against the 93.75 MHz CPU master clock. It is 24 bits
    and keeps its phase across splits and clears.
  - BUSY, PIPEBUSY and TMEM advance at the same rate while `dp_busy()`
    holds. That window is fn64's RDP scheduling, not a hardware bound.
  - Before it, from c06ce1845, all four read 0 and nothing trapped.
- **Alternatives:**
  - For CLOCK: whether it runs while the RDP is idle, and its phase after a
    clear.
  - For the busy counters: what each one counts, which no fn64 RDP timing
    model can produce today.
  - Trap on a busy-counter read instead of inventing a rate (the #415
    minimum).
- **Sources:** the SGI RSP Programmer's Guide (`$c12`–`$c15`, pp. 91–93,
  quoted in #415) says CLOCK counts RDP clocks and is 24 bits. Nothing found defines the busy counters
  more closely.
- **ROMs:**
  - c12c0f6579d9 divides by a CLOCK delta, so frozen counters give a 0/0
    FPE after its first gfx task (#415). With these rates it reached 285
    gfx tasks in an A/B.
  - 16 more ROMs load DPC_CLOCK in a static scan. They were unchanged in the
    same A/B.
  - Any rate that avoids 0/0 boots c12c0f6579d9, so ROM behavior cannot
    validate a rate.
- **Settle:** a raw-DPC silicon vector with the `rdp_completion_timing`
  intent, which already records DPC counters (docs/RDP-SILICON-VECTORS.md).
  Take three readings: idle for N Count ticks after a clear, then around one
  fill rectangle of known size, then around one textured rectangle. ares'
  source can be read for its model first, as a second opinion before a
  hardware request.

## 5. Texture-LUT field encoding 1 (`SetOtherModes` high bits 15:14 = 01)

- **Decision:** TLUT disabled. `OtherMode::texture_lut_mode`
  (`crates/fn64-render-wgpu/src/state.rs`) reads bit 15 as enable and bit 14
  as the IA16 type, so with bit 15 clear the type bit is ignored.
- **Alternatives:** refuse encoding 1 as reserved (fn64's earlier
  `ReservedEncoding` error), or treat it as one of the named modes.
- **Sources:** public `gbi.h` names `G_TT_NONE` (0), `G_TT_RGBA16` (2 << 14)
  and `G_TT_IA16` (3 << 14) and leaves 1 << 14 unnamed. The two-bit reading
  came from Angrylion code (docs/rt64/RT64-GUARD-AUDIT.md A2), which is
  excluded. That support was removed on 2026-12-15, so the decision has no
  allowed source.
- **ROMs:** none measured. none of the named `G_TT_` values is encoding 1,
  so only a hand-built or corrupt other-modes word reaches it.
- **Settle:** check paraLLEl-RDP (MIT) for its decode first. Then a raw-DPC
  silicon vector: a CI4 texrect with a known palette in TMEM, drawn once with
  encoding 0 and once with encoding 1. Matching output means TLUT is
  disabled.
