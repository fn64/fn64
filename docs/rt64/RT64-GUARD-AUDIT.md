# RT64 / fn64-render-wgpu refusal-guard audit

**Deliverable of the guard-audit card. This is an audit, not a fix — nothing
in `crates/fn64-render-wgpu` was changed.**

`fn64-render-wgpu`'s refusal guards are self-authored by this port: each was
added by a lane that had not yet implemented a case and refused it rather than
guessing. That is a defensible design, but it means every guard is a
*hypothesis about what is unsupported*, not a *fact about what is illegal*.
This document tests each hypothesis against reference sources and classifies it.

## Reference sources and their authority

> **PROVENANCE NOTE (2026-12-15).** This audit was first written with
> Angrylion as its top authority, which `AGENTS.md` and `docs/CLEAN-ROOM.md`
> exclude. Every Angrylion citation and quotation has since been removed.
> Each finding now rests on the allowed sources below, or says **unverified**.
> Where code already acts on an unverified finding, the choice is logged in
> `docs/HARDWARE-AMBIGUITY.md`. The classifications are the original audit's;
> an unverified one is a hypothesis to measure, not authority.

1. **RT64 pinned C++**, `<RT64_DIR>`
   (MIT, pinned) — GPU HLE. An ALLOWED source. It shows what an accepted
   implementation does; it rarely states a hardware rule in prose, so cite it
   as "RT64 implements X", not "hardware requires X".
2. **Public libultra headers and manuals** (`ultra64/gbi.h`, `ultra64/rcp.h`)
   and the MIT recompiler's generated C — the wire formats and the ABI fn64
   serves. Strongest available for encoding questions.
3. **Measured observations about a ROM**, permitted by owner decision (see
   `AGENTS.md`). "Measured on WM2000: the guest emits X and fn64 rendered Y" is
   both admissible and usually more relevant than another emulator's behaviour.
4. **`crates/fn64-render-reference/`** — fn64's own software renderer. Where it
   already implements what wgpu refuses, that is a wiring gap inside this repo.

**Excluded:** angrylion-rdp-plus, and any GPL runtime implementation.

## The working assumption behind most findings

Several findings assume that rectangle commands reach the same combiner,
blender, dither and coverage stages that triangles do, with defined inputs.
RT64 draws rectangles through its ordinary vertex path (A1), which is
consistent with that, but RT64 is an implementation, not a statement about the
hardware. **Unverified;** the audit's original argument came from an excluded
source and was removed (2026-12-15).

## Classification counts

| Class | Count |
|---|---|
| INVENTED | 5 |
| WRONG RESPONSE | 6 |
| UNKNOWN | 4 |
| CORRECT | 7 |
| Skipped (infrastructure / internal-consistency) | ~30 |

---

## A. INVENTED — hardware has no such constraint

These refuse content the RDP defines. Ranked by likelihood of blocking real
game content.

### A1. `TexrectExecutionError::UnsupportedColorInput` / `UnsupportedAlphaInput` for `Shade` on texture rectangles — CONFIRMED (hardware basis unverified)

**Refuses:** a texture rectangle whose colour combiner selects `Shade` or
`ShadeAlpha` in any slot.

**Site:** `targets/texrect.rs:1117` / `:1137` (`admits_color` / `admits_alpha`
gate on `shade_available`), reached from `:1176`, which passes
`shade_available = false` for every texrect. `Shade`/`ShadeAlpha` are absent
from `ADMITTED_COLOR_INPUTS` (`:983-993`) and `ADMITTED_ALPHA_INPUTS`
(`:1000-1007`).

**Hardware:** unverified; the audit's original argument came from an excluded
source and was removed (2026-12-15). Allowed support: RT64 emits an all-zero
vertex colour array for every rect (`hle/rt64_rdp.cpp:1253-1260`). n64brew
(Reality Display Processor/Commands, Texture Rectangle hazards) lists "always
0" and "the last value from previous primitives" as candidates and marks both
unverified. fn64 reads zero; see `docs/HARDWARE-AMBIGUITY.md` entry 1.

