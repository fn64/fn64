# Flat shading and the combiner census

> **Historical measurements only.** The original investigation used an
> excluded reference. Its source citations, derivations and grading have
> been withdrawn under [the clean-room policy](../CLEAN-ROOM.md). The
> recorded fn64 and RT64 observations do not establish hardware behavior.

Card: distinguish "the sampled texel is wrong" (candidate 1) from "the
combiner never selects Texel0" (candidate 2), given the prior lane's
CONFIRMED result that 255,654 of 255,654 admitted triangles are textured and
every one reaches `sample_point`.

## One-cycle bitfield selection at the time of the census

`run_one_cycle` (`crates/fn64-render-wgpu/src/combiner.rs:699`) passes
`SECOND_CYCLE = true` to every `decode_color`/`decode_alpha` call, i.e. in
one-cycle mode it reads the *cycle-1* bitfield slice (`w0>>5`, `w0&0x1F`,
`w1>>24`, `w1>>6`, ...), not the cycle-0 slice.

The reference renderer evaluated `cycles[0]` instead. This records a
difference between the two implementations without grading either.

## SetCombine wire fields

Hand-derived from public gbi.h's `GCCc0w0`/`GCCc1w0`/`GCCc0w1`/`GCCc1w1`
macros and compared with the wgpu parser.

| field | gbi.h | wgpu `parse_*` |
|---|---|---|
| a0 / sub_a_rgb0 | `w0>>20 & 0xF` | same |
| c0 / mul_rgb0 | `w0>>15 & 0x1F` | same |
| Aa0 / sub_a_a0 | `w0>>12 & 0x7` | same |
| Ac0 / mul_a0 | `w0>>9 & 0x7` | same |
| a1 / sub_a_rgb1 | `w0>>5 & 0xF` | same |
| c1 / mul_rgb1 | `w0>>0 & 0x1F` | same |
| b0 / sub_b_rgb0 | `w1>>28 & 0xF` | same |
| b1 / sub_b_rgb1 | `w1>>24 & 0xF` | same |
| Aa1 / sub_a_a1 | `w1>>21 & 0x7` | same |
| Ac1 / mul_a1 | `w1>>18 & 0x7` | same |
| d0 / add_rgb0 | `w1>>15 & 0x7` | same |
| Ab0 / sub_b_a0 | `w1>>12 & 0x7` | same |
| Ad0 / add_a0 | `w1>>9 & 0x7` | same |
| d1 / add_rgb1 | `w1>>6 & 0x7` | same |
| Ab1 / sub_b_a1 | `w1>>3 & 0x7` | same |
| Ad1 / add_a1 | `w1>>0 & 0x7` | same |

Passing `w0` with its opcode byte still in bits 31..24 is harmless: the
highest bit any w0 field reaches is 23.

## Identical cycles hide a difference in selection

- `CombinerMode::default()` (`types.rs:330-353`) builds ONE `modulate` cycle
  and stores `cycles: [modulate; 2]` -- both slices identical, so every
  fixture on the default path reads the same answer either way.
- Games conventionally write `gsDPSetCombineMode(G_CC_X, G_CC_X)`
  (`ultra64/gbi.h:3610`, `gsDPSetCombineMode(a, b) -> gsDPSetCombineLERP(a, b)`
  with `a` = cycle 0 and `b` = cycle 1) in one-cycle mode, passing the same
  mode twice. A ROM that does so is also indistinguishable.

Use different programmed cycles to test which slice a backend selects.

## MEASURED: the combiner-input tally

**Status: CONFIRMED**, measured 2026-08-20 on the real ROM through
`scripts/play-wm2000.sh` (rs recompiler, wgpu renderer, no `--features
rt64`, banner confirmed `renderer : wgpu` and not `reference-fallback`),
with `FN64_COMBINER_CENSUS=1 FN64_TRI_DROP_STATS=1`. Four consecutive
100,000-note ticks; the ratios below are stable across all four.

Cumulative at note=300,000, every counted draw textured:

```
[fn64-combiner]   TEXTURED draws: color reads Texel* = 137728, ignores Texel* = 162272
[fn64-combiner]   color A: Texel0=117068 Primitive=3575 Shade=15271 Environment=141238 Zero=22848
[fn64-combiner]   color B: Combined=130434 Texel0=10804 Environment=2339 Zero=156423
[fn64-combiner]   color C: Texel0=3575 Primitive=142343 ShadeAlpha=131234 Zero=22848
[fn64-combiner]   color D: Combined=130434 Texel0=17085 Primitive=16567 Environment=2339 Zero=133575
[fn64-combiner]   alpha A: Combined=127055 Texel0=18531 Primitive=7517 Zero=146897
[fn64-combiner]   alpha B: Zero=300000
[fn64-combiner]   alpha C: Texel0=7517 Primitive=145586 Zero=146897
[fn64-combiner]   alpha D: Combined=3379 Texel0=111680 Primitive=16567 Shade=15271 Zero=153103
```