This is the same fact the card already recorded as WRONG for `ShadeAlpha` on
texrects; the *colour* `Shade` selector is the identical fact and is still
refused.

**Correct behaviour:** supply a constant zero shade for texrects and admit
`Shade`/`ShadeAlpha`. **Cost: small** — flip `shade_available` to `true` at
`texrect.rs:1176` and feed `Color4::from_wire(0)`. Case C1 below, the unshaded raw
triangle, was later given the same zero rule (fad992120c1e).

**Why it plausibly blocks content:** a combiner selecting SHADE on a texrect
multiplies to black or adds nothing. Games relying on that zero are common.

---

### A2. `crate::TextureLutModeError::ReservedEncoding` — CONFIRMED (hardware basis unverified)

**Refuses:** a `SetOtherModes` word whose texture-LUT field (high bits 15:14)
holds the value 1.

**Site:** `state.rs:231-238` (`texture_lut_mode`); the error propagates all the
way out through `WgpuRawDpcExecutionError::TextureLutMode`, aborting the packet.

**Hardware:** unverified; the audit's original argument came from an excluded
source and was removed (2026-12-15). Public `gbi.h` names `G_TT_NONE` (0),
`G_TT_RGBA16` (2 << 14) and `G_TT_IA16` (3 << 14) and leaves 1 << 14 unnamed.
fn64 now decodes the field as two independent bits, so encoding 1 reads as TLUT
disabled; that choice is logged in `docs/HARDWARE-AMBIGUITY.md` entry 5.

fn64's own doc concedes the provenance is RT64's *header macros*, not hardware
— `state.rs:84-88` cites `shared/rt64_f3d_defines.h`. A missing macro is not an
illegal encoding.

**Correct behaviour:** decode encoding 1 as `TextureLutMode::Disabled`.
**Cost: small** — one match arm at `state.rs:237`, and the error type and its
`WgpuRawDpcExecutionError` variant can then be deleted entirely.

---

### A3. `TexrectExecutionError::ReservedAlphaCompare` — CONFIRMED

**Refuses:** other-mode alpha-compare field value 2, before it can reach
`alpha_compare_value`'s panic.

**Site:** decoded to `AlphaCompare::Reserved` at `state.rs:314`; refused in the
texrect executor.

**Hardware:** not settled by a public document; the audit's original argument
came from an excluded source and was removed (2026-12-15). Allowed support:
RT64 treats the field as a 2-bit enum (`shared/rt64_other_mode.h:18-20`) and
its shader tests only `== G_AC_DITHER` and `== G_AC_THRESHOLD`
(`shaders/RasterPS.hlsl:204-213`), so value 2 falls through to no compare.

**Correct behaviour:** map encoding 2 to `AlphaCompare::None`. **Cost: small**
— one match arm at `state.rs:314`.

**Not covered:** alpha compare in copy mode with an 8-bit framebuffer.

---

### A4. `TexrectExecutionError::UnsupportedColorInput` for `Texel1` in two-cycle — CONFIRMED (hardware basis unverified)

**Refuses:** a two-cycle texture rectangle whose combiner reads `Texel1` /
`Texel1Alpha`.

**Site:** `Texel1` and `Texel1Alpha` are absent from `ADMITTED_COLOR_INPUTS`
(`targets/texrect.rs:983-993`). Two-cycle mode itself *is* admitted
(`:1681`, `CycleType::TwoCycle => Ok(TexrectCombinerEvaluation::TwoCycle)`), so
this is specifically the second-texel selector.

**Hardware:** unverified; the audit's original argument came from an excluded
source and was removed (2026-12-15). The claim is that a texrect whose combiner
reads TEXEL1 fetches a second texel from the usual tile + 1 pairing, as a
triangle does. RT64 (MIT) is the allowed implementation to check it against.

This directly contradicts the reasoning preserved in
`TexrectExecutionError::UnsupportedCycleType`'s doc comment
(`targets/texrect.rs:394-396`), which says `Texel1` "is refused for texrects
because a rectangle binds one tile, which is the reference lane's rule too". A
rectangle binds one *base* tile; the second texel comes from the LOD pairing,
exactly as for a triangle.

**Correct behaviour:** admit `Texel1`/`Texel1Alpha` for texrects and resolve the
second tile through the same tile+1 pairing. **Cost: medium** — needs a second
tile binding and a second TMEM sample on the texrect path.

---

### A5. `TexrectExecutionError::UnsupportedBlendShadeAlpha` on texture rectangles — CONFIRMED (hardware basis unverified)

**Refuses:** a texrect whose blender selects `A = Shade` on any active cycle.

**Site:** `targets/texrect.rs:2172-2174`.

**Hardware:** unverified; the audit's original argument came from an excluded
source and was removed (2026-12-15). The claim is that the blender's
shade-alpha input is the combiner's shade alpha plus the alpha-dither seed, so
on a rectangle (shade 0, A1) with no dither selected it is exactly 0.

**Note the asymmetry with the CORRECT list.** The card records "the blender's
shade alpha — it is `shade_color.a + adseed`, dithered, not plain zero" as a
correct refusal. That verdict holds for the *dithered* case and for triangles.
If A1 and the claim above hold, it does not hold for a texrect with dithering
disabled, where the sum would be zero. The refusal is therefore over-broad
rather than wrong.

**Correct behaviour:** admit `A = Shade` on texrects when no RGB or alpha
dither is selected; keep refusing otherwise until the dither authority question
(U3) is settled. **Cost: small** for the no-dither case; **large** if the
dithered case is also wanted, because it is blocked on U3.

---

## B. WRONG RESPONSE — the constraint is real, the reaction is not

Hardware handles these by masking, clamping, rounding or silently skipping.
fn64 aborts the whole packet.

### B1. `TexrectExecutionError::OutsideTarget` — CONFIRMED

**Refuses:** a texrect whose rasterized extent is not entirely inside the colour
target. `targets/texrect.rs:1488-1490`. The doc says "Never clamped: a clamped
rectangle would write pixels the RDP never covers."

**Hardware clips to the scissor box.** That is what `gDPSetScissor` is for
(public `gbi.h` and the libultra programming manual). fn64's own reference
renderer clamps the same way, with `.min(clip_max_x - 1).min(self.width - 1)`
(`fn64-render-reference/src/raster/draw.rs:197-203`).

**Root cause: `fn64-render-wgpu` has no RDP scissor state at all.** The only
`scissor` hits in the crate are the *RT64 extended* `setScissorV1` decoder
(`src/rt64_gbi_extended_decode.rs:620-640`) — a decoder with no consumer. So the
guard is not really "outside target"; it is "the scissor stage is missing".

**Correct behaviour:** implement `SetScissor` state and clip the rasterized span
to `scissor ∩ target`. **Cost: medium** — one piece of latched state, plus a
clip in the row planner shared by the texrect and fill executors. **This is the
highest-value single fix in the audit**: a rectangle that overhangs the
framebuffer is completely routine content.

**RESOLVED for the texrect path.**
`RdpScissorRect` now latches the rect in the wire's own quarter-pixel units
(`targets/texrect.rs`), `SetScissor` stages into `RdpState`/`RdpStateDelta`
rather than being tracked-only (`raw_dpc/mod.rs`), it is snapshotted per
triangle on `RetrievedTriangleDraw`, and `execute_texture_rectangle` clips
through `clip_texrect_extent` instead of refusing. Precedence is
`rect ∩ scissor ∩ target`; the scissor is the authority and the target extent
is a separate bound, and both are exercised by fixtures where they disagree.

Three cases still refuse, now as `ScissoredAway` rather than `OutsideTarget`:
an extent empty after clipping, a reversed/degenerate scissor, and a rectangle
entirely past the target. The texture-coordinate ramp stays anchored at the
unclipped origin. That anchoring is unverified; the audit's original argument
came from an excluded source and was removed (2026-12-15).