The `[fn64-tri-drop]` control ran in the same process and reproduced the
prior lane's numbers exactly (tick=400000: ADMITTED=341150, textured=341150,
untextured=0, only `no_covered_rows` firing), so this is the same population
that lane measured, not a different one.

### CANDIDATE 2 IS REFUTED: Texel0 IS selected

**45.9% of textured draws (137,728 of 300,000) select a Texel input in
colour**, and `Texel0` is the single most common slot-A selector after
`Environment` (117,068). It also dominates `alpha D` (111,680). So the
sampled texel is NOT being universally discarded, and the bug is not "the
combiner never names Texel0".

That closes the cheap candidate the brief said to test first, in the
direction the brief said would send the investigation to candidate 1.

### But the tally names something the brief did not anticipate

**54.1% of textured draws (162,272) read no Texel input at all in colour.**
Within one 100,000-note window the marginals coincide exactly:

```
window color A: Environment=46382  Texel0=39549  Shade=6802  Zero=6378  Primitive=889
window color C: Primitive=46382    ShadeAlpha=46351  Zero=6378  Texel0=889
```

`A.Environment` and `C.Primitive` are the **same number**, 46,382. Four
independent per-slot histograms cannot prove those two selectors co-occur in
one program -- that is exactly the joint-vs-marginal gap -- but an exact tie
across a 100,000-note window is strong evidence of a single dominant program
of the shape `(Environment - B) * Primitive + D`, which reads no texel.

**This is a textured draw whose program ignores its texture.** That is
legal: a game may bind a texture and then not sample it. But at 54% of all
textured draws it is a large enough population to explain flat models by
itself, and it is NOT the "combiner fails to select Texel0" defect the brief
described -- the programs that do select Texel0 select it correctly.

**HYPOTHESIS, not yet measured:** these draws are correct and the guest really
does draw over half its geometry with an env/prim program, in which case
flatness comes from candidate 1 on the OTHER 46%. The distinguishing
measurement is the raw-program histogram added in this branch
(`census::note_wire` / `program_histogram`), which keeps the `(low, high)`
`SetCombine` words themselves so the dominant program can be hand-decoded
from the wire layout rather than inferred from margins. That run has not
been made yet.

## RESOLVED: the program histogram settles it. Candidate 2 is refuted.

**Status: CONFIRMED**, second run, same script and stack, with the raw
`(low, high)` histogram and the cycle-mode breakdown added. Two consecutive
ticks, stable.

```
[fn64-combiner]   passes: one_cycle=30045 two_cycle_first=84978 two_cycle_second=84977
[fn64-combiner]   distinct programs = 10, top 8 by count:
[fn64-combiner]     0xfc15fea3 0xf00ff23f x73925
[fn64-combiner]     0xfcffffff 0xfffdf6fb x12829
[fn64-combiner]     0xfc5196a3 0x112cfe7f x10601
[fn64-combiner]     0xfc45fea3 0xf00ff83f x7762
[fn64-combiner]     0xfcffb3ff 0xff64fe7f x3022
[fn64-combiner]     0xfc1596a3 0xf0fffe38 x2423
[fn64-combiner]     0xfc309661 0x552eff7f x2304
[fn64-combiner]     0xfc30b261 0xff67ffff x882
```

**The capture contains ten distinct combiner programs, and
most draws are TWO-cycle** (`two_cycle_first` and `two_cycle_second` are
equal, as they must be, and together outnumber `one_cycle` nearly 6:1).

Hand-decoding the dominant program `0xfc15fea3 / 0xf00ff23f` (73,925 draws,
~64% of the window) from the gbi.h bit positions:

| pass | rgb | alpha |
|---|---|---|
| cycle 0 | `(Texel0 - Zero) * ShadeAlpha + Zero` | `(Zero - Zero)*Zero + Texel0` |
| cycle 1 | `(Environment - Combined) * Primitive + Combined` | `(Combined - Zero)*Primitive + Zero` |