**Still open:** the FILL executor performs no scissor clip (`targets/fill.rs`),
and the `MixedFillAndTrianglePacket` composition path is owned by another lane.
The scissor is now available as staged state wherever that lane needs it. The
interlace `mode` field (`gbi.h` `G_SC_NON_INTERLACE`, `G_SC_ODD_INTERLACE`,
`G_SC_EVEN_INTERLACE`) is decoded and carried but not honoured: this executor
renders progressive full-frame targets, and applying an odd/even interlace mode
would drop every other row. Neither gap was measured on the ROM.

---

### B2. `FillCoordinateError::FractionalEdge` — CONFIRMED

**Refuses:** any `FillRectangle` whose wire coordinate has nonzero low two bits.
`targets/fill.rs:191-196` (`whole_pixel`), reached from
`resolve_fill_pixel_rectangle` (`:203-216`). The same restriction is inherited
from `raw_dpc::plan_fill`.

**Hardware does not refuse.** RT64 rounds on both axes: `RDP::fillRect` does
`lrx |= 3; lry |= 3;` in fill/copy (`hle/rt64_rdp.cpp:1043-1047`), and
`RDP::drawRect` does `ulx &= ~3; uly &= ~3;` (`:1164-1169`), snapping outward
with `(x + 3) >> 2` (`common/rt64_common.cpp:93-121`). Whether the RDP instead
keeps the subpixel bits and draws partial-pixel coverage is **unverified**; the
audit's original argument came from an excluded source and was removed
(2026-12-15). Treat RT64's rounding as an approximation that is not proven
exact.

fn64's own module doc already concedes this — `targets/fill.rs:40-42`: fractional
edges are something "real RDP hardware and this decoder both permit on the wire
but wgpu's decoder chooses not to admit". And the reference renderer handles the
general case with `.ceil()` / `.floor()`
(`fn64-render-reference/src/raster/draw.rs:195-203`).

**Correct behaviour:** round rather than refuse — `ulx &= ~3` / `uly &= ~3` on
the upper-left and `lrx |= 3` / `lry |= 3` on the lower-right, as RT64 and the
reference renderer do. **Cost: small.**

**Bonus defect found while checking this (HYPOTHESIS, not part of the guard):**
fn64's texrect vertex oracle applies `lrx |= 3; lry |= 3` only when `is_copy`
(`raw_dpc/texture_rectangle.rs:509-513`), whereas RT64's `fillRect` applies it
for **fill or copy** (`hle/rt64_rdp.cpp:1043-1047`). If a fill-mode texrect ever
reaches that path it will be one pixel short on each axis. Currently masked by
the fill-cycle refusal (B3), so it would surface the moment B3 is fixed.

---

### B3. `TexrectExecutionError::UnsupportedCycleType { cycle_type: Fill }` — CONFIRMED

**Refuses:** a texture rectangle issued while cycle type is Fill.
`targets/texrect.rs:1682`.

**Hardware executes it as a fill rectangle, discarding texturing** (n64brew
prose, below; the audit's line-level argument came from an excluded source and
was removed).

RT64 is consistent by omission: `drawTexRect` special-cases copy mode
(`hle/rt64_rdp.cpp:1335`) but has no fill branch, and `drawRect` treats fill
purely as a coordinate round-down (`:1164-1169`).

n64brew states the same in prose, and **`fn64-render-reference` already
implements it** — `backend/imp.rs:911-919` routes the command to
`draw_fill_rectangle(&rectangle.as_fill_cycle_rectangle(), target)`. This is a
wiring gap inside this repo, not an open question. It is already recorded as
having aborted a real WCW/nWo Revenge frame, a shipped AKI sibling of WM2000.

**Correct behaviour:** route a Fill-cycle texrect to the fill executor, as the
reference does. **Cost: medium** — the executor's own doc
(`targets/texrect.rs:400-440`) lays out the three pieces honestly: carry the raw
wire rectangle alongside the resolved viewport (the two lanes' rounding rules
differ by a pixel on every axis), snapshot `FillColor` on the triangle path, and
run `require_safe_fill_cycle_bypass`. That analysis is correct and should be
followed; this audit adds only that the *hardware* question is settled.

---

### B4. `FillCoordinateError::ReversedRectangle` — CONFIRMED

**Refuses:** a fill rectangle with `x0 > x1` or `y0 > y1`.
`targets/fill.rs:213-215`.