That is **texture modulated by shade alpha, then fog-lerped toward the
environment colour by the primitive fraction** -- the standard N64 fogged
texture combiner. The texture is sampled and used.

### The earlier reading was mine, and it was wrong

The per-slot tally in the previous section reported "54.1% of textured draws
read no Texel input", and flagged an exact `A.Environment == C.Primitive`
coincidence. Both observations were real. The **inference** was wrong: those
are the CYCLE-1 fog passes of two-cycle programs whose cycle-0 pass sampled
the texture. 37,727 of the 47,596 "ignores" notes in the first run -- 79% --
are the second pass of exactly three programs whose first pass reads
`Texel0`.

Four per-slot marginals cannot distinguish "a program that ignores the
texel" from "the second pass of a program that did not", which is precisely
the joint-vs-marginal gap the histogram was added to close. Recorded rather
than quietly corrected, because the marginal-only tally was convincing and
would have sent a fix lane at the combiner decode, which is not defective.

The census now counts only the first evaluated pass for this ratio, and
`the_wm2000_fog_program_samples_the_texture_in_its_first_cycle` pins the
ROM's real program against hand-derived expectations.

### Verdict on the card's two candidates

- **Candidate 2 (the combiner discards the texel): REFUTED.** The dominant
  program samples `Texel0` in cycle 0 and carries it through `Combined`.
- **Candidate 1 (a wrong-but-valid sampled texel) is the surviving
  candidate**, now by elimination as well as by the prior lane's evidence.

### The strongest lead for candidate 1, NOT yet measured

**Status: HYPOTHESIS.** The dominant program modulates the texel by
`ShadeAlpha`, and multiplies the result by nothing else. So the drawn colour
is `texel.rgb * shade.a`, fogged. Two ways that renders flat:

1. **A wrong texel**, the card's candidate 1 proper.
2. **A wrong `ShadeAlpha`.** If the interpolated shade alpha were near a
   constant, every pixel of a triangle would take one scaled copy of its
   texel -- which is what "flat" looks like -- even with a perfectly correct
   sample. Nothing in this card measured shade alpha, and it is the second
   multiplicand of the program 64% of draws use.

## MEASURED, and it refutes candidate 1 too: the texel is NOT constant

**Status: CONFIRMED.** Third run, same script and stack, with the per-pixel
histograms. 35,141,022 drawn pixels in one tick:

```
[fn64-combiner]   TEXTURED draws: color reads Texel* = 52114, ignores Texel* = 9896
[fn64-combiner]   texel luma /16 (pixels=35141022): 0:4223419 16:3465814 32:3519217
  48:590388 64:1615920 80:2451609 96:4493175 112:3611297 128:5475595 144:2081631
  160:2171107 176:545283 192:448160 208:334372 224:37197 240:76838
[fn64-combiner]   shade alpha /16 (pixels=35141022): 64:325441 80:335495 96:363971
  112:394935 128:4386568 144:3617304 160:3622402 176:3786463 192:3773787
  208:3571048 224:3584695 240:7378913
```

- **Texel luma occupies all 16 buckets.** The largest holds 15.6% of pixels
  and the top two together only 28.4%. This is a broad, populated
  distribution -- exactly what sampling real texture data looks like.
- **Shade alpha occupies 12 of 16 buckets**, 96% of pixels at or above 128
  and none below 64. Varied, and in the range a lighting term lives in.

`docs/rt64/RT64-WM2000-INMATCH-GAPS.md` set the decision rule for this
measurement in advance: "A texel histogram with one or two distinct values
indicts (1); a varied texel histogram with a flat output indicts (2)." The
histogram has sixteen populated values. **By that rule candidate 1 is
refuted**, and candidate 2 was already refuted by the program histogram
above.

Note also the corrected ratio in the same tick: **52,114 textured draws
consult a Texel input against 9,896 that do not -- 84%**, where the
uncorrected metric had reported 46%. That is the two-cycle fix from the
previous section showing up in the number it was distorting.

## Where this leaves the card

The first two measurements aggregate over a frame.

| candidate | verdict | evidence |
|---|---|---|
| Combiner never selects `Texel0` | **REFUTED** | dominant program is `Texel0 * ShadeAlpha` then fog; 84% of textured draws read a Texel input |
| Sampled texel is wrong-but-valid (constant/aliased) | **REFUTED** | texel luma occupies all 16 buckets, largest 15.6% |

**So the renderer is sampling varied texels, selecting them in the combiner,
modulating them by a varied shade alpha, and fogging the result -- and the
models still look flat.** The defect is therefore NOT in the combiner and
NOT in whether the sampler returns varying data. It is somewhere that this
card's instruments cannot see, and the honest statement is that this card
narrowed the search rather than closing it.

### What the evidence now points at, all HYPOTHESIS

1. **The texel varies, but does it vary in the RIGHT PLACE?** A histogram is
   blind to spatial arrangement: a texture sampled with wrong coordinates
   produces an identically varied histogram and a smeared or single-colour
   *triangle*. This is the largest remaining gap, and it is not expensive to
   close -- a per-triangle count of DISTINCT texels would separate "varied
   across the frame" from "varied within each triangle". The present
   histogram cannot, and should not be read as if it could.
2. **Are the coordinate units consistent?** The perspective divide used a
   scale of 1024. Check the units expected by the sampler.
3. **The observation itself deserves re-checking.** "Every model renders
   flat" was an eyeball reading of a moving window. The census says the
   pixels being written are varied. Both can be true if the variation is
   spatially wrong -- but it is also worth confirming what is on screen with
   the same rigour applied to the counters.

## THE DEFECT, MEASURED: 87% of textured triangles sample exactly ONE texel

**Status: CONFIRMED.** Fourth run, same script and stack, with the
per-triangle distinct-texel count. Three consecutive ticks:

```
[fn64-combiner]   distinct texels per triangle (triangles=50494):  1:44657 2:4821  3-4:315  5-8:693  9-16:8
[fn64-combiner]   distinct texels per triangle (triangles=99607):  1:87115 2:10859 3-4:606  5-8:1019 9-16:8
[fn64-combiner]   distinct texels per triangle (triangles=148740): 1:129443 2:16499 3-4:1183 5-8:1601 9-16:14
```

**87.0% of textured triangles read exactly one distinct texel across their
entire span**, and the ratio is stable across all three ticks. **No triangle
in 148,740 exceeded 16 distinct texels.** For comparison, a correctly
textured wrestler polygon covering a few hundred pixels of a 32x32 texture
should read hundreds of distinct texels.

**This is the flat shading, measured directly at the sampler.** The models
are not flat because the combiner discards the texel, and not because the
sampler returns a constant -- they are flat because each triangle samples
one texel and paints its whole span with it.

### Why every earlier instrument missed it, and why that is the lesson

The whole-frame luma histogram in the previous section is *completely
consistent with this*: 87% of triangles each reading a DIFFERENT single
texel produces a broad, healthy-looking sixteen-bucket distribution over the
frame. Both facts are true at once, and only the per-triangle count
separates them.

That is the general trap, stated plainly: **an aggregate histogram cannot
answer a per-primitive question.** The frame-wide texel histogram was
proposed in `docs/rt64/RT64-WM2000-INMATCH-GAPS.md` as the measurement that would
"indict (1) or (2)", and taken at face value it refuted BOTH candidates and
would have closed the investigation with no defect found. The measurement
was not wrong; the inference drawn from its shape was, in exactly the way
this repo's own traps document warns about aggregates. The distinct-texel
count is one extra `HashSet` in the same loop and it is unambiguous.

So the earlier section's "candidate 1 REFUTED" stands only in its narrow
sense -- the sampler does not return one constant value frame-wide -- and
must NOT be read as "the sampled texel is fine". Candidate 1 is alive in its
per-triangle form, and this is it.

### Where the fault must be

The texel is chosen by `(s, t)` from
`triangle_span::texture_coordinates_s10_5`. One texel per triangle means
those coordinates are effectively constant within a triangle, which points
at either:

1. **The coordinate derivation** -- the S/T/W planes, their per-pixel
   evaluation, or the perspective divide in
   `crates/fn64-render-wgpu/src/raw_dpc/triangle_span.rs:519`.
2. **The addressing** -- `tmem/sample.rs`'s shift/mask/mirror/clamp folding
   a varying coordinate onto one texel.

These live in different files, and the S/T-spread census committed on this
branch tells them apart: if the requested coordinates span many texels and
one texel comes back, the fault is addressing; if the coordinates themselves
barely move across the span, it is the derivation.

## Perspective scale in the current fixture

Pinned MIT RT64 (`f0728a2`, `src/gbi/rt64_gbi_rdp.cpp:523-530`) multiplies
each vertex texture coordinate divided by W by 1024. Expressing that
texel scale in the five-fractional-bit units returned by fn64's
`texture_coordinates_s10_5` gives `1024 * 32 = 32768`. This checks units
only. It does not establish the rounding or interpolation used by silicon.