**Hardware silently draws nothing.** RT64 returns early without an error
(`hle/rt64_rdp.cpp:1038-1041`: `if ((lrx < ulx) || (lry < uly)) { return; }`).
fn64's own texrect planner already ports the RT64 behaviour correctly —
`raw_dpc/texture_rectangle.rs:498-507` returns `None` for `is_null`, "exactly
as RT64's `drawRect` returns early". The **fill** path disagrees with the
crate's own texrect path.

**Correct behaviour:** treat as a no-op, matching the crate's own texrect
planner. **Cost: small.**

**Severity note:** a reversed rect is likely a guest bug rather than routine
content, so this ranks low for blocking real games — but the *inconsistency*
between two paths in one crate is itself worth closing.

---

### B5. `TargetError::UnsupportedColorTargetFormat` for 8-bit colour images — CONFIRMED

**Refuses:** any colour image that is not RGBA16 or RGBA32.
`targets/mod.rs:67-73`.

**8-bit colour images are valid wire state.** fn64's own reference renderer
supports I8/CI8 targets — `backend/imp.rs:914` expects "I8/CI8, RGBA16, or
RGBA32". The audit's hardware citation came from an excluded source and was
removed; which sizes the RDP writes is not re-grounded here.

**Correct behaviour:** add an 8-bit colour-target format. **Cost: medium** — a
new `ColorTargetFormat` variant plus its device-byte encode/decode.

**Severity note (HYPOTHESIS):** 8-bit colour images are uncommon as the *main*
framebuffer; this most plausibly blocks auxiliary render targets. Ranked below
B1–B3 for that reason. Confirming which real content needs it would require a
ROM run, which this card did not do.

---

### B6. `TexrectExecutionError::DestinationCoverageUnavailable { consumer: "a partial-coverage fragment's cvg_dst accumulation" }` — CONFIRMED as WRONG RESPONSE in shape, UNKNOWN in remedy

**Refuses:** any partial-coverage texrect fragment while `IM_RD` is enabled.
`targets/texrect.rs:2097-2101`.

The *constraint* is real — see C4 — but the response has the same shape as the
low-half-TMEM precedent the card lists under WRONG: hardware does something
defined with the value, and fn64 refuses the packet. The RDP keeps part of each
pixel's coverage in RDRAM's hidden bits. fn64 maintains no hidden-bit plane, so
it cannot recover the value, but the remedy is to *add* that plane, not to keep
refusing. The exact layout is unverified here; the audit's original argument
came from an excluded source and was removed (2026-12-15). paraLLEl-RDP (MIT)
is the allowed implementation to re-derive it from (C7 already cites its
`memory_interfacing.h`).

**Correct behaviour:** maintain a 2-bit-per-pixel hidden-bits plane alongside
each RGBA16 target. **Cost: large** — a new device-side resource threaded
through every colour-target read and write.

---

## C. CORRECT — real invariants; refusing is right

### C1. `Shade` / `ShadeAlpha` on *unshaded raw triangles* (superseded)
This audit kept the refusal, arguing that an unshaded triangle's shade is not
zero. The refusal aborted whole raw-DPC render tasks (fad992120c1e:
`G_CC_DECALRGB`, alpha `D = SHADE`, on a texture triangle without shade
coefficients). An unshaded triangle now reads zero shade, the same rule as a
rectangle. No allowed source settles the value. n64brew lists "always 0" and
"the last value from previous primitives" and marks it unverified (Reality
Display Processor/Commands, Texture Rectangle hazards). The blender's
`UnsupportedBlendShadeAlpha` refusal is unchanged.

### C2. `TriangleTextureBindingDisagreesWithOpcode`
`targets/texrect.rs`. A TEXTURED opcode with no tile binding would combine
against a fabricated zero texel; an UNTEXTURED one with a binding has no S/T/W
coefficient block, so any texel produced is invented. Both directions are real.
**Keep.**