## THE FIX, MEASURED ON THE ROM

`PERSPECTIVE_TEXEL_SCALE` 1024.0 -> 32768.0
(`crates/fn64-render-wgpu/src/raw_dpc/triangle_span.rs`).

**Status: CONFIRMED.** Sixth run, same script, same stack, same census,
same tick size. Directly comparable to the fifth run above.

| measurement, at the 99,607-triangle tick | before | after |
|---|---|---|
| triangles sampling exactly **1** distinct texel | 87,115 (**87.5%**) | 11,987 (**12.0%**) |
| triangles sampling 5-8 distinct texels | 1,019 (1.0%) | 35,564 (35.7%) |
| triangles sampling 9-16 | 8 (0.008%) | 21,106 (21.2%) |
| triangles sampling 17-64 | 0 | 163 |
| S spread of **zero** whole texels | 36,341 (**72.2%**) | 3,469 (**3.5%**) |
| S spread of 17-64 texels | 145 (0.3%) | 22,323 (22.4%) |

```
before: distinct texels per triangle (triangles=99607): 1:87115 2:10859 3-4:606 5-8:1019 9-16:8
after:  distinct texels per triangle (triangles=99607): 1:11987 2:7690 3-4:23097 5-8:35564 9-16:21106 17-64:163
```

**A 7.3x reduction in one-texel triangles, and a 20x reduction in
zero-spread ones.** The distribution moved from a spike at "1" to a broad
population centred on 5-8 distinct texels per triangle, which is what
sampling a real texture across a small polygon looks like.

Small triangles remain in the sample. A triangle covering a sub-texel
footprint is *entitled* to one distinct texel. The measured S spread agrees
-- 3.5% of triangles still span under one whole texel, and those are the
same primitives.

### What is claimed, and what is not

The census shows that after the change more triangles sample several
distinct texels. It does not validate the perspective divide on silicon.

**NOT claimed:** that a frame now "looks right". No frame was captured under
this card -- the shell's screenshot is an F2 keypress in an interactive
window and this lane ran headless. An owner running `scripts/play-wm2000.sh`
can confirm or refute the visual result in seconds, and that check is worth
doing before anyone treats the symptom as closed. The honest statement is
that the per-triangle texel variation is fixed; whether every remaining
artifact (the horizontal colour bands, the blocky glyphs) shares this cause
is untested, and the bands in particular have a documented alternative
explanation in the harness traps (a framebuffer read at the wrong stride).

### Suite counts

- `cargo nextest run --workspace --offline`: **8679 passed, 13 skipped**
  (baseline 8673/13; +6 are this branch's new tests).
- `cargo nextest run -p fn64-render-wgpu --features host-gpu-tests
  --offline`: **4914 passed, 3 skipped** (baseline 4908/3; same +6).

### The two circular fixtures this fix exposed

`rdp_harness/tests.rs`'s `perspective_s_for` derived its expected S plane by
inverting fn64's own `1024`, so both perspective fixtures asserted the
implementation against itself. Changing the scale exposed this circular
dependency. The fixture changes from that investigation cannot serve as
independent hardware evidence.

This is the checklist's "derive expectations BY HAND from the wire layout,
never from the code under test", failing in the wild. A test that inverts
the constant under test cannot detect a wrong constant, and both of these
had detailed, confident doc comments.

### Mutation results

| mutant | outcome |
|---|---|
| `PERSPECTIVE_TEXEL_SCALE` -> 1024.0 (the original bug) | **killed**, 3 tests |
| `PERSPECTIVE_TEXEL_SCALE` -> 16384.0 (half) | **killed**, 5 tests |
| KEPT ARM: `PLANE_TO_TEXEL` 2^21 -> 2^16 | **killed**, 5 tests |
| KEPT ARM: `unsigned_abs().max(1)` -> `max(1)` | **killed**, 1 test |
| KEPT ARM: `saturate_s10_5` NaN `return 0` -> `return 1` | **SURVIVED** |

The surviving mutant is recorded in the code rather than papered over: the
NaN arm is unreachable from this crate, because `texture_coordinates_s10_5`
floors its denominator at 1, so no fixture can currently reach it. It is
kept for a future caller without that guarantee, and its doc now says
plainly that it is untested.

The new scale test uses `S/W = 0.25` rather than `1.0` deliberately: at a
unit ratio the correct answer 32768 saturates the `i16` return to 32767
under both the right scale and several wrong ones, so a unit-ratio fixture
could not distinguish them.