An untextured triangle whose combiner reads `Texel0` or `Texel1` no longer
reaches this guard or `UnsupportedColorInput`/`UnsupportedAlphaInput`.
Before, such a triangle refused and aborted the whole raw-DPC task. Now
the plan gives it zero texture coefficients
(`RawTriangle::with_zero_texture_coefficients`): S, T and W interpolate as
zero, the same rule as an unshaded triangle's shade in C1, and the triangle
samples its current tile at S = T = 0. W = 0 under perspective has no defined
quotient (0/0), so the plan also clears perspective for that triangle and
samples undivided. No allowed source settles the hardware value. n64brew
documents only the coefficient layout, and libdragon's `rdpq_tri.h` calls a
mode used without its component undefined behavior. A tile that was never
set still refuses by name.

### C3. `TriangleRowCountDisagreesWithJournal` / `TriangleRowRangeDisagreesWithJournal`
Not a hardware question at all — it is the declared-vs-drawn contract.
`fill_completed_writes` slices and digests the full-extent buffer for every
declared range without checking the raster touched it, so a disagreement would
publish stale bytes under a valid digest. **Keep.**

**Update for B6 and C4-C6 (#1318).** The original findings below predate
the physical hidden-coverage plane. The three refusals have been removed.
The rasterizer now projects the destination count at seed time and carries
all three bits through draws and publication. See the renderer README,
"Physical hidden coverage", and the D5 and D8 corrections.

### C4. `DestinationCoverageUnavailable { consumer: "cvg_dst = Save" }`
The RDP stores a 3-bit coverage count, part of it in the RGBA16 halfword's
visible LSB and part in the hidden bits (see B6; layout unverified here). fn64
maintains no hidden-bit plane, so the value cannot be reconstructed. **Keep
until that plane exists** (B6 is the same gap).

**RT64 is not usable as a reference here**: it has no hidden bits at all, and
approximates coverage as `8 * combiner_alpha` in the shader
(`shaders/RasterPS.hlsl:218`), losing all but the LSB on readback
(`shaders/Formats.hlsli:96-102`). No allowed implementation has been read
for C4-C6 yet; paraLLEl-RDP (MIT) is the candidate.

### C5. `UnsupportedBlendFramebufferAlpha`
Same root cause as C4: `B = FramebufferAlpha` is the destination coverage
*count*, not the stored alpha. How the RDP rescales it, and whether an RGBA32
target carries a real 8-bit alpha here, is unverified; the audit's original
argument came from an excluded source and was removed (2026-12-15). RT64
hardcodes it to `1.0` with a comment saying so (`hle/rt64_blender.h:355-357`:
"Coverage is not emulated"), which is exactly the manufactured constant this
refusal exists to prevent. **Keep.**

### C6. `BlendEnabledNotDerivable`
`targets/texrect.rs:2165-2168`. Refuses only the one case where the
`blend_enabled` disjunction genuinely does not settle without the coverage-wrap
term: `FORCE_BL` clear **and** `AA_EN` set **and** `IM_RD` set. That the
coverage-wrap term decides blending exactly there is unverified; the audit's
original argument came from an excluded source and was removed (2026-12-15).
RT64 models none of this — `AA_EN`'s only consumer is a debugger text line
(`gui/rt64_debugger_inspector.cpp:1314`) — so it cannot settle the question
either. The other two `FORCE_BL`-clear cases are correctly *not* refused.
Guessing either way is wrong — `true` runs a blender the RDP bypasses, `false`
bypasses one it runs. Narrowly scoped and honest. **Keep.**

### C7. `Blend { source: BlendImageReadError }`
A framebuffer term selected while `IM_RD` is disabled: no destination sample
legally exists. Substituting a zero destination draws a plausible wrong pixel.
**Keep.**

**Correction (superseded, variant removed).** The premise is wrong.
paraLLEl-RDP (`memory_interfacing.h`, `decode_memory_color`) loads the
destination color whatever `IM_RD` says and sets memory coverage to 7 (full)
when it is clear, and RT64 (`shared/rt64_blender.h`, `runCycle`) composites
against the render target with no `IM_RD` gate. The blender now reads the
destination, and every coverage and depth decision uses that full memory
coverage. The cycle-0 refusal (#354) has also been removed. Cycle 1
reads the completed composite through `Combined` while a framebuffer
selector still reads the pre-draw pixel (`memory_interfacing.h:513-544`).
The former
`UnsupportedInterpenetratingCoverageAdjustment` is now a counted, unadjusted
write (`docs/HARDWARE-AMBIGUITY.md` entry 9). The counts above are the
original audit's.

---

## D. UNKNOWN — could not be settled from available sources

### U1. `NoiseThresholdUnavailable` — UNKNOWN
`targets/texrect.rs:1946`, `:2429`. No allowed source states the RDP's
per-pixel random sequence. RT64's is a *different* generic PRNG (a TEA-style
`initRand` plus `1664525u * s + 1013904223u`, `shaders/Random.hlsli:7-33`)
carrying a self-flagged `// TODO: Review seed.`. The two generators already in
this workspace (`crate::random`'s RT64 shader PRNG and
`fn64-render-reference`'s SplitMix64, whose own source says it is "deliberately
not described as the silicon sequence") differ again. None claims fidelity.
**Evidence missing:** a hardware capture of the RDP's per-pixel random
threshold. The refusal is defensible; it is not confirmable.

### U2. `OrderedDitherAuthorityUnsettled` — UNKNOWN
`targets/texrect.rs:1997`. This crate's Bayer table and
`fn64-render-reference`'s disagree at documented cells, pinned rather than
resolved by `rgb_dither.rs`'s
`bayer_matrix_disagrees_with_reference_oracle_at_documented_cells`. The variant's
own doc comment is a careful, accurate history and supersedes D7 of
`docs/rt64/RT64-LANE-DIVERGENCES.md`. **Evidence missing:** which Bayer arrangement
the RDP actually uses (divergence D19).

RT64 does not settle it either. It compiles its alpha dither out
(`shaders/RasterPS.hlsl:186-201`, `#if 0`) and applies RGB dither at
framebuffer writeback, through a per-framebuffer **majority vote** across the
frame (`shaders/FbWriteColorCS.hlsl:19-21`,
`hle/rt64_framebuffer.cpp:189-191`). Its matrices are at
`shaders/Formats.hlsli:9-21`. An earlier comparison against an excluded source
was removed. **Note this blocks A5's dithered half.**

### U3. `MixedFillAndTrianglePacket` — UNKNOWN (architectural, not hardware)
`production.rs:2916`. Not a hardware-semantics question: the RDP has no notion
of a "packet", and a fill and a triangle in sequence are simply two primitives
into one framebuffer. But the refusal is not therefore invented — it names a
real fn64 architectural gap, stated accurately at `production.rs:1599-1616`: the
fill executes CPU-side into an owned buffer while `draw_admitted_triangles`
rasterizes into a GPU attachment that never composes back. **Evidence missing:**
nothing from a reference source can settle this; it needs the composition path
built. **Cost: large.** Note the sibling refusal for texrect+raw-triangle has
already been retired (`production.rs:2918-2925`), so the remaining case is
narrow.

### U4. Whether B5 (8-bit colour targets) blocks real content — UNKNOWN
The capability gap is CONFIRMED; the *impact* is not. **Evidence missing:** a
census of colour-image formats across the AKI corpus, or a ROM run. Deliberately
not run under this card's one-ROM-at-a-time rule.

---

## E. Skipped — infrastructure, not hardware semantics

Per the card's scope. Roughly thirty variants across the four enums are
internal-consistency checks between fn64's own planner, journal and executor,
with no hardware analogue. They cannot refuse *valid content* — only a
disagreement between two fn64 components. Representative:

- `production.rs`: `MalformedDestinationAccessRun`, `MissingCapturedSource`,
  `NoCompletedLoads`, `Physical`, `Effect`, `Coordinator`,
  `TriangleDraw`, `TriangleDrawBeforeCreate`,
  `FillAccessRegionKind`, `FillAccessOutsideTarget`, `MergedWriteUnclaimed`,
  `MergedWriteUndeclared`, `TexrectUnboundTile`, `TexrectMissingViewport`,
  `TexrectDeclaredNoWrite`, `RawTriangleDeclaredNoWrite`,
  `RawTriangleWireWordsUndecodable`, `PendingTmemImageClaimedCommitted`,
  `PendingTmemProjectionClaimedCommitted`, `TmemProjectionCountMismatch`,
  `CommittedTmemImageClaimedProposed`, `NoStagedColorImage`,
  `NoColorTargetHeight`, `FillColorImageDisagreesWithRegister`.
- `raw_dpc/mod.rs`: all of `FillAccessSpanError`; all of
  `TmemLoadSourcePlanError` (its `YuvExecutionDeferred` deferral was removed
  when YUV16 loads gained a transfer plan); `RawDpcDecodeError`'s decode-integrity arms.
- `targets/texrect.rs`: `NoDeclaredRows`, `MissingResidentBytes`,
  `TriangleAttributeSampleMissing`, `NonIntegralTexcoord`,
  `TexcoordOutOfRange`, `NegativeViewportOrigin`, `EmptyViewport`
  (`:270-283` — these validate the crate's *own* resolved viewport against
  values it produced one call earlier).
- `targets/fill.rs`: `MissingResidentBytes`.

`FillExecutionError::NotFillCycle` (`targets/fill.rs:336`) and
`UnsafeFillCycleBypass` (`:122-128`) are also **CORRECT and out of scope**: the
first is the card's already-resolved FillRectangle precedent, and the second
ports a documented hardware hazard (a retained depth consumer in fill cycle can
hang the RDP) that `fn64-render-reference/src/raster/blend.rs:13-21` also
enforces.

---

## Where RT64 is not a reference

RT64 is not a reference for anything downstream of coverage. It has **no
coverage sidecar** (`hidden` appears nowhere in the tree), **no memory-alpha
blender input** (hardcoded `return 1.0f`, `hle/rt64_blender.h:355-357`), and
**no `AA_EN` / `ALPHA_CVG_SEL` / `CLR_ON_CVG` modelling** (their only consumers
are debugger text and a `#if 0`, `gui/rt64_debugger_inspector.cpp:1314`,
`shaders/RasterPS.hlsl:194`). It decides blending purely from whether the
blender references framebuffer colour (`hle/rt64_raster_shader.cpp:228`),
approximates blender overflow with `fmod` (`hle/rt64_blender.h:434-437`),
applies dither only at writeback by frame-wide majority vote, and snaps
rectangle edges outward.

That is coherent for a GPU HLE renderer. But **RT64 must not be cited for C4,
C5, C6, U1, U2 or B6**, and no allowed implementation has been read for them
yet. paraLLEl-RDP (MIT) is the candidate; a hardware capture
(`docs/RDP-SILICON-VECTORS.md`) settles them for good. Where RT64 is silent or
constant, its silence is not evidence.

On alpha-compare value 2, RT64 assembles a 2-bit field and falls through in the
shader (`shared/rt64_other_mode.h:18-20`, `shaders/RasterPS.hlsl:204-213`),
labelling the value "UNKNOWN" in its debugger
(`gui/rt64_debugger_inspector.cpp:1287-1289`).

---

## Suggested fix order for the follow-on card

1. **B1** — implement `SetScissor` and clip. Highest impact; unblocks all
   overhanging rectangles.
2. **A2 + A3** — two match arms, delete two error types. Trivially wrong,
   trivially fixed.
3. **A1** — constant zero shade for texrects. Small, and unblocks a very common
   combiner shape.
4. **B3** — route Fill-cycle texrects to the fill executor. Known to have
   aborted a real AKI-sibling frame. Follow the executor's own three-part plan,
   and fix the `is_copy`-vs-`is_fill_or_copy` asymmetry noted in B2 at the same
   time.
5. **B2 + B4** — round fractional edges, no-op reversed ones. Small, and B4
   makes the fill path agree with the crate's own texrect path.

A4, A5, B5 and B6 are larger and should follow. U1/U2 need evidence this repo
does not contain; U3 needs a composition path built.

## Verification

**No code was changed by this card**, so no suite run was required. The only
file added is this document.
