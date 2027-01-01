# fn64-render-wgpu

`fn64-render-wgpu` implements the Rust raw-DPC renderer, with CPU raster
execution and admitted task-scoped compute batches. The diagnostic GPU
triangle pipeline lives in [`targets/triangle_pipeline/`](src/targets/triangle_pipeline/mod.rs).
Production VI scanout lives in [`vi_scanout.rs`](src/vi_scanout.rs). These paths
superseded the retired M3 synthetic device, native fill, and VI fixtures.
Host-GPU tests run under `--features host-gpu-tests` (for example via
`scripts/guarded-cargo-test.zsh -p fn64-render-wgpu --features host-gpu-tests`),
where `NoAdapter` is unsupported-host evidence rather than a skipped or passing
GPU claim.

`compute_triangle_hot_color` (along with the compute probe, presentation
triangle, and `GpuComposer` pipelines) compiles lazily on first use via
`OnceLock` rather than at device creation, and host-replay batches compile
their deduplicated missing pipelines in parallel on non-Metal backends (while
Metal retains per-module batch prewarming on the calling thread). Its event
loop visits triangles and checkpoints in order for both pixels of a packed
word. Each triangle calls the pixel helper once per valid halfword. Vector
operations keep dynamic channel writes out of this loop (#285). The Naga test
checks the generated HLSL for shader models 5.0 and 5.1. Only a Windows run
with FXC can qualify that compiler.

## Crate interface

The shell and other hosts drive rendering through `WgpuBackend`, `WgpuKnobs`,
and the presentation controls. The `conformance-runner` feature exposes the
adapterless `conformance` module. The crate also exports the wire types and
decoders shared with `fn64-rt64-characterization`. Raster, target, and TMEM
implementation details stay inside the backend.

The production `PlanCollector` snapshots draw state at each command's stream
position, starting from durable RDP carry-in. State-ordering and sealed-plan
tests use that collector, including the fixture that submits the captured
draw to the host GPU.

## Characterization-only RT64 portfolio

The RT64 literal-port portfolio -- 59 `rt64_*` modules plus the five unwired
companions `color_converter`, `color_hlsli`, `depth_encode`, `fbcommon`, and
`texture_lod` -- lives in the sibling crate `fn64-rt64-characterization`.
Task 4.6 of `docs/plans/CLEANUP-2026-09.md` moved it there; it used to sit in
this crate's `src/` behind `cfg(any(test, feature = "rt64-port-characterization"))`.

The move makes inertness structural rather than a per-module `cfg` that has to
be re-applied correctly every time. `fn64-rt64-characterization` depends on
this crate; this crate does not depend on it. A port therefore cannot reach a
production draw path even if it is `pub`, and no characterization code enters
this crate's `cargo test` compile surface at all.
`scripts/lint-rt64-ports-inert.py` enforces both halves: nothing may depend on
the portfolio crate, and no unlisted `rt64_*` module may reappear here.

Three ports deliberately stay in this crate, listed with their reasons in
`characterization_gate_tests::WIRED` and in the lint's `DELIBERATELY_WIRED`:

- `rt64_gbi_rdp_decode` -- production raw-DPC `SetScissor` decoding consumes
  its typed result. The only port that reaches a rendered frame.
- `rt64_blender_analysis` and `rt64_vi_registers` -- consumed by *this
  crate's own* tests (`targets/texrect.rs` and `vi_scanout` respectively).
  The blender port additionally exports `blend_cycle_count` for the
  portfolio's blender emulation. The other blender-analysis functions
  compile for unit tests.

`rt64_vi_registers` is a `pub(crate) mod`: its ported register model is
compiled only under `cfg(test)`, and exactly four symbols cross the crate
boundary, re-exported by name at the crate root
(`VI_STATUS_TYPE_{BLANK,RESERVED,16_BIT,32_BIT}`) for the portfolio's VI
timing characterization. The `ViField` bitfield machinery and the nine
register sub-modules stay private to this crate.

The default-off `rt64-port-characterization` feature is retained, now with a
single user: the six `rt64_gbi_rdp_decode` decoders that have no production
consumer (`decode_set_convert`, `decode_set_key_r`, ...) stay behind it while
`decode_set_scissor` does not.

```text
cargo check -p fn64-render-wgpu --features rt64-port-characterization
cargo test -p fn64-rt64-characterization
```

Dead-code diagnostics in that explicit feature build remain useful evidence
that a decoder has not acquired a production consumer; the feature is not a
shipping-admission mechanism and adds no public API.

## WM2000 task-batch production path

### Physical hidden coverage

RGBA16 coverage is physical RDRAM state associated with each visible
halfword, not metadata owned solely by a color-target key. The target registry
therefore retains a page-local, copy-on-write hidden-coverage sidecar alongside
resident visible bytes. Full and sparse publications validate coverage counts,
visible coverage-bit agreement, physical ranges, and fragment cardinality
before either state can change. Unknown coverage cells do not invent hidden
bits, and RGBA32 writes refresh only markers that already correspond to a
visible physical halfword. An RGBA32 pixel's alpha byte stores the coverage in
its top three bits beside five bits of alpha, as `fn64-render-reference`'s
writeback does (`backend/framebuffer_io.rs`), so every fragment write keeps
the visible coverage and the sidecar in agreement. A blender memory read
decodes the same byte the way the reference's `read_color_image` does: the
low five bits expand to alpha and the top three give the stored coverage.

Sparse checkpoints retain exact visible fragments and their corresponding
coverage fragments, preserving unknown cells while later commands continue
mutating the private accumulator. Publication moves the
resident visible and coverage buffers into the candidate, applies the sealed
fragments once, and installs the successor only after all fallible validation
has completed. This lifecycle support does not itself enable a new raster
route; CPU row-bin admission and non-RDP writers require their own typed
integration and differential evidence.

The CPU fragment terminal uses the per-pixel coverage count to resolve
`FORCE_BL=0`, `AA_EN=1`, `IM_RD=1`, `B=FramebufferAlpha`, and `CVG_DST_SAVE`
on combined fills, texture rectangles, and raw triangles. Each RGBA16
pixel stores `count - 1` across halfword bit 0 and two hidden bits. A fresh
CPU seed replicates the visible bit into both hidden bits. A prior draw's
exact count survives target switches, readback and restore through the
existing physical hidden pages (`SavedRdpMemory`, renderer format 1).
The CPU terminals update the plane even when only hidden bits change.
With `IM_RD` enabled, `AA_EN` and no `FORCE_BL`, blending runs when incoming
and destination counts sum to at most eight. See Programming Manual
15.5.6, paraLLEl-RDP `coverage.h` and `cross_backend_differential_hidden_coverage_blend`.

Signed texture-rectangle origins are clipped at the screen boundary.
Skipped columns and rows advance the original texture coordinates before
field selection. `negative_origin_copy_matches_reference_after_field_scissor`
compares both orientations at the raster boundary, where a signed origin
can be expressed. Raw command screen coordinates are unsigned.

Fill and texture rectangles use the same clipped row bounds and field
stride in the raw-DPC journal and CPU rasterizer. As in the reference
rasterizer, Fill and combined cycles test pixel centres against the
scissor, while Copy truncates its edges. Field modes 2 and 3 write
only even and odd screen rows respectively. When a color target aliases
depth, raw-DPC publication and task shadows overlay the declared byte
ranges so skipped rows retain earlier depth updates. GPU tile compute
defers these field draws to the CPU. See [D35](../../docs/rt64/RT64-LANE-DIVERGENCES.md#d35--rectangle-scissoring-399)
for the comparison limits.

Brand-new
`ColorTargetKey`s without a resident predecessor emit at most one
`RdramResource::ColorFramebuffer` guest-RDRAM seed read across partial
`CycleType::Fill` fills, `OneCycle`/`TwoCycle` combined fills,
`TextureRectangle` (with positive target height), and `RawTriangle` draws, with
zero seed-read overhead for targets already resident in `ColorTargetRegistry`,
written by an earlier member of the same `plan_raw_dpc_task_batch`, or first
cleared by a full-extent `CycleType::Fill` fill. A full clear that replaces
only part of an overlapping resident requests a seed to synchronize the
older target's remaining bytes. Task batches with such aliases materialize
GPU writes before publication because guest reads precede the whole batch.

Raw-DPC triangles use the scissor latched at each draw for both the
declared guest writes and CPU coverage. The CPU clips individual samples
and respects field parity, including on short targets. The tile compute
path defers fractional and field scissors to the CPU. The separate
compute replacement requires an unclipped target
([D34](../../docs/rt64/RT64-LANE-DIVERGENCES.md#d34--raw-triangle-scissoring--cpu-converged-391)).

With triangle AA disabled, only a mask containing sample zero admits a
fragment. With AA enabled any covered sample admits it. In both cases the
coverage calculation keeps the complete clipped mask. This follows the MIT
paraLLEl-RDP [shade_pixel](https://github.com/Themaister/parallel-rdp/blob/master/parallel-rdp/shaders/shading.h)
and [compute_coverage](https://github.com/Themaister/parallel-rdp/blob/master/parallel-rdp/shaders/coverage.h)
rules. It gives adjacent translucent triangles one owner per non-AA pixel.

`ColorTargetFormat::Index8` stores one intensity byte per pixel for every
8-bit color image (Programming Manual ch. 15, Fig. 15.5.4). As in
`fn64-render-reference`'s `raster/draw.rs` and `backend/framebuffer_io.rs`,
fill cycle selects the big-endian fill register byte at `x % 4`, measured
from the target's left edge. Combined draws store red and read intensity
as opaque grayscale. Each packet or target switch imports full coverage.
Publication refreshes existing RGBA16 hidden-coverage markers while
preserving their hidden bits, including sparse single-byte writes.
The CPU rasterizer owns these intermediate surfaces. GPU tile raster,
HD geometry draws, direct VI scanout and V1 visual snapshots require RGBA.
Copy-cycle texture rectangles into 8-bit targets remain a lane gap. The
reference copies the packed byte after source alpha comparison, which
the decoded color path cannot substitute for packed IA8.

`ColorTargetRegistry` is a cache over guest RDRAM, since any RDRAM address
can be a color image. At or above `COLOR_TARGET_REGISTRY_CAPACITY` (6)
residents a new disjoint key evicts the least recently installed
resident whose bytes RDRAM already holds and that the current transaction does
not write, so the evicted key's next write seeds from RDRAM at a generation
above the retired watermark. A transaction whose own targets hold every
resident installs past that count; its targets never overlap, so installed
RDRAM bounds them. The larger set persists until overlapping installs or
invalidation remove residents. `TargetError::RegistryFull` remains only for a full registry
whose unpinned residents are ahead of RDRAM under
`DpcReadbackMode::DeferredGpuResident`.

### Host-resolution replay

`production/presentation_geometry/replay.rs` keeps, per color target, the guest
image its current scene began on plus every draw since. `host_draw.rs` turns
that history into fixtures and
`shaders/presentation_host_fragment.wgsl` rasters them at the chosen scale.
The guest raster never reads the result.

- **Submission lifetime.** The worker publishes a resident texture for ordered
  sampling on the same queue. Fresh and cached rasters attach an
  `on_submitted_work_done` callback to the compose encoder. Even a raster
  refused after submission must retire before the next field. The worker
  pumps callbacks with `PollType::Poll` and sleeps outside the device lock
  that window presentation needs. Pending fields coalesce during this time.
  A callback timeout closes the worker for the lifetime of that control.
  The shell continues with native fields.
- **Incremental replay.** The worker keeps the two most recently used banks
  within a 384 MiB attachment budget, including the active bank. RGBA8 and
  Depth32Float cost 8 bytes per scaled pixel plus 32 bytes with 4× MSAA.
  Status, uploads and compose outputs remain separate. A bank can continue
  only with the same target, settings and scene epoch, seed allocation and
  append-only history identity. A scene cut or replacement mints a new
  identity. Skipping a queued job leaves its draws in the next suffix.
  A partial CPU overlay forces fresh replay and prevents continuation from
  that field. The previous submission still retires before the next job.
- **Shared edges.** Quarter-pixel snapping uses one tolerance per target
  height. Two triangles with the same endpoints make the same decision
  even when their third vertices give them different heights.
- **Packed RGBA16 fills.** Host replay divides the integer framebuffer X
  coordinate by the presentation scale. The resulting guest column selects
  the high halfword on even columns and the low halfword on odd columns,
  so all MSAA samples in a pixel use the same fill color.
- **Direct scanout.** A VI center inside the replay target uses edge-clamped
  geometry taps. Beyond its right or bottom boundary the entire scaled pixel
  comes from the native VI image. A disjoint axis still refuses replay.
  Native Match requires every center to be inside. Direct also admits the
  interlaced layout where VI_WIDTH is twice the physical width, field zero
  starts one row in and field one two rows in (plus an even vertical crop).
  This lane requires row-aligned origins and all vertical centers in bounds.
  Compose taps and guest-byte comparison walk the same alternate rows.
  Other doubled-stride layouts stay native as a presentation lane limit.

- **Depth.** A fill of a Z image starts a depth history and later depth writes
  extend it. A target that binds the Z image replays the depth it lacks with
  color masked. Compare modes map to four fixed-function tests; decal uses a
  depth bias in place of `DeltaZ`.
- **Blending.** Every blender program reduces to `X + k * memory`, so one
  fixed-function blend state covers them all in one render pass. The `A` input
  is truncated to five bits, as in the RDP.
- **Scenes.** After a field is presented, the first draw marks where the next
  scene may begin. A draw against freshly cleared depth cuts there, which keeps
  a background drawn before the depth clear.
- **Guest-painted pixels.** A packet's captured framebuffer seed replaces the
  history when it differs from the last published image.
- **1× fallback.** A field stays native when the RDP drew nothing into it, when
  its bytes no longer match guest RDRAM, or when a step can't be represented:
  YUV texels, draws in fill mode, partial fills with two different halfwords,
  combined fills that read texels or depth, draws into 8-bit targets, depth
  with no known clear, or more than 16,384 triangles in one color or depth
  history. At most 8 color and 16 depth histories are kept, least recent out
  first.
  `FN64_GEOMETRY_TRACE` records each refusal and lost history. These are lane
  limits, not reference refusals.

The trace retains the original seven value columns. `ViStatus` carries status
and the field bit. `Candidate` records base, exclusive end, physical width,
height, bytes per pixel, rejection mask and generation. Mask bits 0–3 mark
an origin before the base, an origin at or beyond the end, unsupported stride
and excessive extent. Bit 4 plus the `detail::ScanoutRejection` discriminant
marks the first failed mapping check. `Raster.v1` distinguishes full (0),
unchanged (1) and appended (2) work. Producer rows use `v0..v3` for the
submission digest in big-endian words and `v4` for the target base when
available. `Prepared`, `MissingPlan`, `EmptyPlan`, `StalePlan`, `MissingInput`,
`NoColorTarget`, `Nonresident` and `Unprepared` describe the packet path.
`GenerationGap`, `ChangedBackground`, `OverlappingWrite` and `LostStep`
explain history loss or reseeding. `Published` adds generation and operation
count in `v5` and `v6`.

Interlaced scissors draw every line, and noise is per guest pixel
(`docs/HARDWARE-AMBIGUITY.md` entry 11).

### Combiner `NOISE`, `G_AC_DITHER` and combined-fill texels

The per-draw CPU executors (raw triangle, texture rectangle, combined
`FillRectangle`) evaluate combiner `NOISE` per fragment from
`targets::fragment::FragmentNoise`, a stateless hash of the draw's seed (its
command ordinal in the packet salted with the destination target's
generation) and the pixel position; the prepared
combiner carries a `Noise` operand and takes the value per pixel. It is fn64
policy, not the silicon generator (`docs/HARDWARE-AMBIGUITY.md` entry 11),
and each draw counts the `Unmodeled` diag `rdp.combiner_noise_policy`. The
GPU tile raster, its CPU twin and HLE decline a `NOISE` program
(`RdpRasterError::UnsupportedCombinerNoise`). The host-resolution replay
draws it with a noise value of its own. A combined `FillRectangle`
reads the zero texel for `TEXEL0` and `TEXEL1` alike, counted as
`rdp.fill_rect_texel_zero` (entry 12).

`G_AC_DITHER` compares a fragment's alpha against the same per-fragment
byte (`targets::fragment::DitherSample`, `alpha * 256 > byte * 255`) on
those three executors, each draw counting `rdp.alpha_compare_dither_policy`
(entry 13). The host-resolution replay compares against its own noise, the
diagnostic GPU triangle draw refuses it by name, and the batch raster lanes keep
`NoiseThresholdUnavailable`.

### Depth-buffered raw triangles and durable `SetZImage`

The production CPU raw-triangle path admits all eight RDP triangle opcodes
(`0x08..=0x0f`), including the four depth-bearing forms (`0x09`, `0x0b`,
`0x0d`, `0x0f`), and tracks `SetZImage` (`0x3e`) durably across raw-DPC
packets and task batches via `RdpState` and `RdpStateCommand::SetZImage`.
Per-pixel `G_ZS_PIXEL` depth evaluates the Q16.16 `(z, dzdx, dzde, dzdy)`
plane through `AttributeSpanRow` into the 18-bit unsigned 15.3 working Z
domain alongside `DeltaZ = |dzdx| + |dzdy|`, while `G_ZS_PRIM` uses staged
`SetPrimDepth`. Depth comparison dispatches through
`depth_mode::depth_mode_decision` across all four `ZMODE_*` modes
(`Opaque`, `Interpenetrating`, `Translucent`, `Decal`) with `IM_RD`
coverage-wrap awareness; passing `Z_UPD` fragments quantize and store
`(encode_z, encode_delta_z)` into a page-local, copy-on-write
`RdramDepthBuffers` sidecar on `ColorTargetRegistry`.

The depth sidecar stays coherent with `FillRectangle` and color writes that
target the `SetZImage` physical address (unpacking 16-bit big-endian RDRAM
depth halfwords via `decode_z` + 2-bit stored DeltaZ exponent, including
partial-rectangle clears and in-packet `prior_targets` clears) and
propagates across multi-run `execute_raw_dpc_task_batch` segments as well as
`publish_raw_dpc`.

**Explicit nonclaims:**
- `Z_UPD` writes update the renderer-owned `RdramDepthBuffers` sidecar and
  are not yet declared as `ResourceJournal` guest RDRAM writes, so guest CPU
  readback of Z-buffer RDRAM bytes after `Z_UPD` — and seeding non-zero Z
  buffers initialized solely by guest CPU/DMA rather than an RDP fill — are
  not wired.
- `DepthMode::Interpenetrating` (`ZMODE_INTER`) with a coverage wrap takes the
  opaque wrap rule (strict in front). A wrapping fragment that is in front and
  depth-correlated (`farther`) needs the hardware's interpenetration coverage
  adjustment, which no public source specifies; it is written with its
  coverage unadjusted and counts an `Unmodeled`
  `rdp.zmode_inter_cvg_unadjusted` diag (`docs/HARDWARE-AMBIGUITY.md` entry 9).
  `fn64-render-reference` does the same.
- The diagnostic GPU triangle snapshot carries destination RGB. It can
  evaluate `B = FramebufferAlpha` with `IM_RD` clear (full coverage).
  With `IM_RD` enabled the diagnostic still reports
  `WgpuRawDpcExecutionError::BlendRequiresFramebuffer` because the snapshot
  has no physical hidden bits. The production rasterizer reads those bits.
- `Z_CMP`/`Z_UPD` draws without a bound `SetZImage` (`0x3e`) fail loudly with
  `DepthDrawWithoutZImage`. Draws in one packet that reach the same
  `SetZImage` address under different color-image extents share its Z cells
  linearly, as RDRAM does and as `fn64-render-reference` does: each indexes
  them with its own width. The backing image keeps the widest linear range
  across packet boundaries, including cells beyond a narrower draw or
  a color target shortened by the end of RDRAM (#403). The first depth
  draw without a matching RGBA16 target captures the resident Z halfwords
  at command completion. Wider views capture the additional cells. RDP
  writes take precedence over this guest baseline. SP DMA overwrites
  invalidate the affected cells even when no GPU readback is pending, so
  a subsequent draw observes a DMA clear (#1361). As in the reference
  renderer, non-RDP halfword writes replicate bit zero into the two
  hidden bits (Programming Manual 15.5.6).
  A change of view materializes pending GPU depth writes before CPU raster
  so that a cached GPU attachment at another width cannot supply stale Z.
  A task batch can consume a deferred clear or Z draw before its producer
  publishes. Publication applies those readbacks in packet order, before
  the consuming draw, and keeps guest writeback pending until RDRAM sync.
  Within a batch, overlapping color and depth writes merge on the CPU.
  A partial clear beyond a short view extends the durable depth image.
  See `fn64-render-reference/src/backend/framebuffer_io.rs` functions
  `load_rdp_depth_image` and `commit_rdp_depth_image` and the Programming
  Manual chapter 16, “Z Image Format”.

### Multi-tile `TextureRectangle` (`Texel1` / `Texel1Alpha`) and S10.5 modular texcoord wrap

The production CPU `TextureRectangle` / `TextureRectangleFlip` path
(`production/convert.rs`, `targets/fragment/shading.rs`,
`targets/texrect/{geometry,execute}.rs`, and `combiner.rs`) admits
`ColorInput::Texel1`, `ColorInput::Texel1Alpha`, and `AlphaInput::Texel1` on
non-LOD (`G_TL_TILE`) draws in both `OneCycle` and `TwoCycle`, binding and
sampling `tile1 = (tile_index + 1) & 7` with its own tile descriptor,
TLUT/palette configuration, filter mode, clamp/mirror/mask state, and
`low_t`-derived `TmemFirstRowParity` whenever an evaluated combiner slice
references `tile1` (including two-cycle pass-1 wire `Texel0`/`Texel0Alpha`
under RT64's cycle-1 `TEXEL0`/`TEXEL1` swap).

With `G_TL_LOD`, the command supplies a base tile and no maximum mip field
(reference decoder `gbi/stream.rs`, `G_TEXRECT`). The integer LOD stage
(MIT paraLLEl-RDP `388d70f5`, `texture.h` `compute_lod_2cycle`) therefore
uses maximum level zero. Clamp and sharpen select the base for both inputs.
Detail selects the base and its wrapped successor during magnification,
and the successor twice otherwise. A fractional step can straddle the
magnification threshold. For example, `dsdx = 1023` advances by 31 S10.5
units once and 32 units 31 times in each 32-pixel period. The CPU compares
each pixel's quantized coordinates with its horizontal and vertical
neighbors whenever those steps can select different pairs. GPU compute
requires an invariant selection and a single sampler. Copy always uses the
base. An undefined selected tile reads power-on state and counts
`rdp.tile_unset`.

`TexrectDraw` retains exact `i32` S10.5 endpoints (covering
half-open `1024.0` = `32768` endpoints and multi-wrap positive/negative spans),
threads un-quantized wire S5.10 `(dsdx, dtdy)` gradients through production
stepping via Euclidean floor division (`div_euclid`), and wraps modularly per
pixel into signed 16-bit S10.5 (`as i16`), matching `fn64-render-reference`'s
`TextureCoordinateS10_5::from_texels_bounded` (`docs/rt64/RT64-LANE-DIVERGENCES.md`
D30, D31).

**Explicit nonclaims:**
- Tile selection leaves the independent `PRIM_LOD_FRAC` register intact.
  Rectangle combiners selecting computed `LOD_FRACTION` evaluate the same
  level-zero integer LOD stage (constant when invariant across the rectangle,
  per-pixel on both CPU and GPU compute when fractional steps vary it under
  sharpen or detail) whenever `G_TL_LOD` is set or a two-cycle combiner reads
  `LOD_FRACTION`; one-cycle `LOD_FRACTION` reads without `G_TL_LOD` remain
  refused by name.
- Neither `fn64-render-wgpu` (MIT RT64 `rt64_color_combiner.h`) nor
  `fn64-render-reference` models the silicon horizontal next-pixel `TEXEL1`
  pipeline prefetch; both sample `tile1` at the current pixel's `(s, t)`.
- In `TwoCycle` pass 1 (`SecondOfTwoCycles`), `fn64-render-wgpu` preserves
  RT64's and hardware's cycle-1 `TEXEL0`/`TEXEL1` swap (`Texel0` reads `tile1`,
  `Texel1` reads `tile0`), whereas `fn64-render-reference/src/raster/combiner.rs`
  does not swap `texel0`/`texel1` in cycle 1.
- Raw triangles reading tile 1 sample both referenced tiles at the integer
  span latch. Per the reference's `Texture::sample_rdp`, `G_TC_CONV` uses
  point conversion, `G_TC_FILTCONV` converts after the selected filter and
  `G_TC_FILT` keeps the sampled channels. Both inputs use the draw's signed
  `SetConvert` coefficients, including after LOD tile selection. Reserved
  modes still fail by name. See [hardware ambiguity 7](../../docs/HARDWARE-AMBIGUITY.md#7-power-on-setconvertsetkey-registers-and-the-k4k5-scale).
  Dual-tile triangles use the CPU rasterizer. The diagnostic triangle shader
  still binds one texture sample to both inputs.

The rs + wgpu launcher uses transactional raw-DPC task batching by default.
The task-scoped compute raster remains an explicit diagnostic selected with
`FN64_RAW_DPC_TASK_COMPUTE=1`: its continuous attribute evaluator does not yet
implement the RDP's masked scanline latch or exact hidden-coverage publication.
`FN64_RAW_DPC_TASK_BATCH=0` is the task-batch diagnostic opt-out. Exact-range guest-read
payload sharing and one-transaction guest copyback are also default-on;
`FN64_TASK_GUEST_READ_ARENA=0` and `FN64_RENDER_COPYBACK_BATCH=0` retain their
same-binary controls. Sparse checkpoint payload sharing is default-on;
`FN64_RENDER_COPYBACK_PAYLOAD_SHARE=0` rematerializes the sealed fragments for
a same-binary control. `FN64_TASK_BATCH_PHASE_CENSUS=1` splits ABI task setup,
planning/binding, guest capture, staged writes, copyback, and publication.
`FN64_TASK_COMPUTE_CENSUS=1` reports compute/CPU membership and the explicit
color-registry/checkpoint clone clocks.

The production boundary keeps physical addresses and byte lengths in typed
guest units. Conversion to `usize` is owned by the RDRAM allocation/slice
boundary, not repeated in task transport. This distinction is load-bearing:
host indices are not guest addresses, even on a host where `u32 as usize`
happens to preserve the numeric value.

The decoder admits only the eight low no-op variants, fill-cycle Set Other
Modes, Set Color Image, Set Fill Color, whole-pixel Fill Rectangle, and
FullSync. The two non-command bits in the wire opcode are ignored for command
selection, and command stepping uses `fn64-render::raw_rdp_command_width`.
FullSync preserves its unassigned payload bits; the command identity and the
IR-owned completion observation are the admitted semantics.
Unsupported, unknown-width, truncated, and state-invalid commands fail with
workload, stream, chunk, source-byte-offset, and wire-opcode identity. A fill
requires transaction-local fill cycle, color image, and fill color state;
RGBA16/32 row ranges are planned exactly. The input journal must equal the
entire ordered plan, including operation identities. No durable state is
mutated: decode consumes the submitted ticket, and staged state is move-only,
queue-bound, submission-ordinal-bound, and exact-successor-sequence-bound.

M4.1 additionally stages the public Set Texture Image, Set Tile, Set Tile
Size, Load Sync, Load Block, Load Tile, and single-row Load TLUT
forms. Set Texture Image keeps the raw word intact. Both wire decoders use
the low 24 bits as the physical address under the [Set Texture Image
policy](../../docs/HARDWARE-AMBIGUITY.md#set-texture-image-address-width).
Like the reference renderer's `G_SETTIMG`, the command only latches the
register. A load checks the packet layout and the source range before
requesting guest bytes. Block and tile reads include whole-word padding.
Load TLUT reads exactly two bytes per entry. Integer SL and SH select
an inclusive [source span](../../docs/HARDWARE-AMBIGUITY.md#loadtlut-source-span)
of up to 1024 entries. TL and TH must select the same row. Its stride is
the texture image width, so the first byte is at `base + 2 * (TL * width + SL)`.
The destination begins at the tile's TMEM word and wraps across all 512
words. Later entries overwrite earlier ones. CI lookup still addresses
256 entries in the high half. Reversed spans,
fractional coordinates and multiple rows remain unsupported in this lane.

On an 8 MiB system the raw decoder journals a source wholly above installed
memory and within the 24-bit bus as `TmemUnpopulatedSource`. It contributes
its exact address, byte count and transfer order without a guest capture
or command-completion read moment. Execution supplies zeroes under the
[unpopulated TMEM source policy](../../docs/HARDWARE-AMBIGUITY.md#tmem-reads-from-unpopulated-rdram).
A tile can mix backed and unpopulated rows. A single row, block or palette
straddling the boundary still fails. HLE declines unbacked loads to LLE.

M4.2.0 binds each admitted Load Block/Load Tile to two distinct views:
an ordered immutable list of complete 64-bit transfer words, and a canonical
sorted/disjoint union of physical TMEM bytes touched by those words. Each word
retains its exact source-access/offset, defined-source-byte mask, destination
word, DXT or tile-row advance, tile-relative odd-row exchange (LoadBlock's
DXT accumulator starts at row zero whatever TL is; paraLLEl-RDP
`tmem_update.comp` 375-380, 446), and linear or split-bank physical
fragments. The union is the resource-journal effect;
it deliberately deduplicates repeated destinations while the ordered list
does not. Thus a wrapped, overwritten, or differently ordered transfer cannot
borrow another transfer's checked plan merely because it touches the same bytes.

For backed reads the DMA moves whole 64-bit words, so a row's padded tail lands in TMEM as the
adjacent RDRAM bytes the source plan reads (paraLLEl-RDP `rdp_renderer.cpp`
3417-3425, 3445-3448), never invented zeroes. The logical defined-content
masks still cover only the texels the command names; the whole-word effect
coverage includes the tail. A LoadBlock lands only the words whose
destination, relative to the tile base, stays below 512 units (TMEM words,
or slots per split-bank half): paraLLEl-RDP `update_tmem_16` and
`update_tmem_32` gather each unit from the source word that targets it
without wrapping, so a split-bank RGBA32 block's texels past 1,024, or a
strided block's words past the end of TMEM, are dropped rather than written last
(`landed_block_words`). Words a strided block steps over keep their prior
state. A never-written byte stays undefined. The reference traps on
a contributing read and wgpu counts a power-on zero. Wrapped LoadTile rows still land
sequentially, last writer wins, where paraLLEl's per-slot gather would
keep each row's first lap; that divergence is known and unresolved. Texture Image alone owns
source format, size, width, and address even when Set Tile declares another
size. Direct four-bit loads fail loudly because the public guidance requires a
16-bit load form. With a 32-bit RGBA tile, RGBA32 plans use low/high 2 KiB
bank fragments and reject a load base outside low TMEM. Through a non-YUV
16-bit tile both lanes [mirror pairs of DMA words](../../docs/HARDWARE-AMBIGUITY.md#mirrored-32-bit-texture-loads)
for LoadTile and for LoadBlock while T stays zero.
A 16-bit YUV image through a YUV tile uses the same
low/high bank split, but each source word's `U,Y0,V,Y1` bytes send the
chroma pair to the low half and the luma pair to the high half (Manual 13.8
and Figure 13.8.6); other YUV image sizes refuse as a temporary lane gap. Load TLUT does have a
destination contract: its starting destination tile must be in high TMEM
(`tmem >= 256`, admission-gated), and once admitted, M4.3.1c wraps the
running destination word across the full 512-word TMEM domain (word 511's
successor is word 0) rather than staying inside the high half -- an explicit
RT64/reference (`write_tlut`) parity policy, not a proven silicon fact; see
`crates/fn64-render-wgpu/src/tmem/types.rs`'s `project_tlut_full_domain_word`.

Load Tile and Load Block spans follow paraLLEl-RDP's `Renderer::load_tile`
(`rdp_renderer.cpp`, pinned 388d70f, lines 3113-3128). These cases are
hardware no-ops. They decode as `TmemLoadNoOp` and write no TMEM. They leave
the tile size, the armed Load Sync and the resource plan unchanged:

- a Load Tile whose integer high T is below its integer low T;
- a Load Tile whose 12-bit wrapped width `((sh >> 2) - (sl >> 2) + 1) & 0xfff`
  is zero;
- a Load Block whose 12-bit wrapped count `(sh - sl + 1) & 0xfff` is zero or
  above 2048.

Any other inverted S is a real load. Load Tile wraps to a 3074-4095 texel row,
and Load Block wraps to `4097 - (sl - sh)` texels once `sl - sh >= 2049`. Both
read from `sl` onward and write through the usual 512-word TMEM wrap.
paraLLEl-RDP drops loads whose estimated per-line footprint exceeds 2 KiB
when the whole load exceeds 4 KiB ("Pure insanity", lines 3192-3197). That
drop is its implementation limit, not a hardware rule, so this lane does not
mirror it. `fn64-render-reference` applies the same rule (`gbi/tmem.rs`
`load_tile_extent`, `load_block_texel_count`), and the two lanes are diffed by
`rdp_harness` `cross_backend_differential_inverted_tmem_loads_are_hardware_no_ops`.
The rule is in `TileSize::load_tile_extent` and `LoadBlockTexelCount::from_wire`
(`src/tmem/types.rs`).

A wrapped Load Tile can move up to 2,048 words a row for 1,024 rows, so a
transfer's word count and index are `TmemTransferWordCount` and
`TmemTransferWordIndex` (`u32`), not `u16`. Every word is executed in order,
and a later word overwrites an earlier one at the same TMEM address. Load
Block's TL is the whole 12-bit field, an integer row (paraLLEl-RDP
`rdp_device.cpp` 644, `rdp_renderer.cpp` 3288).

`RawDpcResourcePlan::bind_tmem_transfer` returns an immutable checked view. It
revalidates workload, journal, submission, memory layout, source slice,
canonical destination slice, operations, counts, byte totals, and both slice
identities before exposing ordered words. It is deliberately not a consuming
execution capability.

M4.2a separately adds renderer-owned 4 KiB physical TMEM storage, per-byte
validity, per-byte last-touch generation, a durable generation, and the last
published load epoch. `TmemState::load_inputs` remains non-mutating on decode
failures, consumes an armed `LoadSync` epoch when present, and otherwise mints
a strictly newer implicit `TmemLoadEpoch` (`next_load_epoch + 1`, committed by
`commit_load`) so initial un-armed loads and consecutive TMEM loads without an
intervening `LoadSync` (such as `LoadBlock` followed by `LoadTlut`) stage with
monotonic epochs. One move-only packet transaction clones the durable
candidate once, chains every accepted Load Block/Load Tile/Load TLUT in command order,
and consumes only M4.2.0's exact word/fragments. The state layer never
recalculates DXT carries, odd-row XOR4 placement, or RGBA32 bank mapping.
The production raw-DPC executor maps captured source bytes into an eight-lane
payload and checks it against the transfer's physical defined-lane mask. A
four-source-byte RGBA32 tail has physical mask `0x33` after the split-bank
mapping.
The state engine validates only that physical shape; it
does not rearrange captured source bytes. Each payload is move-only and bound
to uncaller-chosen packet/load transaction identities plus the exact state,
source, queue, submission, generation, epoch, and source/destination access
plans, so equal geometry cannot rebind bytes across transactions. Defined
lanes write bytes and become valid;
undefined complete-word tail lanes preserve unobservable backing bytes, clear
validity, and still stamp the next generation.

Each completed load immediately snapshots canonical device-local effects, so
a later overlapping load cannot retroactively change the earlier digest.
Invalid data is normalized to zero in that projection, while validity, load
epoch, and touch generation remain digest inputs. The normalized bytes and
validity flags share one packed allocation and are populated in one pass. A
`CompletedWrite` byte count is the entire declared physical destination
access, including invalid lanes; it is not the number of defined source bytes.
The default v2 content-digest encoding binds a uniform touch-generation count
and one generation value instead of repeating the same eight-byte value for
every projected byte. Nonuniform projections retain the v1 per-byte encoding.
`FN64_TMEM_UNIFORM_DIGEST_V2=0` is the strict same-binary v1 control; absent or
exact `1` enables v2, and any other value traps. Render-IR owns both frozen
renderer-neutral domains and helpers; wgpu does not introduce a
backend-specific content identity.
State allocation, packet transaction, workload, journal, queue, submission,
and access identities are deliberately excluded from that content digest and
remain bound by the proposal identity, `CompletedWrite` access, and lifecycle
tickets. Thus identical physical postimages with identical validity/epoch/touch
semantics have one content digest across state allocations and submissions.
Sealing requires exact ordered coverage of every `TmemLoadDestination` journal
write. The pending owner exposes immutable `CompletedWrite` proposals for
later report assembly, but does not create a `BackendEffectReport` or issue any
receipt. It becomes publication-ready only after an exact `GpuCompleteTicket`
report contains those writes; durable bytes publish once, after the matching
`GuestCommittedTicket`, under an exclusive authority that rejects a different
state identity or stale base generation.

The stale-publication test exercises the exact sequential interleaving where
transactions A and B stage from generation N, B publishes N+1, and A is then
rejected. It does not run publication concurrently across threads, so
concurrent publication remains explicitly unverified in M4.2a.

The production executor in [`production/execute.rs`](src/production/execute.rs)
reads each word from its exact captured guest-read access and source offset.
It maps linear LoadBlock and LoadTile words with the plan's odd-row XOR4
exchange, or maps RGBA32 byte pairs into the low and high TMEM banks. LoadTLUT
replicates its two captured bytes into all four 16-bit lanes of a linear
word. The physical transaction checks the lane mask independently. Undefined
lanes are invalidated even when the rest of the word contains defined bytes.

The raw-DPC plan rejects deferred loads before execution. The executor stages
checked loads in command order and captures the TMEM image used by draws
between loads. The final pending image supplies the packet's proposed effects
and is published after guest commit. This supersedes the standalone M4 load
executors and packet fixture.

M4.3.3a adds `tmem::RawTexel`, a format-neutral raw-value carrier, and
`tmem::decode_direct_texel`, a pure, allocation-free decoder for the seven
standard direct pairs (RGBA16, RGBA32, IA4, IA8, IA16, I4, I8) and the
RGBA4/8 and I16 aliases. `RawTexel::try_new(size, value)` is the sole
constructor. Private fields prevent callers from assembling an invalid
instance. It loudly rejects (typed `RawTexelError`, never masked or
truncated) a `value` that does not fit `size`'s defined bit width — 4, 8, 16,
or 32 bits — and multi-byte values combine big-endian, matching the rest of
this crate's `to_be_bytes`/`from_be_bytes` convention. `RawTexel` takes no
position on which `(format, size)` pairs are meaningful, so M4.3.3b's CI/TLUT
functions below and a future YUV layer can reuse the same carrier instead of
inventing format-specific raw wrappers.
`decode_direct_texel(format, raw)` then classifies `format` against an
already-width-valid `RawTexel` and maps it to one `DecodedTexel` RGBA8888
color, or a typed `DirectTexelDecodeError` naming why the pair is not one of
the admitted direct pairs: `IndexedDecodeIsSeparate` for `ColorIndex` (decoded
through M4.3.3b's separate, TLUT-aware `resolve_indexed_texel` path),
`YuvIsSplitAcrossHalves` for `Yuv` (YUV16 reads through the paired TMEM
read in `tmem/read.rs`), and `UnsupportedPair`
for every other combination (I32 and IA32). All three types and both
functions use no `Option`, no `unsafe`, and no allocation. Nothing here reads
TMEM, RDRAM, a CI palette, a TLUT, or a GPU; this is a pure function of an
already-isolated raw texel value.

Decode formulas are transcribed from the permitted MIT RT64 Rust-port source
pinned at commit `5473732a822a4423b5696e7cb18fecc425a59875`
(`docs/rt64/RT64-PORT-AUTHORITY.md`): `src/shaders/Formats.hlsli` (digest
`9b5765371d19de1e410dbe919433922db975994e2a6077bf9e499a8a94f33b7b`) for
`I4ToFloat4`, `IA4ToFloat4`, `I8ToFloat4`, `IA8ToFloat4`, `RGBA16ToFloat4`,
`IA16ToFloat4`, and `RGBA32ToFloat4`; and `src/shaders/TextureDecoder.hlsli`
(digest `63b2c1ce683e7e7880c9508d3232d90e90236157ac86ae91947c62ae1d359f07`),
whose `sampleTMEM4b`/`sampleTMEM8b`/`sampleTMEM16b`/`sampleTMEM32b` select
those functions. Which `(format, size)` pairs are legal at all is the public
SGI *RDP Command Summary* Table 4 image-data-format legality matrix. The
format and size selector encodings dispatched on here are not owned by this
module: SetTextureImage (Table 3) and SetTile (Table 6) each define both the
`G_IM_FMT_*` format field and the `G_IM_SIZ_*` size field on their own
command word, and both are already transcribed in this crate at
`ImageFormat`/`PixelSize` (`tmem/wire.rs`) — this module reuses that prior
transcription rather than re-deriving selector values. Exact source line
ranges are cited at each decode function in `tmem/texel.rs`. With
the TLUT disabled, RGBA4/8 decode as I4/8. RT64's `sampleTMEMI16`
(TextureDecoder.hlsli:92-108) maps both I16 and CI16 to
`[high, low, high, low]`, while IA16 maps to `[high, high, high, low]`.
Both CPU renderers use this mapping. The diagnostic WGSL direct sampler
still admits RGBA16 only. CI32 remains unsupported. No RT64 code is
copied; only the numeric behavior is transcribed, matching this crate's
existing `raster.rs` and `state.rs` provenance convention.

M4.3.3b extends that pure-value layer without crossing into physical TMEM.
`OtherMode::texture_lut_mode()` decodes high bits 15:14 into the typed
`TextureLutMode::{Disabled,Rgba16,Ia16}` set and rejects reserved encoding 1.
`unpack_ci4_texel` extracts the high nibble for even columns and low nibble
for odd columns from an already-isolated eight-bit packed value.
`resolve_indexed_texel` combines CI4's typed four-bit palette selector with
its nibble and ignores the selector for CI8 and CI16. With the TLUT off,
CI4 and CI8 use the normalized eight-bit index as I8. With the TLUT on,
the tile format is ignored and a 16-bit texel supplies its high byte as
the index. Enabled modes return a `TlutLookup` containing
the index, RGBA16/IA16 entry interpretation, and canonical quadricated entry
address `0x800 + index * 8`; they never fall back to direct decode.
`decode_tlut_entry` accepts that lookup plus exactly one caller-supplied
big-endian 16-bit `RawTexel` and reuses the existing RGBA16/IA16 conversion.
Private fields and distinct `ResolvedIndexedTexel::{Direct,Tlut}` variants
prevent a disabled result from consuming an entry or an enabled result from
masquerading as a direct color.

M4.3.3b makes no physical TMEM address/read, validity, epoch, generation,
snapshot, first-row, odd-row, footprint, sampling, filtering, bilerp, LOD,
cache, WGSL/GPU/upload, production-dispatch, YUV, 32-bit TLUT indexing, parity, or
performance claim. On its own it leaves snapshot binding and the quadricated
validity footprint to the physical reader below.

M4.3.3c supplies that bounded physical reader as
`read_committed_texel(&PhysicalTmemState, TileDescriptor,
AddressedTmemTexel, TextureLutMode)`. `AddressedTmemTexel` contains only an
already-normalized integer column/row and explicit caller-supplied first-row
parity; the reader never infers parity or performs shift, mask, mirror, clamp,
sampling, filtering, bilerp, or LOD. It preflights the format/size/mode through
M4.3.3a/b's pure decoders before reading any byte, then applies the tile's
64-bit line stride, 12-bit linear wrapping, and first-row-parity XOR row-parity
XOR4 exchange. Four-bit texels use high-nibble-first packed bytes, eight-bit
texels use one byte each, 16-bit values combine big-endian, and RGBA32 requires
a low-half tile base and reads RG from the low 2 KiB bank plus BA from the
corresponding high-bank address.

Every physical byte in a selected texel must be valid. Valid bytes may have
different touch generations or predate the durable state's current generation:
the result is instead bound to one `PhysicalTmemSnapshotIdentity` containing
the state allocation's uncaller-chosen identity and the generation captured
once for the immutable read. Enabled CI4/CI8 sources must resolve inside
canonical low-half TMEM. Their lookup always uses the absolute M4.3.3b address
`0x800 + index * 8`, never a tile-relative or rebased palette location, and
accepts an entry only when all eight quadricated bytes are valid and all four
big-endian 16-bit lanes are equal. The Programming Manual section 13.8
partial-CI8 example places indices 40..=69 at absolute TMEM words 296..=325
(`256 + index`); the committed fixture uses that placement and proves an
unloaded lower index is not silently rebased. The all-eight-valid/equal rule is
an admitted conservative canonical subset, not a hardware claim about partial
or unequal words: both remain distinct typed errors here while their actual
sample-lane behavior awaits hardware measurement. With the TLUT off,
CI4/8 use the I8 alias and CI16 uses I16.

This is a CPU-only read/decode mechanism over already-published durable state.
It does not add CI32, cache identity/publication, WGSL, GPU upload,
sampling, production dispatch, visual parity, or performance evidence.

M4.3.3d adds `address_point_texel` and `sample_committed_point` as a typed,
allocation-free CPU point path over that reader. Its input coordinates are
already-quantized signed S10.5 values: each axis applies the tile's public
shift encoding, subtracts the exact S10.2 low endpoint in five-fraction-bit
integer space, selects the containing texel with Euclidean division, and
applies clamp before mirror/mask. Mask zero implies clamp. A nonzero-mask
axis with clamp clear ignores the high endpoint. The sampler delegates
physical addressing, validity, format, CI, and TLUT behavior to
`read_committed_texel`, preserving its state/generation snapshot identity
and errors.

For a clamped axis whose high **integer** endpoint is below its low one,
the Rust and WGSL samplers compare the shifted signed S10.5 coordinate
with the inclusive high edge before subtracting the origin. Below that
edge the base is zero. At or above it the base is the difference of the
integer endpoints modulo 1024. The fraction is zero in both cases.
For example, raw 10.2 bounds `0xffc..0x004` give base 2 at a shifted
coordinate of 1.0 texel (raw S10.5 value 32). Changing the high edge to
`0x005` moves the transition to 1.25 texels, so 1.0 then gives base 0.
Filtering forms the neighbor at base + 1 before applying mirror and mask
to each tap. On a reversed clamped axis the effective mask width is at
most ten bits. For reversed T, take the low byte of the masked base row,
then add the original masked neighbor difference bounded below by −255.
This preserves a carry from 255 to 256 and permits a wrap from 255 to 0.
Ordinary extents and masked axes with clamp clear keep their existing
addressing.

The GPU `NeverWritten` census checks the words for the zero and high
endpoints and their neighbors on each reversed clamped axis. It checks
the combinations of those S and T taps without counting untouched gaps
between them. This remains a per-draw estimate of possible reads.

The behavioral source is MIT paraLLEl-RDP at
commit `1cecd042b`, `parallel-rdp/rdp_device.cpp`
(`op_set_tile`) and `parallel-rdp/shaders/texture.h`
([`clamp_and_shift_coord`](https://github.com/Themaister/parallel-rdp/blob/1cecd042b2619bc505c12bfdc713808386f2b54d/parallel-rdp/shaders/texture.h#L319-L342)
and `sample_texture`, lines 502–522). This is a sampler model without
silicon verification. The reference renderer can reject the corresponding
tile image and supplies no texel oracle in that case.

`PointSampleRequest` still requires explicit `TmemFirstRowParity`. The
reference lane derives parity from the render tile's ULT while pinned RT64's
raw-TMEM shader uses the relative row, and neither settles load/render-tile
aliasing on hardware; this layer therefore derives neither and has no default.
Partial or unequal TLUT banks remain the reader's named errors. This point-only
slice does not convert float or perspective coordinates, decode filter state,
select filtered neighbours or lanes, implement copy-cycle clamp bypass, add
LOD/YUV/cache/WGSL/GPU work, connect a raster path, or claim visual/silicon
parity or performance.

M4.3.3e reuses that exact integer path to expose the 2x2 cell containing the
point. `address_texture_cell` returns the post-shift/post-origin five-bit S/T
fractions and independently clamp/mirror/mask-addresses the semantic
upper-left, lower-left, upper-right, and lower-right corners.
`gather_committed_texture_cell` then reads those four corners in that fixed
order through `read_committed_texel`, preserving explicit first-row parity,
per-corner CI/TLUT lookup and errors, and one equal committed snapshot
identity. Clamp or mirror may make semantic corners address the same texel;
they remain four named entries rather than being deduplicated. This cell shape
follows the public Programming Manual sections “TF: Texture Filter” and
“Sampling Overview”; Chapter 13.7 “Texture Level of Detail” supplies the
five-fraction-bit coordinate grid.

The all-four gather is a diagnostic and average-filter candidate, not a
bilerp result. It does not select the three nearest corners, require the exact
three-corner validity footprint, average or interpolate colors, decode filter
state, settle diagonal/tie/output rounding or accumulator width, convert
float/perspective coordinates, infer first-row parity, relax unequal TLUT
lanes, or implement copy addressing, LOD, YUV, cache, WGSL, or GPU work. It
adds no production-DPC integration; primitive, rectangle, or triangle decode;
combiner, coverage, depth, blend, target, or VI behavior; derivatives,
detail/sharpen, or two-cycle selection; full-ROM qualification; or RT64 pixel
parity. It claims neither visual/silicon parity nor performance. A later
three-nearest path must choose its corners before reading them so an unused
fourth corner cannot create a false validity failure.

M4.3.3f ports the RDP's "three nearest" triangular bilerp as a pure function
over `CommittedTextureCell`: `filter_three_nearest_committed_cell` remaps the
cell's stored `[UpperLeft, LowerLeft, UpperRight, LowerRight]` corner order to
`fn64-render-reference`'s `filter_three_nearest_s10_5` formula order
(`[c00, c10, c01, c11]` = `[UpperLeft, UpperRight, LowerLeft, LowerRight]`)
before applying the same fixed-point arithmetic, selecting the lower-left or
upper-right triangle by `sf + tf <= 32` and rounding-to-nearest with a
clamp-to-`u8` output policy carried unchanged from the reference lane. Public
documentation does not establish the silicon filter accumulator width or its
tie-break rule; this is a preserved convention, not a verified hardware fact.
The formula and its Programming Manual "TF: Texture Filter"/"Sampling
Overview" citation are ported from the already-tested
`crates/fn64-render-reference/src/gbi/types.rs:954-972`; a same-repo
Rust-to-Rust differential drives the pure arithmetic against the reference
lane's own literal 262,144-case sweep (all `sf, tf` in `0..32` across 256
pseudo-random four-corner seeds), plus a TMEM-address-grounded fixture at the
`sf + tf == 32` boundary reading real committed RGBA16 bytes. This slice does
not select which filter mode applies (point vs. bilerp vs. box-average vs.
copy), wire the filtered texel into the crate's pure one-cycle color
combiner (see "Color combiner: one-cycle selector arithmetic" below —
that seam is not connected to this decoder's texel output), drive
per-pixel UV/gather from a triangle rasterizer, or claim RT64
pixel/visual/silicon parity or performance.

M4.3.3g connects the production CPU triangle and texture-rectangle rasters to
the filter selected by `OtherMode`. Point reads one addressed texel, Bilinear
reads only the three corners selected by `sf + tf <= 32`, Average applies the
reference lane's `(sum + 2) / 4` four-corner rule, and Reserved refuses before
raster mutation. Copy-cycle rectangles retain point/copy sampling. One
`PreparedTextureSampler` binds the tile, format/TLUT reader, filter, and exact
TMEM byte-source snapshot for a draw; its bounded draw-local cache keys the
complete addressed texel, including first-row parity, and cannot survive a
new tile or source binding. This preserves proposed-versus-committed snapshot
authority while avoiding repeated CI/TLUT decode for adjacent filtered
samples. The prepared and generic samplers are compared over every 32x32
fraction pair for Point, Bilinear, and Average, and a production triangle
fixture proves all three programmed lanes produce distinct stable bytes.

The WM2000 capture that selected this integration contained 9,132/9,132
textured triangles in Bilinear mode; texture rectangles were 780 Bilinear and
160 Point. A same-binary visual control changed the red/flame interval while
an earlier unaffected frame remained byte-identical. These observations do
not establish exact Mupen pixel parity, correct the overall red-tint strength,
or prove silicon accumulator details. The filtered path remains CPU raster
work, not the deferred device-resident target architecture.

Color-target keys bind the memory layout, physical range, extent, and format.
Exact row plans describe the byte ranges a draw can touch. A completed write
binds its bytes to the planned target generation before publication. The
RGBA5551/RGBA32 packing and unpacking functions are test oracles for those bytes.

M2.5.3a and M2.5.3b prototyped standalone compute shaders for direct texel
decode and three-nearest filtering. The candidate manifests, fixtures,
device profile, native receipt, and standalone shaders were retired once
the live triangle pipelines used their own TMEM sampler. The historical
fixtures and their evidence are recorded in the
[RT64 runtime shader corpus](../../docs/rt64/RT64-RUNTIME-SHADER-CORPUS.md).

Provenance: command fields, load-word layout, DXT, and fill-cycle rules use the
public SGI *RDP Command Summary* and the public Nintendo 64 Programming
Manual section 13.9, plus public libultra `gDPSetCycleType`, `gDPSetColorImage`,
`gDPSetFillColor`, `gDPFillRectangle`, and `gDPFullSync` descriptions. State
field interpretation follows the permitted MIT RT64 semantic source pinned by
the port plan; no RT64 code is copied. The shader is a repository-owned
mechanism fixture. No RT64 shader, C++, CMake, DXC artifact, GPL runtime
implementation, texture hasher, game content, or excluded tool is used here.

## Blender: full selector/cycle semantics (port-card §1)

`blend` is a characterization-first, selective literal port of
`fn64-render-reference`'s `blend_fragment`/`blend_color`/`blend_a`/`blend_b`
(`crates/fn64-render-reference/src/raster/blend.rs:157-292`), per
`/private/tmp/rt64-blender-depth-port-card.md` §1 ("Blender"). It covers the
full RDP blender: `P`/`M`/`A`/`B` selector semantics for both cycles
(`BlendColorInput`/`BlendAlphaInput`/`BlendBInput`, resolved from the
already-landed `state::BlenderCycle` raw 2-bit wire fields rather than a
duplicate decode). Cycle 0 composites its selected color against the
original destination. Cycle 1 reads that result through both `Combined`
color slots, the original destination through `Framebuffer`, and the
original fragment alpha through `A = Combined`. Bypassing the last cycle
still selects its P input. See paraLLEl-RDP `memory_interfacing.h:513-544`
and `cross_backend_differential_two_cycle_memory_handoff` (#354).

`B = FramebufferAlpha` uses the three-bit coverage count, forced full
when `IM_RD` is clear. With the common factor of four removed, the weights
are `A >> 5` and `memory_count`. Cycle 0 of two and forced final blends
shift the sum right three and keep the low byte. Other enabled final
blends divide by the weight sum (paraLLEl-RDP `blender.h:112-138`).
General non-memory division still follows the existing RT64 policy (#356).

Like `depth_strict_less` and `alpha_compare`, `fn64-render-wgpu` has no crate
dependency on `fn64-render-reference`, so this is a self-contained literal
re-expression citing the reference's line numbers. `blend_fragment` reuses
`state::OtherMode`'s `cycle_type`/`force_blend`/`blender_cycle_1`/
`blender_cycle_2` accessors directly rather than re-decoding those bitfields
or introducing a second `CycleType`/`BlenderCycle` type.

**Lazy destination read.** `blend_fragment` and `PreparedBlendPlan::execute`
take a closure that produces the `BlendFramebufferSample` and call it at most
once, only when a term whose value reaches the output reads memory: a
`Framebuffer` selector on the input the dual-source branch keeps, `M` or `B =
FramebufferAlpha` in the general branch, or the final composite when its
alpha is below one. The closure's own error type is propagated unchanged.
`IM_RD` does not gate the read: paraLLEl-RDP (`memory_interfacing.h`,
`decode_memory_color`) loads the destination color unconditionally and forces
only memory coverage to full when `IM_RD` is clear, and RT64
(`shared/rt64_blender.h`, `runCycle`) composites against the render target
with no `IM_RD` gate. Programming Manual Ch.15 names `IM_RD` as the
read-modify-write enable for coverage. With `IM_RD` clear, memory coverage
reads as 8 (`coverage::memory_coverage`), and every coverage decision then
follows the `IM_RD`-set formulas unchanged: every covered pixel wraps
(`CoverageResult::wraps`, paraLLEl's `overflow`), so `blend_enabled` is
`FORCE_BL` and the final cycle otherwise returns its 1A input unblended,
`CLR_ON_CVG` never keeps the memory color, Clamp stores full when blending
and the pixel count otherwise, Wrap stores the pixel count, Save stores full,
and `Z_CMP` with `ZMODE` opaque or interpenetrating passes only strictly in
front. This holds on the CPU paths, in the fragment and triangle WGSL, and in
`rdp_tile_raster.wgsl`, and the reference lane computes the same values.

**Dual-source WGSL/Rust seam.** The port card poses an open design choice
between reproducing RT64's actual fixed-function dual-source blend mechanism
and computing the full software composite in-shader. This module reuses the
exact contract the already-accepted M2.2 Metal-execution evidence
(`docs/rt64/RT64-PORT-DASHBOARD.md` `M2.2`) proved
executable on real wgpu/Metal, rather than inventing a third model:
`DualSourceBlendOutput` carries the `source`/`source1` pair a real
`@blend_src(0)`/`@blend_src(1)` fragment shader would emit for
`wgpu::BlendFactor::Src1`/`OneMinusSrc1` (and `Src1Alpha`/`OneMinusSrc1Alpha`)
fixed-function blend state, and `manual_blend_composite` performs the exact
integer fallback arithmetic `(src*factor + dst*(255-factor) + 127) / 255`
that M2.2's `execute_manual_blend` proved for adapters without
`wgpu::Features::DUAL_SOURCE_BLENDING`. Neither function reads or writes an
actual render target, submits a GPU draw call, or claims production
integration — this is the pre-blend output contract and downstream
pipeline-state seam, not a claim of current render-target read or draw path.

The retained `shaders/blend.wgsl` is a Naga-validated compute-shader oracle
over the general A/B divide arithmetic (including the exact zero-factor
collapse branches), not a compiled render pipeline; it is not wired into any
draw path, bind group layout, or pipeline used elsewhere in this crate,
matching `alpha_compare.wgsl`/`depth_strict_less.wgsl`'s precedent.

**Characterization.** The one-cycle selector space (`P`×`M`×`A`×`B` = 256
combinations) is exhaustively enumerated against an independently-derived
Rust oracle, crossed with both `force_blend` and `image_read_enabled` (1024
total cases). Two-cycle mode is covered by curated sequential-handoff cases
(including the reference's own documented "fog then pass" pattern) rather
than the full 256² space, per the port card's sampling guidance. Boundary
alpha/divisor-collapse values, the no-`FORCE_BL` bypass, `IM_RD` legality
gating, and the dual-source/manual-fallback contract each have dedicated
tests.

**Nonclaims.** No framebuffer resource binding/readback, raster
primitive/triangle execution, target storage, coverage/depth ordering
integration, presentation, native adapter qualification, full-ROM/pixel
parity, or performance claim. Combiner evaluation, coverage accumulation
(the `blend_enabled` derivation is caller-supplied, matching the reference's
own `blend_fragment` signature), alpha compare, depth test, and dither are
upstream/sibling concerns this module does not implement.

## Color combiner: one-cycle/two-cycle selector arithmetic

`combiner` is a characterization-first port of RT64's color combiner,
sourced from the MIT `src/shared/rt64_color_combiner.h`'s selector decode
tables (`colorInputA/B/C/D`, `alphaInputABD/C`, `decodeColorInput`,
`decodeAlphaInput`), `Inputs` struct, `fromColorInput`/`fromAlphaInput`, and
`wrap`/`wrapInputC`/`wrapInputABD`/`wrapClamp`/`runCycle`/`run` — the pinned
commit `5473732a822a4423b5696e7cb18fecc425a59875` recorded as this crate's
Rust-port source authority in `docs/rt64/RT64-PORT-AUTHORITY.md`. It provides
typed `ColorInput`/`AlphaInput`/`CombineParams` selector decode — exact and
complete for every wire-legal `(slot, index, second_cycle)` triple, matching
RT64's `decodeColorInput`/`decodeAlphaInput` bit-for-bit — plus full
one-cycle and two-cycle `(A-B)*C+D` arithmetic (`run_one_cycle`,
`run_combiner`/`run_two_cycle` taking a typed `CombinerCycleMode` rather than
a raw boolean) that evaluates every selector either enum can hold:
`COMBINED`, `TEXEL0`, `TEXEL1`, `PRIMITIVE`, `SHADE`, `ENVIRONMENT`,
`KEY_CENTER`, `KEY_SCALE`, `COMBINED_ALPHA` and the other `*_ALPHA`
cross-reads, `LOD_FRACTION`, `PRIM_LOD_FRAC`, `NOISE`, `K4`, `K5`, `ONE`, and
`ZERO`. An independently-derived Rust oracle (`combiner.rs`) is matched by an
owned, Naga-validated WGSL transcription (`shaders/color_combiner.wgsl`,
`COLOR_COMBINER_WGSL`) that implements identical arithmetic — neither is
compiled into any pipeline or wired to a draw path.

Two-cycle mode reproduces `runCycle`/`run`'s exact wiring: cycle 0 runs
before cycle 1, threaded through one shared accumulator (RT64's single
`inout float4 combinerColor`, never two independent evaluations); cycle 1's
`COMBINED`/`COMBINED_ALPHA` selectors read cycle 0's real output, not the
zero-init accumulator one-cycle mode always sees; `TEXEL0`/`TEXEL1` swap on
cycle 1 specifically (`fromColorInput`/`fromAlphaInput`'s own `secondCycle`
parameter, distinct from the bitfield-slice selector of the same name); the
cross-cycle carry is wrapped by `wrapInputC`
(`[-1-1/255,1+1/255]`)/`wrapInputABD` (`[-0.5-1/255,1.5+1/255]`) *before*
any arithmetic reads it, with the range chosen independently for color and
alpha by whether that channel's own slot-C selector is
`COMBINED`/`COMBINED_ALPHA` this cycle, not by which slot is being resolved;
and `alphaCompareValue` is captured immediately after cycle 0, never
overwritten by cycle 1.

`NOISE`, `LOD_FRACTION`, and `PRIM_LOD_FRAC` are caller-supplied typed
fields on `CombinerInputs`, not generated here: RT64's own PRNG
(`initRand`/`nextRand`, `src/shaders/Random.hlsli`) and per-pixel derivative
computation (`computeLOD`) are not part of the pinned
`rt64_color_combiner.h`/`RasterPS.hlsl` combiner-arithmetic surface this
module ports, so this module proves only that the formula correctly
consumes whatever value it is given, mutating each field
independently to confirm it actually participates rather than merely
type-checking. The final `wrapClamp` (`wrapInputABD` then `clamp(0,1)`)
applies unconditionally to every output channel regardless of cycle count;
extreme/out-of-range caller-supplied scalars are exercised against the real
wrap step boundary, not only the plain-clamp reduction that in-range
texel/prim/shade/env inputs always hit.

**Nonclaims.** No copy mode, no real NOISE/LOD generation, no shader-keying
or pipeline-variant selection, no texture/rasterizer integration (the crate's
texel-fetch and three-nearest-filter machinery — see "M4.3.3f" above — is
not wired to this module), no draw-path or production-DPC integration, no
target/framebuffer write, and no RT64 pixel/visual/silicon parity or
performance claim. `SetCombine`'s raw-DPC decode and durable `RdpState`
retention are covered separately below ("SetCombine: raw-DPC decode and
durable state retention"); this module still performs no decode of its own
and constructs `CombineParams` only in its own tests.

## Depth: strict-less compare/update (port-card slice 1)

The test-only `depth_strict_less` module is the smallest fragment-pipeline slice from the
characterization-first RT64 blender/coverage/alpha-compare/depth/render-target
port card: a literal, self-contained re-expression of
`fn64-render-reference`'s `Framebuffer::set_depth_tested`
(`crates/fn64-render-reference/src/raster/draw.rs:632-653`) as a typed CPU
oracle (`StrictLessDepthSample`/`StrictLessDepthOutcome`/`StrictLessDepthWrite`,
`strict_less_depth_test`, `strict_less_depth_write`) plus a matching WGSL
compute-shader seam (`STRICT_LESS_DEPTH_WGSL`, entry point
`STRICT_LESS_DEPTH_ENTRY_POINT`). `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`, so the port is a literal re-expression with a citation
comment, matching this crate's existing convention (see `tmem/sample.rs`).

The comparison is exactly `fragment_z < memory_z`: strictly nearer fragments
pass and commit both color and depth; anything else (farther, or exactly
equal) rejects and mutates neither target. There is no `DepthMode` dispatch
(`mode_passes`'s four-way Opaque/Interpenetrating/Translucent/Decal split is
out of scope), no DeltaZ/coverage-wrap tightening
(`depth::relations`/`depth_coverage_decision`), no encoded 18-bit
exponent/mantissa Z-buffer packing (`depth.rs`'s `EncodedDepth`/`encode_z`/
`decode_z`), and no blend, coverage, or alpha-compare gating — this is
`set_depth_tested`'s own deliberately simplified always-write-on-pass
contract, not `set_depth_controlled_blended`'s full conjunction. Both `f32`
inputs use plain IEEE-754 `<` semantics, including that any `NaN` operand
always rejects and that `set_depth_tested` performs no range clamp (unlike
the full pipeline's `.clamp(0.0, 0x3ffff as f32)` before comparison) — a
deliberate scope boundary carried into this slice's tests, not an oversight.

The WGSL seam mirrors this arithmetic in a closed compute shader over a
`(fragment_z, memory_z, fragment_rgba, memory_rgba)` storage-buffer pair, not
wired into any draw path, bind group layout, or pipeline used elsewhere in
this crate. `naga` validates the retained source under an empty capability
set; a differential test cross-checks the Rust oracle's decision against the
shader source's own frozen comparison text across a representative value
grid, and a hostile-mutation test confirms a flipped `<=` direction still
parses/validates (naga cannot catch a semantic direction flip) while a
separate structural assertion pins the exact `<` text so such a flip fails
loudly at the Rust level instead.

Provenance correction: `set_depth_tested` itself cites `F3DEX2-CONCEPTS.md`
§4.3 "Z-buffer compare", not RT64 — that section is sourced entirely from the
public N64 Programming Manual (Chapters 15-16) and libultra's
`gDPSetPrimDepth`, with no RT64 attribution. RT64's `Depth.hlsli` (pin
`5473732a822a4423b5696e7cb18fecc425a59875`) is the *encoded* 18-bit
exponent/mantissa depth codec this slice explicitly does not port;
`docs/rt64/rt64-port-inventory.json` records its `port_state` as `not-started`,
targeting a different, not-yet-created file. This slice cites, reads, and
claims no RT64 source byte. No blend, coverage, alpha
compare, dither, `Interpenetrating`-mode coverage-wrap adjustment (an
unresolved gap in the reference itself), framebuffer read, draw-call
integration, or native GPU execution is claimed or exercised by this slice.

## Coverage: pure `cvg_dst` semantics (port-card slice 5)

`coverage` is the fifth characterization-first slice from the same RT64
blender/coverage/alpha-compare/depth/render-target port card the depth slice
above draws from (a read-only planning artifact, §2 "Coverage" — not a
file committed to this repository): a literal, self-contained re-expression
of `fn64-render-reference`'s coverage
model (`crates/fn64-render-reference/src/raster/{mod,coverage}.rs`) as plain
value-in/value-out Rust functions plus a matching WGSL compute-shader seam.
As with the depth slice, `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`; every arithmetic fact here is inherited from that
crate's existing citations, ported as literal Rust, not rederived, and no
RT64 source byte is read or cited directly by this module.

The module carries: `Coverage`, an invariant-carrying newtype for the RDP's
0..=8 subpixel population count (`Coverage::new` panics rather than clamps
above eight, matching the reference's loud-trap convention), its RDRAM
3-bit `stored`/`from_stored` round-trip (`count - 1`, only the low three
bits consulted on decode), and its two blender-facing encodings —
`alpha()` (`(count*255 + 4) / 8`, an explicitly documented open frontier for
the RDP's unpublished internal encoding, not a hardware fact) and
`times_alpha()` (`(count*alpha + 127) / 255`, likewise an open rounding
frontier). `coverage_result` is the `cvg_dst` accumulation itself: given a
`pixel`/`memory` coverage pair and four independently-decoded `OtherMode`
bits (`image_read_enabled`, `force_blend`, `antialias_enabled`, and the
`CoverageDestination` selector reused from `crate::state` rather than
duplicated — see below), it reads memory coverage through
`memory_coverage` (the stored count with image read, full without it) and
derives `sum`, the `wraps` boundary (`sum > 8`), the three-input
`blend_enabled` truth table (`force_blend || (antialias_enabled && !wraps)`),
and the `destination` coverage under each of the four `CoverageDestination`
modes: **Clamp** (`min(sum, 8)` when blend is live, else the raw pixel
count), **Wrap** (`sum - 8` once wrapped, else `sum`), **Full** (always
`Coverage::FULL`), and **Save** (the read memory coverage, no accumulation
at all). `apply_coverage_alpha`
is the separate coverage-to-alpha interaction: `coverage_times_alpha`
multiplies coverage by the fragment's current alpha channel first;
`alpha_coverage_select` then independently overwrites that alpha channel
with the (possibly multiplied) coverage's `alpha()` encoding — the two bits
compose, and either, both, or neither may be set. `CoverageMask` carries the
eight public subpixel sample positions (`COVERAGE_SAMPLES`, in eighth-pixel
units) as an 8-bit population bitmask, and `attribute_sample` selects one
on-primitive attribute-correction point from a partial mask via the
reference's `NearestToPixelCenterStableOrder` policy — explicitly an fn64
policy choice for an unpublished silicon lookup, not a discovered hardware
centroid rule, carried into this module verbatim rather than re-derived.

`state::CoverageDestination` (added by the OtherMode bitfield-decode slice
that landed as this module's dependency) is imported and reused verbatim
here rather than duplicated — `coverage.rs` does not define its own
`CoverageDestination` enum or a `from_wire` decoder; that decode, and its
own exhaustive four-encoding test, live solely in `state.rs`'s
`OtherMode::coverage_destination`. This module still does not read
`OtherMode` itself: callers extract the four plain mode-bit values from
their own `OtherMode` and pass them in via `CoverageModeBits`, preserving
the pure value-in/value-out seam every other slice in this file follows.

The WGSL seam (`COVERAGE_WGSL`, entry point `COVERAGE_ENTRY_POINT`) mirrors
`coverage_result` and `apply_coverage_alpha`'s arithmetic in one closed
compute shader over a `CoverageInput`/`CoverageOutput` storage-buffer pair,
not wired into any draw path, bind group layout, or pipeline used elsewhere
in this crate. `naga` validates the retained source under an empty
capability set. Every branch — the four `CoverageDestination` modes, the
`wraps`/`blend_enabled` derivation, and the alpha-composition block
(`coverage_times_alpha`/`alpha_coverage_select`'s sequencing, where
`alpha_coverage_select` must read the *already* times-alpha-adjusted
coverage, not the raw destination) — has both a textual/structural
guard (pinning the exact source line so a semantic mutation that still
parses/validates under naga fails at the Rust level instead) and a
differential oracle interpreting that frozen WGSL text in Rust against the
Rust implementation across the exhaustive fixture matrices.

Explicitly out of scope, matching the port card's own step ordering
(coverage is step 5 of 10, framebuffer reads are step 8): the
framebuffer-read mechanism that supplies `memory: Coverage` in the first
place (no storage-texture read-write binding, no "read old value" pass, no
GPU-side old-coverage sampling of any kind), any draw-path wiring, RHI,
bind groups, or global/mutable state. `CoverageMask::from_samples` (the
reference's rasterizer-integration closure that samples real triangle/line
geometry) is likewise out of scope; this module's `CoverageMask` is
constructed only from a raw 8-bit mask (`CoverageMask::from_bits`), since
this slice owns no rasterizer to sample against. This slice cites, reads,
and claims no RT64 source byte, no framebuffer-read GPU mechanism, no
native/GPU-verified execution, and no parity of any kind.

## 2026-08-16: Coverage, fragment-callable WGSL seam

Per `/private/tmp/fn64-post-texture-next-production-card.md` (a read-only
planning artifact, not a file committed to this repository): re-expresses
the already-characterized, already-tested RDP `cvg_dst` accumulation
arithmetic (`coverage_result`/`apply_coverage_alpha`, "Coverage: pure
`cvg_dst` semantics (port-card slice 5)" above) as a plain, fragment-callable
WGSL function, alongside the existing standalone `@compute` seam it already
had. This card is a sibling of the alpha-compare fragment-callable slice
immediately above it in this program's own step ordering (alpha-compare is
step 4, coverage is step 5 of the same blender/coverage/alpha-compare/depth
port-card ladder) — same pattern, disjoint fixture family, no dependency
either direction.

`coverage.wgsl`'s existing `evaluate` function takes a single
`CoverageInput` struct read from a storage buffer and returns a
`CoverageOutput` struct written to a second storage buffer, matching that
file's `@compute @workgroup_size(64)` dispatch shape. The new sibling file,
`coverage_fragment_fn.wgsl`, re-expresses the identical arithmetic verbatim
as `coverage_fragment_fn` — an ordinary function taking nine scalar `u32`
arguments (`pixel_count`, `memory_count`, `image_read_enabled`,
`force_blend`, `antialias_enabled`, `coverage_destination`,
`coverage_times_alpha`, `alpha_coverage_select`, `fragment_alpha`) and
returning a plain `CoverageFragmentResult` struct, with no `@compute`,
`@group`/`@binding`, or entry point of its own. This mirrors
`coverage_result`/`apply_coverage_alpha`'s own Rust-side signature exactly
(`pixel`/`memory`/mode bits in, a result struct out), rather than inventing
a new call shape, and is callable from a future `@fragment` entry point via
WGSL's ordinary function-concatenation build seam — the same mechanism
`shaders/triangle_pipeline_fragment.wgsl`'s own header already documents for
`color_combiner.wgsl`. `coverage.rs` exposes it as a new constant,
`COVERAGE_FRAGMENT_FN_WGSL` (`include_str!`), re-exported from this crate's
root alongside the existing `COVERAGE_WGSL`/`COVERAGE_ENTRY_POINT`
constants. The coverage `@compute` entry point assembles its source from
the header, body, and tail files in [`src/shaders/fragment/`](src/shaders/fragment/).

The new function ports the **complete** four-way `cvg_dst` match
(`Clamp`/`Wrap`/`Full`/`Save`) — there is no honest partial port of
`evaluate`, since the reference's own `coverage_result` is one function body
with one `match`. `Clamp`/`Wrap` are transcribed but, per the boundary
below, not independently GPU-differentially validated by this slice.

**Tests.** Naga parse/validation and textual structural guards (the exact
`Full`/`Save` destination-assignment literals, the exact
`coverage_alpha`/`coverage_times_alpha_value` rounding-formula expressions)
mirror the sibling file's own existing convention. The load-bearing addition
is a CPU-vs-WGSL differential over a frozen fixture partition matching the
implementation card's own §4: `cvg_dst=Full` crossed with `pixel.count()` ∈
{0,1,4,8}, `memory.count()` ∈ {0,8} (proving `memory` is ignored under
`Full`), and every `image_read_enabled`/`force_blend`/`antialias_enabled`
combination (`destination=Coverage::FULL` unconditionally, `wraps`/
`blend_enabled` still asserted per `coverage_result`'s unconditional first
three statements); `cvg_dst=Save` crossed with `pixel.count()` ∈ {0,4,8},
`memory.count()` ∈ {0,3,8} (literal hand-supplied stand-ins for a future
framebuffer read, not claimed to come from one) and the same mode-bit
combinations (`destination=memory` unconditionally); and the four
`coverage_times_alpha`/`alpha_coverage_select` composition cases applied on
top of a `Full`-mode `destination=8`, including the sequencing-discriminator
case (`coverage_times_alpha=true, alpha_coverage_select=true` ->
`adjusted_coverage=6, adjusted_alpha=191` — a wrong implementation reading
the raw `destination` instead of the already-times-alpha-adjusted coverage
here would produce `alpha=255`, not `191`). Every fixture case is computed
three independent ways and asserted equal: the frozen, hand-derived expected
values; the Rust oracle (`coverage_result`/`apply_coverage_alpha`,
`#[cfg(test)]`, no GPU); and the new WGSL function itself, executed on a
real native adapter through a minimal `#[cfg(feature = "host-gpu-tests")]`
compute-shim harness — a throwaway `@compute` entry point that calls
`coverage_fragment_fn` directly per fixture case and reads its result struct
back via a storage buffer. That harness is new test-only scaffolding; it
does not claim the function runs inside any real fragment shader (see
Nonclaims below). The harness ran 10 consecutive times from a clean process
each time on this crate's certified M2.2 Metal adapter, all passing, with no
`NoAdapter` fallback observed.

**`Clamp`/`Wrap` GPU-validation boundary, stated explicitly.** The new
function's `Clamp`/`Wrap` branches are transcribed (the function is a
complete port of `evaluate`, not a partial one) but **not** independently
validated against a real GPU-sourced `memory: Coverage` value by this
slice's test suite — both modes need a real prior-frame/prior-draw coverage
read, which is exactly the framebuffer-read problem this slice exists to
route around (see Nonclaims below). A future slice resolving that problem
should extend this fixture to cover `Clamp`/`Wrap` with a real GPU-sourced
`memory` value at that time; until then, treat `Clamp`/`Wrap` as
"implemented but GPU-unvalidated," not "missing."

**Nonclaims.** This slice does not touch `targets/triangle_pipeline/`,
`shaders/triangle_pipeline_{fragment,vertex}.wgsl`, or `production.rs` — no
triangle drawn through the real production pipeline has its coverage
computed or written by this slice, and no bind-group/uniform layout for the
mode bits or the fragment's own rasterized `pixel` coverage count is decided
here. Three other lanes claim (or reserve) those files concurrently as of
this slice's freeze (varying-UV committed-TMEM texture sampling into the
production triangle draw path, `TextureRectangle`/`TextureRectangleFlip`
decode admission, and the alpha-compare fragment-callable seam immediately
above); this slice is independent of all three — it touches none of their
claimed paths and requires nothing any of them produce. The deferred
wire-in step (adding a `CoverageModeBits`-shaped bind-group entry or uniform
field to `triangle_pipeline_fragment.wgsl`, calling this function from
`fs_main`, deciding how the fragment's own rasterized coverage count is
sourced, and — the hard part — deciding the coverage-buffer write mechanism,
since a standard `discard`-based fragment shader cannot express "write
coverage but suppress color") becomes safe to dispatch once the contested
lanes' own diffs are known, so this new function can be composed into them
without reopening any lane's in-flight work — not attempted in this slice.
Also out of scope, matching the port card: the `memory: Coverage` source
for any mode (the framebuffer-read problem itself, named and deferred, not
solved, here), `CoverageMask`/`attribute_sample` (the 8-sample checkerboard
mask and its partial-coverage attribute-point policy — a separate,
rasterizer-level, still-unwired concern), `depth_mode`/`blend`/
`alpha_compare`'s equally-unwired or separately-owned characterized seams,
RT64 pixel/visual parity, and any performance or throughput claim.

## T3 Phase A/B: the production raw-DPC `WgpuBackend`

Separately from the M-numbered lineage above (a different migration track:
`docs/DESIGN.md`'s "Production raw-DPC seam" sections), T3 Phase A adds
`PendingTmemTransaction::into_physical_successor`, and T3 Phase B adds the
`production` module's concrete `WgpuBackend`, which owns
`fn64_render::RawDpcCoordinator<PhysicalTmemState>` and implements
`RenderBackend`'s `plan_raw_dpc`/`execute_raw_dpc`/`publish_raw_dpc` raw-DPC
production trio. `plan_raw_dpc` drives T1's real decoder/push loop
(`raw_dpc::production_adapter`); `execute_raw_dpc` reaches plan contents
exclusively through `BoundSubmittedRawDpc::execution_view` (never a bare
`SubmittedTicket`) and stages every load through a new, additive
`PhysicalTmemState::stage_neutral_transfer` counterpart to the existing
decoder-typed `stage_transfer` -- required because a production caller
cannot obtain the private `SubmittedTicket`/`BoundTmemTransfer` pair that
method needs, by the production seam's own design; `publish_raw_dpc` is
exactly `self.coordinator.prepare_publication(publication).commit()`. Scope
is TMEM-only, no-FullSync, no-guest-write, headless: no ABI/T4 ingress, no
visible presentation, no raster parity, no native GPU testing.
`WgpuBackend::process_task`/`present` are honest named rejections. See
`docs/DESIGN.md`'s "T3 Phase A/B" section for the full account.

**Raw-DPC carry-in is one stream-time snapshot.** `plan_raw_dpc` decodes a
whole packet and then folds its `RdpStateDelta` into durable state before
`execute_raw_dpc` walks the sealed plan. The executor therefore never seeds
individual registers from that already-folded state. Immediately before the
fold, it captures one typed `RawDpcCarryIn` containing the tile table,
`OtherMode`, combine mode, primitive/environment/blend/fog colors, scissor,
and color image; `PlanCollector` accepts that value as its sole carry-in seed
and advances it in command order. This prevents a later `SetCombine` or
`SetPrimColor` in the packet from changing an earlier draw. A GPU-free
regression establishes flat white Primitive state in packet A, then submits a
CI4 texrect before black Primitive/Texel0 state in packet B and proves from
`(A-B)*C+D` that only the second rectangle reads Texel0.

## Depth: full four-mode compare/update (`depth_mode`)

`depth_mode` extends `depth_strict_less`'s smallest-slice foundation to the
full RDP depth-mode dispatch the port card's §4 "Depth compare/update"
describes: all four `ZMODE_*` variants (`state::DepthMode::{Opaque,
Interpenetrating, Translucent, Decal}`, reused directly from this crate's
existing `OtherMode` decode layer, not redefined) and their exact
comparison/update semantics, plus the coverage-wrap tightening
`depth_coverage_decision` layers on top of the plain per-mode test. It is a
literal, self-contained re-expression of `fn64-render-reference`'s
`depth::{relations, mode_passes}` (`crates/fn64-render-reference/src/depth.rs`)
and `raster::coverage::depth_coverage_decision`
(`crates/fn64-render-reference/src/raster/coverage.rs:39-59`), following
`depth_strict_less`'s established convention: a typed CPU oracle
(`DepthRelations`, `DepthModeDecision`, `relations`, `mode_passes`,
`depth_mode_decision`) plus a matching WGSL compute-shader seam
(`DEPTH_MODE_WGSL`, entry point `DEPTH_MODE_ENTRY_POINT`), citation comments
in place of a cross-crate dependency (`fn64-render-wgpu` still has no
dependency on `fn64-render-reference`).

**Behavior.** `relations()` computes the four Programming Manual Chapter 15
Equations 5-9 signals (`memory_is_max`, `farther`, `nearer`, `in_front`) from
a fragment's already-decoded Z/DeltaZ and a memory sample's Z plus *stored*
four-bit DeltaZ exponent — the reference's own asymmetric signature is
preserved exactly: `pixel_delta_z` is a direct `u16` value, while
`memory_encoded_delta_z` is the packed exponent decoded internally via
`decode_delta_z` before the two deltas are compared, because the memory side
is only ever available in its packed `EncodedDepth` form. `delta_z_max` is
the larger of the two decoded deltas; `farther`/`nearer` use `u32`
`saturating_add`/`saturating_sub` unconditionally (not just within the RDP's
documented 18-bit convention — `pixel_z`/`memory_z` are plain `u32`, and the
WGSL companion emulates true saturation, not a range-restricted
approximation, so it cannot silently wrap on out-of-convention input).
`mode_passes()` is Chapter 15 §15.7's exhaustive four-way dispatch — Opaque
and Interpenetrating both accept `relations.nearer` (delta-tolerant
correlation), Translucent requires the strict `relations.in_front`, and Decal
requires `relations.farther && relations.nearer && !relations.memory_is_max`
— with no default/fallthrough arm, so a hypothetical fifth mode fails to
compile rather than silently reusing an existing arm.

**Coverage-wrap tightening.** `depth_mode_decision()` layers
`depth_coverage_decision`'s wrap-aware override on top of `mode_passes()`:
Opaque and Interpenetrating combined with `coverage_wraps=true` tighten the
delta-tolerant `nearer` test to the strict `in_front` test
(paraLLEl-RDP `depth_test.h`, `overflow ? front : nearer`); Interpenetrating
combined with `coverage_wraps=true` on an `in_front && farther` fragment is
the unpublished coverage-adjustment case -- the Programming Manual's "Blender
Modes and Assumptions" section requires the adjustment but does not publish
its arithmetic, so it is the first-class
`DepthModeDecision::PassWithoutInterpenetrationAdjustment` variant: written
unadjusted, and counted by every caller (`docs/HARDWARE-AMBIGUITY.md`
entry 9). Translucent and
Decal receive no wrap-specific override in the reference, so this port
invents none for them either.

**Scope.** This slice ports the four-mode dispatch and its coverage-wrap
interaction only. Z encode/decode (`EncodedDepth`, `encode_z`/`decode_z`,
DeltaZ *encoding*, as opposed to the already-ported `decode_delta_z`
expansion this module needs for its memory-side argument) remains the
distinct, not-yet-started slice `depth_strict_less`'s README section already
names. Blend, coverage accumulation, alpha compare, dither, the
framebuffer-read problem, draw-call integration, and native GPU execution are
out of scope — this module only decides `Pass`/`Reject`/`Unsupported`, never
a byte write. It consumes `crate::state::DepthMode` as its mode parameter
without redefining or re-exporting it, and does not modify `state.rs`.

## Raw RDP triangle command decode

`raw_dpc::triangle` (re-exported as `RawTriangle`/`TriangleFlags`/
`RawWord`/`CoefficientWords`/`DepthWords`/`triangle_word_count`/
`TriangleDecodeError`) decodes all eight raw RDP triangle opcodes
(`0x08..=0x0f`), and `RawDpcCommandKind` gained a `RawTriangle(RawTriangle)`
variant so `decode_raw_dpc` admits them like every other command kind. Field
layout, block order, and the base(4)/shade(8)/texture(8)/depth(2) 64-bit
word counts come from the permitted MIT RT64 source (`src/hle/rt64_rdp.h`'s
`RDPTriangle` enum and `triangleBaseWords`/`triangleShadeWords`/
`triangleTexWords`/`triangleDepthWords`; `src/gbi/rt64_gbi_rdp.cpp`'s
`getTrianglePointers`/`decodeTriangles`) and the public SGI *RDP Command
Summary* triangle command sections; `fn64-render::raw_rdp_command_width`
already proved the exact eight stride values this decoder decodes against,
and a colocated test cross-checks the two tables agree for every opcode.

What is decoded: the low three opcode bits (Depth/Textured/Shaded, RT64's
`RDPTriangle` bit layout); tile index and mip level; the right-major (flip)
bit; signed YL/YM/YH; signed Q16.16 XL/XH/XM and their three edge slopes
(dXL/dY, dXH/dY, dXM/dY); every present raw shade, texture, and depth
coefficient word, retained as opaque `RawWord` pairs (no float conversion,
no per-channel/per-axis field splitting). A truncated command slice is
rejected before any optional block is read -- the length is checked once,
against the caller-supplied exact width, before any word is interpreted.

What is explicitly not yet done: no float conversion of any coefficient
(shade/texcoord/depth base+slope math stays RT64's job, ported separately
and named distinctly if it lands -- see the next section, which is exactly
that follow-on), no edge walk, no scanline/coverage generation, no
rasterization, no RDP state-machine transition (the base Edge command
carries no `RdpState` field any neighbor command already models), no
clipping/scissor, no texture sampling, no combiner/blender/depth/target
write, no GPU pipeline, no production-dispatch wiring (the T1
`production_adapter` seam rejects `RawTriangle` exactly like `NoOp`/
`SetOtherMode`/`FillRectangle`/`FullSync` -- loudly, as `UnadmittedRawDpcCommand`,
never silently dropped), and no RT64 parity or performance claim of any
kind.

## RGB dither and RGBA16 quantization (`rgb_dither`)

`rgb_dither` is a characterization-first literal port of the permitted MIT
RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
`src/shaders/Formats.hlsli`: `DitherPatternBayer`, `DitherPatternMagicSquare`,
`DitherPatternIndex`, `DitherPatternValue`, and the non-HDR integer tail of
`Float4ToRGBA16`. Like `depth_strict_less` and `alpha_compare`,
`fn64-render-wgpu` has no crate dependency on `fn64-render-reference`, so this
is a self-contained re-expression citing RT64's source directly, not a
re-derivation of the reference's own `apply_rgb_dither`/
`ordered_rgb_dither_threshold` (`crates/fn64-render-reference/src/raster/blend.rs:24-69`).
It is not wired into any draw path, `state.rs`, or the blender/depth/coverage/
alpha-compare modules.

**Selector and threshold lookup.** `dither_pattern_value(pattern, x, y,
noise)` selects a `DitherThreshold` (an invariant-carrying `0..=7` newtype,
private field, only constructible via its own checked `try_new` or this
module's own exhaustive-by-construction branches) under
`crate::state::RgbDither`'s four wire-decoded variants, reused directly
rather than redefined: `MagicSquare`/`Bayer` read a literal 4x4 ordered tile
at `dither_pattern_index(x, y)` (RT64's own `((coord.y & 3) << 2) + (coord.x &
3)`, row-major); `Noise` returns the caller-supplied `DitherNoiseByte`'s low
three bits; `Disabled` returns zero. RT64's `coord` is an unsigned `uint2`
with no negative representation; this port's `x`/`y` are `i32` and wrap
negative screen coordinates with `i32::rem_euclid` before indexing (matching
this crate's own `alpha_compare.rs`/`ordered_dither_threshold` and the
admitted reference's `x.rem_euclid(4)` precedent) rather than reproducing
HLSL's unsigned-cast reinterpretation, which is not itself RT64-observed
behavior since RT64's shader never receives a negative coordinate at the type
level — this is a documented, honestly-labeled extension beyond the ported
source, not an inherited RT64 fact. The WGSL companion mirrors this with an
explicit `euclid_rem4` helper, since WGSL's `%` truncates toward zero like C
(not Rust's `rem_euclid`) and would otherwise wrap negative coordinates
incorrectly.

**Matrix cross-check against the existing reference oracle (a characterized
frontier, not a resolved one).** This module independently transcribes RT64's
flat 16-element tables and compares them cell-by-cell against
`fn64-render-reference`'s existing `[[u8;4];4]` `MAGIC_SQUARE`/`BAYER`
tables (`blend.rs:29-30`, duplicated at `alpha_compare.rs:161-162`):
Both **MagicSquare** and **Bayer** are byte-identical at every cell against
`fn64-render-reference/src/raster/blend.rs` and the N64 RDP hardware tables
(`paraLLEl-RDP` [MIT], `ares` [ISC], `n64brew.dev`, and RT64 [MIT]), pinned by
`magic_square_matches_reference_oracle_at_every_cell` and
`bayer_matrix_matches_reference_oracle_at_every_cell`.

**Quantization: `quantize_post_float_rgba16_non_hdr`.** The quantizer and its
WGSL companion live in `fn64-rt64-characterization`, which consumes the
backend's checked `DitherThreshold` and shared selector. This function is
deliberately *not* named or shaped like a complete `Float4ToRGBA16` port: it
takes no `float4` and performs none of RT64's float rounding. RT64's real
signature is `Float4ToRGBA16(float4 i, uint dither, bool usesHDR)`, and three
float-facing steps precede the integer tail this module actually covers:

1. `r/g/b = round(clamp(i.r * 255.0f, 0.0f, 255.0f))` — a no-op identity for
   any value that already started as a `u8` RGBA8888 working channel (this
   crate's existing convention, matching `alpha_compare.rs`/`coverage.rs`);
   this module's `Rgba16QuantizeInput.r/g/b: u8` fields assume that identity
   rather than re-deriving it from a float.
2. `cvgModulo = round(i.a * cvgRange) % 8`, where `cvgRange` is
   `usesHDR ? 65535.0f : 255.0f` — **the HDR branch (`usesHDR == true`) is
   out of scope.** This crate has no HDR target format yet
   (`crate::state::ColorImage`/`PixelSize` do not encode one), and porting
   `65535.0f` would require inventing HDR coverage semantics this slice has
   no authority for. The function instead takes an already-checked
   `CoverageModulo8` (an invariant-carrying `0..=7` newtype, same
   private-field/`try_new` shape as `DitherThreshold`) rather than a raw
   alpha float or an unchecked byte — RT64's `cvgModulo` for the
   `usesHDR == false` case only, where `round(i.a * 255.0) % 8` is exactly an
   8-bit alpha channel's low three bits when `i.a` is an exact `u8/255.0`
   value. A future HDR-target slice must port the `usesHDR == true` branch
   separately; this module does not stub, approximate, or silently normalize
   it.
3. `int cvgModulo = ... % 8` is a signed-`int` HLSL modulo; `CoverageModulo8`
   sidesteps the signed/unsigned distinction entirely rather than
   re-deriving it, and its private field statically excludes values a
   `% 8` result could never produce.

From `cvgModulo` onward the ported arithmetic is exact bounded-integer, no
float rounding: `a = (cvgModulo & 0x4) ? 1 : 0`; each channel
`min(channel + dither, 255) >> 3` (saturate at 255, then truncate — not
round — to 5 bits); pack as `(r << 11) | (g << 6) | (b << 1) | a`
(`Formats.hlsli:95-106`). Both `DitherThreshold` and `CoverageModulo8` are
opaque outside this module: a caller cannot construct an out-of-range value
and feed it to the packer, and `try_new` rejects `>= 8` loudly rather than
masking or saturating (AGENTS.md "loud traps, no silent shrugs") — exercised
by hostile-input tests at the exact `7`/`8` boundary for both types.

**Tests.** Exhaustive/literal coverage includes: independent transcription
checks pinning both flat tables against the pinned source; the matrix
cross-check above; every `RgbDither` selector mode including noise-byte and
coordinate independence checks; index periodicity and negative-coordinate
wrapping (including `i32::MIN`/`i32::MAX` boundaries); every 8-bit channel
value against every `0..=7` threshold (256×8 exhaustive); saturation-at-255
(not wraparound) and truncation-not-rounding cases; full RGBA16 packing
including the R11/G6/B1/A0 bit-layout, all-ones/all-zero boundaries, and
independent per-channel dither application; `DitherThreshold`/
`CoverageModulo8` boundary and hostile-rejection tests at `7` (accepted) and
`8` (rejected); and a naga-validated WGSL companion (`rgb_dither.wgsl`) with
the same structural-guard/mutation-detection pattern as `alpha_compare.wgsl`.

**Scope.** This slice covers literal RGB-dither selection and the
`Float4ToRGBA16` non-HDR post-float integer tail only. Out of scope: the
HDR coverage-range branch; RGBA32/other target-format packing; where in the
fragment pipeline RGB dither is actually applied (this crate has no
combiner→blend→dither pipeline ordering yet — see the port card's own
step-10-of-10 placement, `alpha_compare.rs`'s module doc); triangle/rectangle
rasterization; fragment ordering; framebuffer ownership; production DPC
integration; depth/coverage/blend/combiner composition; VI; and native GPU
execution. This module does not modify `state.rs`, `blend.rs`, or any other
existing blender/depth/coverage/alpha-compare/triangle file.
## Raw RDP triangle decoded-to-three-vertices conversion

`raw_dpc::triangle_vertices` (re-exported as `decode_triangle_vertices`/
`TriangleVertices`/`TriangleVertex`) is the literal, characterization-first
Rust port of RT64's `decodeTriangles` fixed-point-to-vertex conversion --
the part of that function between its edge/coefficient reads and its
`state->rdp->drawTris(...)` call. It consumes one already-decoded
`RawTriangle` (the previous section's decoder) and a caller-supplied
`texture_perspective` boolean (RT64's `G_TP_PERSP` OtherMode read, decoded
by the caller -- this module performs no OtherMode decode of its own) and
returns exactly three `TriangleVertex` values, in RT64's exact
`workBufferIndex + 0/1/2` write order: vertex 0 is `(x1, y1 = yh)`, vertex 1
is `(x2, y2 = yl)`, vertex 2 is `(x3 = xl, y3 = ym)`. Source:
`src/gbi/rt64_gbi_rdp.cpp`'s `decodeTriangles`, permitted MIT RT64 pinned by
`docs/rt64/RT64-PORT-AUTHORITY.md` at commit
`5473732a822a4423b5696e7cb18fecc425a59875`.

What is reproduced bit-for-bit: RT64's `int16_t v = (w & 0x0000FFFF) << 2
>> 2;` for each wire YL/YM/YH half before dividing by `4.0f`. `w` is
`DisplayList::w0`/`w1`, a `uint32_t`, so both shifts are unsigned logical
shifts on the masked `uint32_t` value; `>>2` exactly undoes `<<2` (nothing
is shifted out, since the masked value never exceeds `0xFFFF`), so the
expression reduces to `w & 0xFFFF` before its narrowing conversion to
`int16_t` -- a plain 16-bit reinterpret, bit-identical to
`RawTriangle::yl()`/`ym()`/`yh()`'s existing `i16` accessors, and *not* the
14-bit sign extension an initial reading of the shift amounts might
suggest (a dedicated hostile test proves the two disagree across every
case where bits 14:15 matter, and that this module takes the 16-bit path);
the Q16.16 `/65536.0f` conversion for XL/XH/XM and their slopes; the
`floorf(yh)` y-floor and the H/M-line x-intercepts (RT64 computes but never
reads `mIntercept`/`l_intercept` again -- this module computes and discards
them identically, for the same reason: literal characterization, not a
functional dependency); the shared `dy_1`/`dy_2`/`dy_3`/`dx_3` coefficients
every optional block's math is built from; the shade/texture half-word
coefficient reconstruction (`((a>>16)<<16)|(b>>16)` / `((a&0xFFFF)<<16)|
(b&0xFFFF)` per RT64 word pair, words 0/2 for base, 1/3 for dx, 4/6 for de --
words 5/7, RT64's commented-out "dy" lane, are provably dead and covered by
a test that mutates them and asserts no change); shaded color normalized by
`1/255.0f`; textured coordinates for both perspective (divide by W, scale by
`1024.0f`, with W itself `65536000.0f / w`) and non-perspective (`*1024.0f /
16384.0f`, W fixed at `1.0f`) modes; and depth's `1/65536.0f/32768.0f`
scale. Optional-block absence reproduces RT64's exact defaults: zero color,
zero texcoord with W = `1.0`, and zero depth.

IEEE f32 results -- including the `+infinity` a zero-W perspective divide
produces, and any NaN a degenerate input can produce -- are preserved
exactly as RT64's own division produces them; no defensive fallback,
clamp, or NaN guard is added anywhere RT64 does not have one. The module's
test suite includes an oracle deliberately written as a second, independent
implementation (a flat `(u32, u32)` word array and hand-rolled bit tests
rather than the typed `RawWord`/`CoefficientWords` API or any of this
module's own helper functions) so a bug shared between the port and its
test would have to appear independently in both.

What is explicitly not yet done: no OtherMode/`RdpState` integration of any
kind (the `texture_perspective` bit is caller-supplied, not decoded here),
no rasterization, no edge walk, no clipping/scissor, no draw call, no GPU
buffer or pipeline, no combiner/blender/depth-compare/coverage/target
write, no batching beyond the one `RawTriangle` supplied, and no RT64
parity or performance claim. RT64's own `// TODO do more than 1 tri at a
time` is observed behavior in the source, not authority to silently drop
triangles here -- this function converts exactly the one triangle it is
given.
## Fragment constant registers: SetEnvColor/SetPrimColor/SetBlendColor/SetFogColor/SetPrimDepth

`state.rs` gains five new typed value types -- `Color4` (shared by
`SetEnvColor`/`SetBlendColor`/`SetFogColor`), `PrimLod` and `PrimColor` (for
`SetPrimColor`), and `PrimDepth` (for `SetPrimDepth`) -- and `RdpState`/
`RdpStateDelta`/`StagedRdpState` each gain matching `env_color`/`prim_color`/
`blend_color`/`fog_color`/`prim_depth` fields and accessors, threaded through
`fork_for_decode`/`apply` exactly like the pre-existing `other_mode`/
`color_image`/`fill_color` fields. `raw_dpc::mod` gains five opcode constants
(`SET_ENV_COLOR`/`SET_PRIM_COLOR`/`SET_BLEND_COLOR`/`SET_FOG_COLOR`/
`SET_PRIM_DEPTH`) and five matching `RawDpcCommandKind` variants, decoded by
`decode_stream`'s existing per-command match using the same `w0`/`w1`
two-32-bit-word extraction every other single-word command already uses; the
T1 `production_adapter` rejects all five exactly like `NoOp`/`SetOtherMode`/
`SetColorImage`/`SetFillColor`/`FillRectangle`/`FullSync`/`RawTriangle` --
loudly, as `UnadmittedRawDpcCommand`, never silently dropped.

This is a literal, characterization-first port of RT64's five setters
(`RDP::setEnvColor`/`setPrimColor`/`setBlendColor`/`setFogColor`/
`setPrimDepth`, `src/hle/rt64_rdp.cpp:837-968`) and their wire-word
extraction (`GBI_RDP::setEnvColor`/`setPrimColor`/`setBlendColor`/
`setFogColor`/`setPrimDepth`, `src/gbi/rt64_gbi_rdp.cpp:95-133`), pinned
commit `5473732a822a4423b5696e7cb18fecc425a59875` per
`docs/rt64/RT64-PORT-AUTHORITY.md`. Opcode values (`G_SETENVCOLOR=0xfb`,
`G_SETPRIMCOLOR=0xfa`, `G_SETBLENDCOLOR=0xf9`, `G_SETFOGCOLOR=0xf8`,
`G_SETPRIMDEPTH=0xee`, `src/shared/rt64_f3d_defines.h:145-157`) match the
public SGI *RDP Command Summary*'s "Set Environment Color"/"Set Primitive
Color"/"Set Blend Color"/"Set Fog Color"/"Set Primitive Depth" command
spellings; all five mask to the `RDP_SYNC_LOAD..=0x3f` single-64-bit-word
stride `fn64-render::raw_rdp_command_width` already assigns them, so no
width-table change was needed.

**Color decode (`Color4`, `SetEnvColor`/`SetBlendColor`/`SetFogColor`).**
Each of these three commands' second wire word (`w1`) is the entire payload:
RT64 reads `((color >> 24) & 0xFF)` as red, `>> 16` as green, `>> 8` as
blue, and `>> 0` as alpha, then divides each by `255.0f`. `Color4::rgba8`
reproduces the raw big-endian byte order (matching this crate's existing
`FillColor::rgba32`); `Color4::normalized` reproduces the exact `/255.0`
division as a separate derived accessor, so the raw wire bytes stay
mechanically auditable alongside the float RT64 actually consumes.

**`SetPrimColor` (`PrimColor`, `PrimLod`).** Unlike the other three color
setters, `RDP::setPrimColor` takes three parameters staged together:
`lodFrac`/`lodMin` (from `w0`) and `color` (from `w1`). RT64's own GBI-layer
comment is load-bearing and is preserved verbatim in `PrimLod`'s doc
comment: "While the manual states that lodMin has 8 bits of precision, the
RDP only uses 5 of them" -- `w0` bits 0:7 are the full `lodFrac` byte
(`p0(0, 8)`), but `w0` bits 8:12 are the *only* `lodMin` bits consulted
(`p0(8, 5)`); bits 13:15 of the public 8-bit `lodMin` field are decoded but
discarded, never folded into the 5-bit value. `PrimLod::lod_frac_normalized`
and `lod_min_normalized` reproduce RT64's `lodFrac / 256.0f` and
`lodMin / 32.0f` exactly.

**`SetPrimDepth` (`PrimDepth`).** `w1` bits 16:31 are `z`, bits 0:15 are
`dz` (`p1(16, 16)`/`p1(0, 16)`), matching this crate's existing
`FillRectangle`-style split-word convention. `RDP::setPrimDepth` then masks
`z` to `0x7FFFU` -- **15 bits, not 16** -- before normalizing by
`1.0f / 32767.0f`; `dz` uses the full `0xFFFFU` 16-bit mask and normalizes
by `1.0f / 65535.0f`. `PrimDepth::from_wire` reproduces the asymmetric mask
exactly (`z & 0x7fff`, `dz` unmasked because `p1(0, 16)` is already exactly
16 bits), and a dedicated test proves the wire word's top bit is discarded
even when every other bit is clear.

Nonclaims: no combiner, blender, or depth *consumer* reads these five
registers yet (they are decode/state-storage only, matching this crate's
existing `OtherMode`/`ColorImage`/`FillColor` precedent); no triangle or
rasterizer integration; no GPU or native execution of any kind; no
production-dispatch admission (the T3/T4 seam still rejects all five exactly
like every other still-unadmitted command kind, so a real ABI-driven
submission containing any of these five commands cannot reach a backend
through the production path); and no RT64 parity or performance claim.

## Raw RDP TextureRectangle decode and six-vertex conversion

`raw_dpc::texture_rectangle` (re-exported as `RawTextureRectangle`/
`RawTextureRectangleError`/`texture_rectangle_vertices`/
`TextureRectangleVertex`/`TextureRectangleVertices`/
`TEXTURE_RECTANGLE_COMMAND_BYTES`) is a literal, characterization-first Rust
port of the raw RDP TextureRectangle/TextureRectangleFlip command decode
(opcodes `0x24`/`0x25`) and RT64's deterministic rectangle-to-six-vertex
setup. `production_adapter.rs`'s `push_decoded_raw_dpc` now admits
`RawDpcCommandKind::TextureRectangle` into the sealed plan: it resolves
`texture_rectangle_vertices` against the `OtherMode` current at the
command's own stream position (the register's all-zero power-on value if
no `SetOtherMode` has been issued yet), treats a degenerate/empty
rectangle (`texture_rectangle_vertices` returning `None`, matching RT64's
`FixedRect::isEmpty()` early return) as a valid 0-triangle hardware draw,
and splits the six returned vertices into two three-vertex
`RdpTriangleCommand` pushes sharing one `location`/cloned `raw_words` and one
`TriangleSource::TextureRectangle`/`viewport: Some(vertices.viewport)` pair —
the same `Copy` `RectViewportPixels` value on both halves, since RT64
computes `viewportRect` once per draw call, not once per triangle.

The raw-DPC journal intersects an admitted texrect's pixel viewport with the
staged `SetScissor`, the color-image width, and the configured positive target
height through the same clipping helper as the CPU texrect rasterizer. Both
triangle halves retain the original viewport so clipping preserves the
texture-coordinate origin. A proven-empty intersection completes with zero
accesses and skips rasterization. Fully clipped planned texrects retire before
draw-state and sampler setup, matching the `AGENTS.md` 0-pixel draw rule. A
configured zero-height color target still reaches the `ZeroExtent` refusal.

Source: the permitted MIT RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`).
Wire-field layout comes from `src/gbi/rt64_gbi_rdp.cpp`'s `texrectLLE`/
`texrectFlipLLE` (the raw/LLE wire-decode variants a raw-DPC command stream
actually carries, not the HLE `texrect`/`texrectFlip` that read from a live
RSP `DisplayList**` cursor) and `DisplayList::p0`/`p1`
(`src/gbi/rt64_gbi.cpp`: `((w0 >> pos) & ((0x01 << bits) - 1))` /
`((w1 >> pos) & ((0x01 << bits) - 1))`). The vertex conversion comes from
`src/hle/rt64_rdp.cpp`'s `RDP::drawTexRect` (the copy-mode `dsdx`/`lrx`/
`lry` mutation) and `RDP::drawRect` (fill/copy UL rounding, `FixedRect`
construction, `width`/`height`, `lrs`/`lrt`, `vFractionOffset`, and the six
`triPosFloats`/`triColorFloats`/`triTcFloats` vertex writes), plus
`src/common/rt64_common.cpp`'s `FixedRect::isEmpty`/`left`/`top`/`right`/
`bottom`/`width`/`height` (the bounded default-alignment quarter-pixel
rounding this module ports).

**Decode.** `RawTextureRectangle::decode(opcode, command)` accepts opcode
`0x24` or `0x25` and exactly `TEXTURE_RECTANGLE_COMMAND_BYTES` (16) bytes,
rejecting a wrong opcode before the length is checked and a wrong length
before any word is read. The wire shape is two 64-bit words: word 0's low
half carries `lrx`/`lry` (matching this crate's existing `FillRectangle`
decode of the same shape in `raw_dpc::mod`), word 0's high half carries
`tile`/`ulx`/`uly`, and word 1's two halves carry signed 16-bit
`uls`/`ult`/`dsdx`/`dtdy`. `flip` is not a wire bit: it is derived solely
from which of the two opcodes was decoded (RT64 dispatches `texrectLLE`
with `flip = false` and `texrectFlipLLE` with `flip = true`), exactly as
the pinned source does.

**Conversion.** `texture_rectangle_vertices(rectangle, cycle_type)` accepts
a caller-supplied `state::CycleType` (RT64: `otherMode.cycleType()`,
performing no OtherMode decode of its own) and reproduces, in order: copy
mode's `dsdx >>= 2; lrx |= 3; lry |= 3;`; fill-or-copy mode's `ulx &= ~3;
uly &= ~3;` UL rounding; `FixedRect`'s exact `isNull`/`isEmpty` check
(`ulx > lrx || uly > lry`, then `lrx == ulx || lry == uly`) with no
`movedFromOrigin`/`ExtendedAlignment` origin-stack offset applied (see
Nonclaims); `left`/`top`/`right`/`bottom`'s `(coordinate + 3) >> 2`
quarter-pixel rounding, both ends of both axes always using RT64's
`width(true, true)`/`height(true, true)` ceiling variant; the UV
width/height swap under `flip`; `lrs`/`lrt`'s exact `<<7`, multiply, `+`,
`>>7` operation order; `vFractionOffset`'s `(uly & 0x3) ? (dtdy >> 5) /
32.0f : 0.0f` (reading the *already* fill/copy-rounded `uly`, so
`vFractionOffset` is always exactly `0.0` in fill or copy mode, matching
the pinned source's own mutate-in-place `uly` parameter); and RT64's exact
six `triPosFloats`/`triColorFloats`/`triTcFloats` push order (two
triangles, always the same four clip-space corners and all-zero color,
with `flip` swapping only the texcoord pairing). A reversed or
zero-width/-height rectangle returns `None` -- the exact reproduction of
RT64's `if (drawRect.isEmpty()) { return; }` early return, not a silently
renormalized rectangle. IEEE f32 results (including infinities a
degenerate perspective-adjacent shift/divide can produce) are preserved
exactly as RT64's own arithmetic produces them; no defensive fallback is
added anywhere RT64 does not have one.

**Tests.** Independent oracle re-deriving every formula from the raw wire
bytes and the RT64 source text (i64/f64 internally, narrowing to i32/f32
only where RT64's own `int32_t`/`float` locals narrow) without calling any
production helper; both opcodes; all-zero/max coordinate and tile fields;
signed `uls`/`ult`/`dsdx`/`dtdy` boundaries including `i16::MIN`/`MAX`;
every high wire-prefix combination decoding identically once masked;
wrong-opcode and one-byte-short/oversized rejection; flip/nonflip and
copy/noncopy/fill combinations; fractional UL Y and the exact
`vFractionOffset` value including its always-zero fill/copy case; negative
`dsdx`/`dtdy` arithmetic-right-shift semantics; reversed and
zero-width/zero-height rectangles observed as `None`, not silently
normalized (including a case where copy mode's `lrx |= 3`/`lry |= 3`
mutation turns an otherwise-empty rectangle nonempty); exact six-vertex
position/color/order; `<<7`/multiply/`>>7`/`/32.0` operation-order
sensitivity checks; and a source-shape/mutation sweep (swapped word
halves, unsigned-vs-signed field misinterpretation, a missing copy
mutation, and a missing flip swap) each proven to disagree with the
correctly-mutated oracle path.

**Production admission.** Once admitted, both triangle halves of a
`TextureRectangle`/`TextureRectangleFlip` draw the same real GPU pipeline
`RawTriangle` does: `production.rs`'s `draw_admitted_triangles` maps every
collected draw (rectangle halves and ordinary triangles together, in stream
order) into one `TriangleFixture` each, sets each fixture's `is_rect` flag
from `draw.source == TriangleSource::TextureRectangle` (the vertex shader's
`RasterParams.is_rect` gate, `shaders/triangle_pipeline_vertex.wgsl`), and
derives each fixture's `screen_scale`/`screen_offset` from the draw's own
`viewport` when present (RT64's `convertViewportRect`) or the identity
placement `RawTriangle` has always used when absent. The whole batch then
submits through exactly one `TrianglePipelineRenderer::submit_triangles`
call — one shared render pass, one clear, no reordering — so a rectangle's
two triangles and any other triangles in the same `execute_raw_dpc` call all
survive into one `last_triangle_draw()` output; submitting them separately
would re-clear the target between draws and discard all but the last. A
pre-submit mapping refusal (for example `BlendRequiresFramebuffer`) surfaces
before any fixture reaches the GPU; a batch submission or shader-status error is only
detected after real GPU submission (`complete()` observes real output), but
`self.triangle_draw_output` is never touched until every stage succeeds, so
a failure anywhere leaves the prior successful value in place, unchanged.

The CPU color-target executor uses the same decoded endpoints and destination
row plan for both opcodes. For `TextureRectangleFlip`, it transposes the
screen-axis stepping: S advances down rows and T advances across columns,
while ordinary `TextureRectangle` keeps S across columns and T down rows.

**Nonclaims.** No scissor-rectangle intersection and no `movedFromOrigin`/
`ExtendedAlignment` origin-stack offset (RT64's `drawRect` applies both
before constructing its `FixedRect`; this module builds the `FixedRect`
directly from the wire/copy-mutated coordinates -- the exact bounded
default RT64's own `FixedRect` type performs, not an invented alignment or
scissor correction). No texture sampling or TMEM read of the rectangle's own
texel content, no VI/presentation, no full RT64 parity, and no performance
claim of any kind. `RDP::updateCallTexcoords`'s tracked-tile texcoord
bookkeeping and the scissor-intersected `intU1`/`intV1`/`intU2`/`intV2`
branch are workload/tile-tracking side effects this pure conversion has no
state to attach to and does not reproduce.

## RT64 fragment PRNG (`random`)

`fn64_rt64_characterization::random` is a characterization-first literal port of the permitted MIT RT64
Rust-port source pinned at commit `5473732a822a4423b5696e7cb18fecc425a59875`
(`docs/rt64/RT64-PORT-AUTHORITY.md`), `src/shaders/Random.hlsli` (SHA-256
`6ce04cebcd02f7269464684f60c1448e8fb2d0d172d93b8860ff1cca5a114fb9`): `initRand`,
`nextRandUint`, and `nextRand`. Its permitted call sites were read directly
from the same pinned local checkout (SHA-256-verified against
`RasterPS.hlsl`'s already-pinned `957b2834…` digest in
`docs/rt64/RT64-PORT-AUTHORITY.md`): `src/shaders/RasterPS.hlsl`,
`PostBlendDitherNoisePS.hlsl`, `FbReinterpretCS.hlsl`, `FbWriteColorCS.hlsl`,
and `DebugPS.hlsl` — every one uses the `backoff` default of `16` explicitly,
never a different literal. Like `depth_strict_less`, `alpha_compare`, and
`rgb_dither`, `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`, so this is a self-contained literal re-expression
citing RT64's source directly.

**API.** [`RandomState`] wraps its `u32` generator word in a private field —
a caller cannot construct one from an arbitrary integer, and a produced
sample (`f32`, `next_unit_float`'s bare return type) can never be confused
with a state. The only public constructors are `init_with_backoff(val0,
val1, backoff)` (the literal three-argument `initRand`) and `init(val0,
val1)` (the observed-default `backoff = 16` convenience form every named
call site actually uses — HLSL default arguments have no Rust equivalent).
`next_uint(&mut self)` is `nextRandUint`'s in-place `s = 1664525u * s +
1013904223u`. `next_unit_float(&mut self) -> f32` is `nextRand`: advances via
`next_uint` first, then returns `float(s & 0x00FFFFFF) / float(0x01000000)`
from the *already-advanced* state — both the 24-bit mask and the exact
`0x01000000` f32 divisor are ported as RT64's own literals, not simplified to
an equivalent shift or a different power-of-two false economy. `raw(self) ->
u32` is a read-only accessor matching the permitted overlay's own
`Fn64RdpTakeFragmentNoiseSample`'s `sample.raw = fragmentRandomState`
(`crates/fn64-render-rt64/ffi/fn64_rt64_raster_ps_overlay.hlsli:16-19`); there
is no `from_raw` constructor, since no surveyed call site ever reads a
generator word without first producing it through `init`/`init_with_backoff`.

All arithmetic is wrapping `u32`, matching HLSL `uint`'s defined
modular-add/multiply/shift semantics exactly — `backoff == 0` performs the
loop's zero iterations and returns `val0` unmodified, and `nextRandUint`'s
multiply-add wraps at the `u32` boundary rather than panicking or saturating.

**Tests.** Independent literal characterization (every expected value
hand-derived by a from-scratch reference implementation outside this crate,
never by calling `RandomState`'s own methods): `backoff` 0/1/16 at zero, max,
and mixed seeds; `u32` wrap boundaries for both `initRand`'s internal
arithmetic and `nextRandUint`'s multiply-add; first and multi-step
`nextRandUint`/`nextRand` sequences; the exact masked numerator and its f32
quotient. Caller-shaped fixtures reproduce each named call site's exact seed
composition (`RasterPS`'s `frameCount`/pixel-product seed with sequential
combiner-then-alpha-compare draws proving order-sensitivity; three-channel
sequential draws for `PostBlendDitherNoisePS` and `DebugPS`; the distinct
flat-index vs. coordinate-product seed shapes for `FbWriteColorCS` and
`FbReinterpretCS`). Mutation-shaped tests target swapped `v0`/`v1` update
constants, wrong shift direction, non-wrapping arithmetic, wrong update
order, mask/denominator drift, and return-before-advance. A bounded
Rust-vs-WGSL differential parses the retained `random.wgsl` into Naga IR and
cross-checks its literal hex/decimal constants and exposed function names
against the Rust side, plus a small deterministic seed×backoff grid run
against a from-scratch reference formula — this crate has no native-adapter
execution path for WGSL (matching `rgb_dither.rs`'s precedent), so this is a
structural/textual differential, not a GPU-executed one.

**Scope.** This module characterizes `Random.hlsli` in isolation. It does
not wire into `combiner`, `alpha_compare`, `rgb_dither`, any
shader-pipeline/draw-path, `raw_dpc`, `state.rs`, `tmem`, the ABI/runtime, or
any native GPU execution. It makes no randomness-quality claim (this is
RT64's own PRNG, transcribed exactly, not evaluated), no silicon/hardware
claim (the RDP's real noise generator remains unpublished, per
`docs/RDP-SILICON-VECTORS.md`), and no parity or performance claim. This
module does not modify `state.rs`, `combiner.rs`, `alpha_compare.rs`,
`rgb_dither.rs`, or any other existing file.

## Texture-coordinate generation (`texture_gen`)

`fn64_rt64_characterization::texture_gen` is a characterization-first literal port of the permitted MIT
RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
`src/shaders/TextureGen.hlsli`: `normalizeSafe` (lines 9-17) and
`computeTextureGen` (lines 19-34). Like `depth_strict_less`, `alpha_compare`,
and `rgb_dither`, `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`, so this is a self-contained literal re-expression
citing RT64's source directly.

**`normalize_safe`.** Returns `v / length(v)` when `length(v) > 0`, and `v`
unchanged otherwise -- covering both the zero vector (`length == 0`) and any
vector whose length is `NaN`: IEEE-754 `NaN > 0` is `false`, so HLSL's
`if (l > 0)` and this port's plain `f32` `>` both fall through to the
unchanged branch identically, with no special-case added for `NaN`.

**`compute_texture_gen`: the `mul(vector, matrix)` operand order.** RT64's
own pinned source tree calls `mul` two different ways: `RSPWorldCS.hlsl`
calls it matrix-first (`mul(worldMats[i], float4(pos, 1.0))`, the
column-vector convention), while `TextureGen.hlsli` calls it vector-first
(`mul(float4(lookAt.x, 0.0f), worldMatrix)`, the row-vector convention).
HLSL's `mul(x, y)` overload resolves structurally on argument shape, not a
project-wide convention, so both calls are individually well-defined but
compute the transpose of each other. This module ports `TextureGen.hlsli`'s
own literal row-vector form exactly as written (`result[c] = sum_r x[r] *
y[r][c]`) rather than reconciling it with the other file's opposite
convention -- reconciling the two would be silently changing the ported
arithmetic, not preserving it.

**Arithmetic, in RT64's exact operation order.** Each `RSPLookAt` axis is
transformed by the caller-supplied row-major `WorldMatrix`, `normalize_safe`d
on its `.xyz`, then `dot`ted against `inputNormal` to produce `texgenUV.x`/
`texgenUV.y`. Both scalars are `clamp`ed to `[-1, 1]` **unconditionally,
before** branching on `texture_gen_linear` -- the clamp is not
mode-conditional. Linear mode: `acos(-texgenUV) * 325.94932` (RT64's own
comment: `1024 / PI`, kept as the pinned source's literal digit sequence
rather than a runtime-computed `1024.0 / PI`, since both spellings round to
the same `f32` value and this port preserves RT64's cited literal text).
Non-linear mode: `texgenUV += (1, 1)` then `texgenUV *= 512.0`, reproduced as
the same two separate ops rather than a fused single expression. Finally,
regardless of mode: `(inputUV / 65536.0) * texgenUV`.

An independently-derived Rust oracle (`compute_texture_gen`) is matched by an
owned, Naga-validated WGSL transcription (`fn64-rt64-characterization/src/shaders/texture_gen.wgsl`,
`TEXTURE_GEN_WGSL`, entry point `TEXTURE_GEN_ENTRY_POINT`); neither is
compiled into any pipeline or wired to a draw path, matching
`alpha_compare.wgsl`/`rgb_dither.wgsl`'s precedent.

**Tests.** Independent hand-derivation of `normalize_safe` across zero,
unit-axis, arbitrary, and negative-component vectors; a `NaN`-length case
distinguishing the IEEE-754 comparison from a special-cased guard; identity-
and rotation-matrix `compute_texture_gen` cases with independently computed
expected values; both linear-mode boundary dot products (`-1`, `0`, `+1`)
matching `acos`'s known values at those points; non-linear-mode positive,
negative, and zero dot products; a structural test that a non-symmetric
matrix distinguishes row-vector from column-vector `mul` (so a silently
transposed operand order fails loudly); signed and zero UV-scale cases; and
the same naga parse/validation/structural-guard/hostile-mutation WGSL
pattern used by `rgb_dither.wgsl`.

**Scope.** No RSP lookat-matrix derivation (`RSPLookAt` is caller-supplied,
matching this module's pure value-in/value-out convention), no world-matrix
upload/storage-buffer plumbing, no vertex-shader integration, no
combiner/texture-sample consumption of the returned UV, no draw-path or
production-DPC wiring, and no RT64 visual/pixel/silicon parity or
performance claim. This module does not modify `state.rs` or any other
existing file besides `lib.rs`'s module registration and re-exports.

## `FloatToUINT8`/`Float4ToRGBA32`/`AlphaDitherValue` (`formats_dither`)

`fn64_rt64_characterization::formats_dither` is a characterization-first literal port of the permitted
MIT RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
`src/shaders/Formats.hlsli`'s three remaining unported primitives:
`FloatToUINT8` (line 67), `Float4ToRGBA32` (lines 122-127), and
`AlphaDitherValue` (lines 41-54). Like `depth_strict_less`, `alpha_compare`,
`rgb_dither`, and `random`, `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`, so this is a self-contained literal re-expression
citing RT64's source directly.

**API.** `float_to_uint8(f32) -> u8` is `round(clamp(i, 0.0f, 1.0f) *
255.0f)`: clamp first, scale, then round-half-to-even (`f32::round_ties_even`,
matching HLSL `round`'s tie-breaking, not `f32::round`'s round-half-away-from-
zero). `float4_to_rgba32(r, g, b, a) -> Rgba32Packed` packs four independently
quantized channels into one `u32`, `r` in the high byte and `a` in the low
byte -- no cross-channel coupling, unlike `Float4ToRGBA16`'s
alpha-as-coverage-modulo special case. `alpha_dither_value(color_dither_bit,
alpha_dither, x, y, noise) -> u8` selects a `0..=7` alpha-dither threshold: it
reuses `crate::rgb_dither::dither_pattern_value`/`RgbDither` for the
`Pattern`/`InversePattern` ordered-tile lookup (RT64's own
`AlphaDitherValue` calls `DitherPatternValue` internally) rather than
re-transcribing the Bayer/MagicSquare tables a third time, and reuses
`crate::state::AlphaDither` for the mode selector (its wire encoding --
`0=Pattern,1=InversePattern,2=Noise,3=Disabled` -- is byte-identical to
`Formats.hlsli`'s own `PATTERN`/`NOTPATTERN`/`NOISE`/`DISABLE` switch cases).
`InversePattern` is the literal bitwise `(~DitherPatternValue(...)) & 7`, not
a `7 - threshold` rewrite, even though both forms agree for every in-range
3-bit input.

`AlphaDitherValue` (this module's `alpha_dither_value`) is distinct from the
already-landed `crate::alpha_compare::apply_alpha_dither`: the latter ports a
different, higher-level RT64 function (`RasterPS.hlsl`'s alpha-dither
reduction, sourced from `fn64-render-reference`'s `blend.rs:75-103`) that
rounds a full eight-bit alpha down to a five-bit blender input; this module's
function is the lower-level `Formats.hlsli` primitive that selects a raw
`0..=7` threshold, structurally parallel to `DitherPatternValue`
(`crate::rgb_dither::dither_pattern_value`) rather than a duplicate of
`apply_alpha_dither`.

An independently-derived Rust oracle is matched by an owned, Naga-validated
WGSL transcription (`fn64-rt64-characterization/src/shaders/formats_dither.wgsl`, `FORMATS_DITHER_WGSL`,
entry point `FORMATS_DITHER_ENTRY_POINT`); neither is compiled into any
pipeline or wired to a draw path, matching `rgb_dither.wgsl`/`random.wgsl`'s
precedent.

**Tests.** Independent hand-derivation of `float_to_uint8` at every
representable byte (exhaustive round-trip), clamp boundaries (including `NaN`,
`+-infinity`), and explicit round-half-to-even fixtures; `float4_to_rgba32`
channel-placement, saturation, and full-word packing cases matched against an
independently composed expected `u32`; `alpha_dither_value`'s four modes each
checked against an independently derived oracle (`Pattern`/`InversePattern`
cross-checked directly against `dither_pattern_value`, `InversePattern`'s
bitwise-not-and-mask independently re-derived via `u32` arithmetic and
separately proven equal to `7 - threshold` for the `0..=7` domain, `Noise`
against `byte & 7`, `Disabled` against a constant `0`); mutation-shaped tests
distinguishing `Pattern` from `InversePattern`, `Disabled` from `Pattern`, and
proving `color_dither_bit` truly switches tables; and the same naga
parse/validation/structural-guard/hostile-mutation WGSL pattern used by
`rgb_dither.wgsl`/`random.wgsl`.

**Scope.** This module characterizes `Formats.hlsli`'s three named primitives
in isolation. It does not wire into `combiner`, `alpha_compare`, `rgb_dither`,
`random`, any shader-pipeline/draw-path, `raw_dpc`, `state.rs`, `tmem`, the
ABI/runtime, or any native GPU execution. It makes no parity or performance
claim. This module does not modify `state.rs`, `combiner.rs`,
`alpha_compare.rs`, `rgb_dither.rs`, `random.rs`, or any other existing file
besides `lib.rs`'s module registration and re-exports.

## `EndianSwapUINT16`/`EndianSwapUINT32`/`EndianSwapUINT` (`endian_swap`)

`fn64_rt64_characterization::endian_swap` is a characterization-first literal port of the permitted MIT
RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
`src/shaders/FbCommon.hlsli:9-33`: `EndianSwapUINT16` (line 10),
`EndianSwapUINT32` (line 19), and `EndianSwapUINT` (lines 23-36). Like
`depth_strict_less`, `alpha_compare`, `rgb_dither`, `random`, and
`formats_dither`, `fn64-render-wgpu` has no crate dependency on
`fn64-render-reference`, so this is a self-contained literal re-expression
citing RT64's source directly.

**API.** `endian_swap_uint16(u32) -> u32` swaps the low two bytes:
`((i << 8) & 0xFF00) | ((i >> 8) & 0xFF)`. `endian_swap_uint32(u32) -> u32`
reverses all four bytes: `((i << 24) & 0xFF000000) | ((i << 8) & 0xFF0000) |
((i >> 8) & 0xFF00) | ((i >> 24) & 0xFF)`. `endian_swap_uint(i, siz) -> u32`
dispatches by pixel size: `Bits4`/`Bits8` are no-ops, `Bits16` calls
`endian_swap_uint16`, `Bits32` calls `endian_swap_uint32`. `siz` reuses the
already-landed `crate::state::PixelSize` enum rather than a raw
`G_IM_SIZ_*` integer, so it is an exhaustive four-variant match with no
wildcard/default arm -- RT64's own `EndianSwapUINT` has an explicit
`default: return 0` case for a `siz` value outside the four known
`G_IM_SIZ_*` encodings, which has no counterpart to port on the **Rust
side** since `PixelSize` cannot represent an out-of-range size in the first
place: a stronger, compile-time guarantee than RT64's own runtime check, not
a divergence from it.

That does not extend to the WGSL companion. `fn64-rt64-characterization/src/shaders/endian_swap.wgsl`'s
`endian_swap_uint(i: u32, siz: u32)` takes an unrestricted `u32`, exactly
like RT64's HLSL, so an out-of-range `siz` is representable there at
runtime -- the WGSL function replicates RT64's `default: return 0` branch
literally rather than inheriting the Rust side's type-level exhaustiveness.
The two sides reject invalid input for different reasons: the Rust API
rejects it at compile time by construction (there is no way to construct an
invalid `PixelSize`), the WGSL function rejects it at runtime with the same
explicit fallback branch RT64 itself uses.

An independently-derived Rust oracle is matched by an owned, Naga-validated
WGSL transcription (`fn64-rt64-characterization/src/shaders/endian_swap.wgsl`, `ENDIAN_SWAP_WGSL`, entry
point `ENDIAN_SWAP_ENTRY_POINT`); neither is compiled into any pipeline or
wired to a draw path, matching `rgb_dither.wgsl`/`random.wgsl`/
`formats_dither.wgsl`'s precedent.

**Tests.** Independent hand-derivation for `endian_swap_uint16` (zero,
known byte-pair swaps, high-bit masking, self-inverse property, and an
exhaustive low/high-byte grid) and `endian_swap_uint32` (zero, known
four-byte reversals, cross-check against Rust's own unrelated
`u32::swap_bytes`, self-inverse property, and a byte-placement grid);
`endian_swap_uint`'s four-way size dispatch checked against
`endian_swap_uint16`/`endian_swap_uint32` directly plus a mutation-shaped
test proving the four sizes are observably distinct dispatch outcomes; the
same naga parse/validation/structural-guard/hostile-mutation WGSL pattern
used by `rgb_dither.wgsl`/`random.wgsl`/`formats_dither.wgsl`; a source-text
guard confirming the WGSL `endian_swap_uint` body's final branch is a bare
`return 0u;` (not a `return i;` no-op) so the default fallback can't
silently regress; and a parser-independent grid differential over a hostile
`siz` set including `4`, `5`, and `u32::MAX` -- values `PixelSize` cannot
represent -- proving the WGSL source's documented branch semantics return
`0` for every one of them, cross-checked against the Rust
`PixelSize`-typed API for every in-range `siz`.

**Scope.** This module characterizes `FbCommon.hlsli`'s three named
endian-swap primitives in isolation. It does not wire into `combiner`,
`formats_dither`, `rgb_dither`, `random`, `raster_vs`, `texture_gen`, any
shader-pipeline/draw-path, `raw_dpc`, `state.rs`, `tmem`, the ABI/runtime, or
any native GPU execution. It makes no RT64 parity or performance claim. This
module does not modify `state.rs`, `combiner.rs`, `formats_dither.rs`,
`rgb_dither.rs`, `random.rs`, `raster_vs.rs`, `texture_gen.rs`, or any other
existing file besides `lib.rs`'s module registration and re-exports.
## Fragment-register-to-combiner-input wiring (`combiner_inputs_from_fragment_registers`)

`combiner.rs` gains one pure conversion function,
`combiner_inputs_from_fragment_registers`, closing the gap the [Fragment
constant registers](#fragment-constant-registers-setenvcolorsetprimcolorsetblendcolorsetfogcolorsetprimdepth)
section above flagged as a nonclaim ("no combiner ... consumer reads these
five registers yet"): it is the first site in this crate that ever
constructs a [`CombinerInputs`] from real decoded fragment-register state
rather than a raw test literal (verified by grepping every existing
`CombinerInputs { .. }` construction site before writing this function --
each one was a hand-picked test fixture).

The exact field mapping is read directly from RT64's own combiner-input
assembly, `RasterPS.hlsl:169-183` (pinned commit
`5473732a822a4423b5696e7cb18fecc425a59875`, `docs/rt64/RT64-PORT-AUTHORITY.md`):

```text
ccInputs.primColor   = instanceRDPParams[instanceIndex].primColor;
ccInputs.envColor    = instanceRDPParams[instanceIndex].envColor;
ccInputs.primLodFrac = instanceRDPParams[instanceIndex].primLOD.x;
```

Cross-checked against where those three right-hand-side values are actually
staged (`RDP::setEnvColor`/`setPrimColor`, `src/hle/rt64_rdp.cpp:838-842,
861-871`): `primColor`/`envColor` are the already-`/255.0`-normalized
`float4` this crate's own [`Color4::normalized`] reproduces exactly, and
`primLOD.x` is `lodFrac / 256.0f`, exactly this crate's
[`PrimLod::lod_frac_normalized`] (reached through
[`PrimColor::lod`]/[`PrimColor::color`]). `env_color`, `prim_color`, and
`prim_lod_frac` are the only three [`CombinerInputs`] fields this mapping
touches; every other field (`tex_val0`/`tex_val1`/`shade_color`/
`key_center`/`key_scale`/`lod_fraction`/`noise`/`k4`/`k5`) is sourced from
texture sampling, vertex interpolation, separate host-tracked RDP state, a
per-pixel GPU LOD derivative, a PRNG draw, and a separate `convertK` table
respectively -- none of them read `env_color`/`prim_color`/`prim_lod_frac`/
`PrimDepth` in RT64's own assembly, so `combiner_inputs_from_fragment_registers`
takes a caller-supplied `base: CombinerInputs` for those fields and only
overrides the three it can actually derive, rather than inventing values for
fields this seam has no authority over.

**Nonclaims.** [`PrimDepth`] is not read here: `rt64_color_combiner.h`'s
`Inputs` struct (the type `ccInputs` is) has no `primDepth` field at all --
`instanceRDPParams[...].primDepth` is read elsewhere in the same shader
(`RasterPS.hlsl:100`, depth testing), a different consumer entirely. This
was verified by grep, not inferred from field-name absence alone.
`PrimLod::lod_min_normalized` (`primLOD.y`) is likewise decoded by this
crate but never read by this specific assembly block, and a dedicated test
proves varying `lod_min` alone leaves the result unchanged. As with every
other module in this crate, there is no `OtherMode` field folded into this
mapping: `RasterPS.hlsl` sets `ccInputs.otherMode` separately, and
`rt64_color_combiner.h`'s own `Inputs.otherMode` field is consulted only for
`cycleType()` cycle-mode dispatch (`runCycle`/`run`), which this crate's
`run_combiner` already takes as an explicit `CombinerCycleMode` parameter,
not a `CombinerInputs` field -- so no `OtherMode` field is reachable from
this mapping's three target fields, and none is threaded through. No
cycle-mode selection, no NOISE/LOD real generation, no texture-fetch
integration, no draw-path or production-dispatch wiring, and no RT64
parity/performance claim.

**Tests.** An independent-oracle test constructs distinct, non-zero
per-byte wire words for `env_color`/`prim_color`/`prim_lod_frac`, computes
the expected normalized floats by hand from those raw bytes
(`byte / 255.0`, `lodFrac / 256.0`) rather than by calling this crate's own
`Color4::normalized`/`PrimLod::lod_frac_normalized` and asserting against
their output, and separately confirms every other `CombinerInputs` field
passes through the caller-supplied `base` untouched. A boundary test covers
the all-zero and all-`0xFF` wire-word extremes, including the `0xFF / 256.0`
corner that never reaches exactly `1.0` (unlike the `/255.0` fields, which
do at `0xFF`). A `lod_min`-invariance test proves varying only `lodMin`
leaves the result identical. A final test exercises `PrimDepth::from_wire`
directly (independent of this function, since it takes no `PrimDepth`
parameter at all) to make the 15-bit-mask omission from this function's
signature a documented, tested API fact rather than a silent gap.

## SetCombine: raw-DPC decode and durable state retention

`raw_dpc`'s decoder admits `SetCombine` (`G_SETCOMBINE` = `0xfc`, masked to
this crate's low-six-bit command field as `0xfc & 0x3f = 0x3c`; public SGI
*RDP Command Summary* "Set Combine Mode" / libultra `gDPSetCombineMode` /
`gsDPSetCombineLERP`), a single 64-bit command word exactly like the other
already-admitted fragment constant registers (`SetEnvColor`, `SetPrimColor`,
`SetBlendColor`, `SetFogColor`, `SetPrimDepth`). `fn64_render::raw_rdp_command_width`
already assigned opcode `0x3c` an 8-byte width before this slice; this slice
adds the decode arm and typed `RawDpcCommandKind::SetCombine(CombineParams)`
variant that consumes it.

**Wire-fidelity property.** `RDP::setCombine` (pinned RT64 commit
`5473732a822a4423b5696e7cb18fecc425a59875`, `src/hle/rt64_rdp.cpp:295-302`)
stores `combineL` as the command's exact first wire word (`w0`) and
`combineH` as the exact second wire word (`w1`) — RT64 never masks or strips
`w0`'s top opcode byte before storing it. This decoder's `SET_COMBINE` arm
reproduces that exactly: it calls `CombineParams::from_wire(w0, w1)` with the
full, unmasked 32-bit `w0` this module already extracted before any opcode
masking, not a "cleaned" value with its top byte removed. A dedicated test
(`set_combine_w0_is_passed_through_completely_unmasked`) proves this with an
exact captured-shaped fixture (`w0 = 0xfc8f_ff1f`, `w1 = 0x88fc_f279`),
asserting `CombineParams::low()`/`high()` equal those words byte-for-byte,
plus independently hand-derived (not self-asserted) `decode_color`/
`decode_alpha` selector results for both cycles.

`combiner.rs`'s `CombineParams::from_wire` — previously `pub(crate)` with an
`#[allow(dead_code)]` marker and a comment stating no opcode handler existed
yet — is now called from exactly this decode arm; its signature and
arithmetic are unchanged, and the selector-decode tables/one-cycle/two-cycle
arithmetic this crate already ported for `CombineParams` remain exactly as
characterized in "Color combiner: one-cycle/two-cycle selector arithmetic"
above. This slice does not add a combiner-evaluation consumer of the newly
decoded state, does not wire `CombineParams` into
`combiner_inputs_from_fragment_registers`, and does not touch
`production_adapter.rs`'s admission logic beyond the strictly-additive match
arms every new `RawDpcCommandKind` variant requires to keep that module's two
exhaustive matches (`opcode_name`, the v11 TMEM-only admission dispatch)
compiling — `SetCombine` is rejected there by the same "outside the admitted
zero-guest-write TMEM/state subset" path every other non-TMEM command kind
already takes, not newly admitted into production.

**Durable state retention.** `RdpState`/`RdpStateDelta`/`StagedRdpState`
each gain a `combine: Option<CombineParams>` field, following exactly the
same "current value + tracked change" shape `env_color`/`prim_color`/etc.
already use: `RdpState::fork_for_decode` copies it, `RdpState::apply` takes
the delta's value when present (last-command-wins within one packet, proven
by `set_combine_sequential_overwrite_last_command_wins_in_one_packet`), and
`RdpStateDelta::set_combine` records only the decoded command
(`set_combine_state_delta_records_only_the_decoded_command`). A dedicated
cross-packet test
(`set_combine_is_retained_as_durable_state_across_a_packet_boundary_with_no_intervening_set_combine`)
proves the retention property the task required explicitly: a `SetCombine`
decoded in packet N is still the active `staged_state().combine()` value read
in packet N+1 after `decode_raw_dpc_after` chaining, with no intervening
`SetCombine` in packet N+1 and packet N+1's own `state_delta().combine()`
correctly reporting `None`.

**Nonclaims.** No combiner-evaluation wiring of the newly decoded state (no
`CombinerInputs`/`run_combiner` call site reads `RdpState::combine` in this
slice), no `production_adapter.rs` admission of `SetCombine` into the v11
TMEM-only production plan, no shader/pipeline/draw-path integration, and no
RT64 pixel/visual/silicon parity or performance claim.

## 2026-08-16: Alpha compare, fragment-callable WGSL seam

Per `/private/tmp/fn64-rt64-alpha-compare-fragment-seam-card.md` (a read-only
planning artifact, not a file committed to this repository): re-expresses
the already-characterized, already-tested RDP alpha-compare arithmetic
(`None`/`Threshold`/`Dither` general gate plus the copy-cycle RGBA16
hard-alpha-bit special case, "Alpha compare (port card §3)" above) as a
plain, fragment-callable WGSL function, alongside the existing standalone
`@compute` seam it already had.

`alpha_compare.wgsl`'s existing `general_compare`/`evaluate` functions take
a single `AlphaCompareInput` struct read from a storage buffer and return
`u32` (`1u`/`0u`), matching that file's `@compute @workgroup_size(64)`
dispatch shape. The new sibling file, `alpha_compare_fragment_fn.wgsl`,
re-expresses the identical arithmetic verbatim as `alpha_compare_fragment_fn`
— an ordinary function taking five scalar `u32` arguments (`mode`, `alpha`,
`threshold_alpha`, `noise_byte`, `copy_cycle_rgba16`) and returning `bool`,
with no `@compute`, `@group`/`@binding`, or entry point of its own. This
mirrors `alpha_compare_value`/`copy_alpha_compare_value`'s own Rust-side
signature exactly, rather than inventing a new call shape, and is callable
from a future `@fragment` entry point via WGSL's ordinary
function-concatenation build seam — the same mechanism
`shaders/triangle_pipeline_fragment.wgsl`'s own header already documents for
`color_combiner.wgsl`. `alpha_compare.rs` exposes it as a new constant,
`ALPHA_COMPARE_FRAGMENT_FN_WGSL` (`include_str!`), re-exported from this
crate's root alongside the existing `ALPHA_COMPARE_WGSL`/
`ALPHA_COMPARE_ENTRY_POINT` constants. The alpha-compare `@compute` entry
point assembles its source from the header, body, and tail files in
[`src/shaders/fragment/`](src/shaders/fragment/).

**Tests.** Naga parse/validation and textual structural guards (the exact
cross-multiply expression, the exact `None`/`Threshold`/copy-cycle literal
returns) mirror the sibling file's own existing convention. The load-bearing
addition is a CPU-vs-WGSL differential over a frozen fixture partition
(Threshold mode's four boundary cases including the non-strict `>=` equal
case; Dither mode's exact `alpha*256 > noise_byte*255` cross-multiply tie
boundary and its neighbors; unconditional `None`-mode pass; and the
copy-cycle RGBA16 hard-alpha-bit special case, including the case that most
sharply distinguishes it from the general `Threshold` path). Every fixture
case is computed three independent ways and asserted equal: the frozen,
hand-derived expected boolean; the Rust oracle
(`alpha_compare_value`/`copy_alpha_compare_value`, `#[cfg(test)]`, no GPU);
and the new WGSL function itself, executed on a real native adapter through
a minimal `#[cfg(feature = "host-gpu-tests")]` compute-shim harness — a
throwaway `@compute` entry point that calls `alpha_compare_fragment_fn`
directly per fixture case and reads its boolean result back via a storage
buffer. That harness is new test-only scaffolding; it does not claim the
function runs inside any real fragment shader (see Nonclaims below). The
harness ran 10 consecutive times from a clean process each time on this
crate's certified M2.2 Metal adapter (`Apple M5 Pro`), all passing, with no
`NoAdapter` fallback observed.

**Nonclaims.** This slice does not touch `targets/triangle_pipeline/`,
`shaders/triangle_pipeline_{fragment,vertex}.wgsl`, or `production.rs` — no
triangle drawn through the real production pipeline is alpha-compare-gated
by this slice, and no bind-group/uniform layout for `threshold_alpha`,
mode, or a per-fragment noise sample is decided here. Two other lanes
already claim those three files concurrently as of this slice's freeze
(varying-UV committed-TMEM texture sampling into the production triangle
draw path, and `TextureRectangle`/`TextureRectangleFlip` decode admission);
this slice is independent of both — it touches none of their claimed paths
and requires nothing either produces. The deferred wire-in step (adding a
bind-group entry or uniform field to `triangle_pipeline_fragment.wgsl`,
calling this function from `fs_main`, deciding the discard-vs-alpha-zero
mechanism for a failed compare, and sourcing `threshold_alpha`/mode/noise
from already-staged `SetBlendColor` state and the fragment's own combiner
alpha output) becomes safe to dispatch once either lane's own
`RasterParams`/`fs_main` diff is known, so this new function can be
composed into it without reopening either lane's in-flight work — not
attempted in this slice. Also out of scope, matching the port card: alpha
dither (`apply_alpha_dither`, a distinct pre-blend mechanism, already ported
but untouched here), `Dither` mode's noise-source architecture (this slice
supplies literal noise bytes only, same as the existing Rust tests),
`depth_mode`/`coverage`/`blend`'s equally-unwired characterized seams, RT64
pixel/visual parity, and any performance or throughput claim.
## 2026-08-16: Published committed-TMEM textured-triangle draw (Option B)

Wires the already-characterized RDP texture-addressing/three-nearest-filter
arithmetic (`tmem/read.rs`+`tmem/sample.rs`) into `targets/triangle_pipeline`'s
previously flat-colored, textureless fragment shader, producing a published,
committed-TMEM, textured triangle for the first time: the fragment shader
runs the ported RDP addressing/filter math per fragment, for real varying UVs
interpolated across a triangle, not a single pre-resolved constant color.
This confirms Option B (the frozen, mandatory design per the implementation
card's §3): the raw committed physical-TMEM byte image and its validity
bitmap are uploaded once per commit generation as **read-only storage
buffers** and sampled by new WGSL functions running per fragment — never a
CPU-resolved RGBA8 image sampled through wgpu's own hardware
`textureSample`/`textureLoad` (Option A, rejected outright: that design never
executes the ported RDP sampling arithmetic per fragment for varying UVs).

**New WGSL module.** `shaders/tmem_sample.wgsl` — a library-only file (no
`@group`/`@binding` entry point of its own besides its module-scope
storage/uniform bindings), concatenated ahead of
`triangle_pipeline_fragment.wgsl`'s `@fragment` wrapper at the same Rust
build seam `color_combiner.wgsl` already uses
(`shader_manifest::triangle_pipeline_fragment_wgsl`). Ports, WGSL-for-Rust,
the same functions this crate's own `tmem/read.rs`/`tmem/sample.rs` already
characterize and test: `relative_axis_coordinate`/`address_axis_texel`
(S10.5 clamp/wrap/mirror/mask), `address_texture_cell_wgsl` (2x2 cell
gather plus 5-bit S/T fractions), `tmem_rgba16_texel_address`/
`tmem_rgba16_byte_address` (tile-relative linear byte address, odd-row XOR4
parity — applied independently per addressed byte, matching
`tmem/read.rs`'s own `read_linear_bytes` exactly, not once on a shared base
address), `decode_rgba16` (byte-for-byte port of
the former direct-decode compute fixture's RGBA5551 expansion), and
`filter_three_nearest_wgsl` (the same fixed-point formula
the former three-nearest compute fixture carried). Scope: RGBA16 direct
format only, matching this slice's own fixed fragment-shader call site —
CI4/CI8/TLUT, RGBA32, IA4/IA8/IA16, I4/I8, and YUV are out of scope.

**Frozen `TmemFirstRowParity::Even`** (this crate's own existing test-fixture
default wherever a caller must supply one without a load-tile-derived value)
for every sample this slice issues — not a claim about hardware's actual
load/render-tile aliasing resolution, which remains genuinely unsettled (see
the M4.3.3d passage this repeats verbatim: "the reference lane derives
parity from the render tile's ULT while pinned RT64's raw-TMEM shader uses
the relative row, and neither settles load/render-tile aliasing on
hardware").

**GPU-side validity-sentinel encoding** (a new, named choice this slice
introduces, not prior art): a parallel bitmap, one bit per TMEM byte
address, packed 32 bits per `u32` word (`tmem/gpu_projection.rs`'s
`TmemGpuProjection`/`TMEM_VALIDITY_WORDS = 128`). Chosen over a
reserved-sentinel-value scheme because a sentinel value would either forbid
a real byte value from ever equalling it or require widening every stored
byte to a larger type; a same-width parallel bitmap instead mirrors this
crate's own CPU-side `valid: Box<[bool; TMEM_LEN]>` shadow array one-for-one
at 1/32 the size a per-byte `u32` flag array would cost.

**Bind-group extension** (`targets/triangle_pipeline/device.rs`): bindings 2/3
(read-only storage buffers, `tmem_bytes: array<u32, 1024>`/
`tmem_validity_words: array<u32, 128>`, matching the former standalone
decode/filter fixtures' storage-buffer
convention, not `texture_2d`/`sampler`) and binding 4 (`TileBindingParams`
uniform — `tmem/gpu_projection.rs`'s host-side mirror of the WGSL struct,
field-for-field in the same declaration order, mechanically proven equal by
`to_bytes_offsets_match_the_wgsl_tile_binding_params_declaration_order`). A
second color attachment (`@location(1)`, `R32Uint`) carries
`tmem_sample.wgsl`'s own `TMEM_SAMPLE_STATUS_*` code per fragment — the
observable-shader-failure-status channel a fragment shader has to report a
per-pixel typed failure back to the CPU; `production.rs`'s
`draw_admitted_triangles` reads this back and turns any non-OK status into
the new `WgpuRawDpcExecutionError::TmemSampleFailed` variant, never silently
accepted.

**Tile-binding snapshot.** `PlanCollector` uses the `SetTile` and
`SetTileSize` values current at each draw's stream position. A raw triangle
or texture rectangle names its tile in its wire words. When that tile lacks
a complete binding, `RetrievedTriangleDraw` carries
`TileBindingParams::unbound()` and the WGSL sampler reports
`TMEM_SAMPLE_STATUS_NO_TILE_BINDING`.

**Production-format rejection.** `TileBindingParams` carries the bound
tile's `format`/`pixel_size` wire codes; `tmem_sample.wgsl`'s
`sample_committed_rgba16_three_nearest` checks both against
`TMEM_IMAGE_FORMAT_RGBA`/`TMEM_PIXEL_SIZE_BITS16` before any addressing math
runs, reporting `TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT` for anything else —
never a silent fallback to treating unknown bytes as RGBA16.

A missing tile snapshot still reports `TMEM_SAMPLE_STATUS_NO_TILE_BINDING`.
The former reversed-extent status (3) is retired. Point and three-nearest
sampling both apply the clamped-axis rule described under M4.3.3d.

**Independent verification against implementation (this slice's own
correction, not a copy of the card's prose):**

- *Per-byte address masking.* The initial WGSL draft computed one shared
  base address for an RGBA16 texel's two bytes and added an offset, which
  disagrees with `tmem/read.rs`'s `read_linear_bytes` exactly at the 0xfff
  TMEM-address wrap boundary (`base` and `base + 1` can straddle it, and the
  odd-row XOR4 exchange must also apply per byte, not once to a shared
  base). Fixed to mask (`& TMEM_ADDRESS_MASK`) and conditionally XOR each of
  the two bytes independently, matching the CPU oracle exactly
  (`tmem_rgba16_linear_base`/`tmem_rgba16_byte_address` in
  `shaders/tmem_sample.wgsl`).
- *Texel-center addressing convention.* This slice's own differential
  fixture initially assumed a texel's own unambiguous sample point was at
  `raw = base_texel*32 + 16` (the implementation card's own stated
  convention). Direct verification against `filter_three_nearest`'s formula
  showed this is wrong: `filter_three_nearest`'s corner weight is 100% at
  `(s0,t0)` only when `sf == tf == 0`, i.e. a texel's own unambiguous
  address is `raw = base_texel*32` — `+16` instead lands exactly halfway
  toward the *next* texel (a genuine four-corner blend). The differential
  fixture and its hand-derived expected colors
  (`production.rs::tests::required_cpu_tmem_oracle_matches_hand_derived_texel_colors`)
  use the corrected convention throughout.
- *LoadBlock row-alignment for a narrow source image.* A 2-texel-wide
  source image cannot produce a whole-8-byte-word row stride
  (`tmem/read.rs`'s `linear_byte_address` requires `line_words * 8` bytes
  per row), so the differential fixture instead uses a 4-texel-wide source
  image (whose natural row width is exactly one TMEM word) and addresses
  only its left 2x2 sub-region as the tile — avoiding an unrepresentable
  fractional `line_words` value the card's literal 2-wide byte string would
  have required.
- *Odd-row XOR4 write/read asymmetry.* `LoadBlock`'s own transfer is always
  one linear run (`tmem/wire.rs`'s `transfer_shape` reports `row_count = 1`
  for every `Block` load, so its own odd-row exchange never fires), but the
  *read* path (`tmem_rgba16_texel_address`) applies the XOR4 exchange to any
  texel whose tile-relative row is odd, under this slice's frozen
  `TmemFirstRowParity::Even`. The differential fixture places its row-1
  source bytes at their post-XOR4 TMEM offsets directly, since the load
  itself never re-orders them.

**CPU-vs-WGSL differential** (`production.rs::tests`, mandatory exit gate):
`required_cpu_tmem_oracle_matches_hand_derived_texel_colors` (CPU-only, no
GPU, runs in every environment) drives this fixture's real production
TMEM-load path through `WgpuBackend::plan_raw_dpc`/`execute_raw_dpc`/
`publish_raw_dpc`, then calls `address_texture_cell`/
`gather_committed_texture_cell`/`filter_three_nearest_committed_cell`
directly at four exact texel-center points (verifying all four fixture
colors independently) plus one hand-derived four-corner blend, with the
arithmetic shown explicitly in the test's own comments, not asserted as a
magic constant.
`required_host_textured_triangle_wgsl_sampling_matches_the_cpu_tmem_oracle`
(`host-gpu-tests`-gated) submits the same committed TMEM through the real
fragment pipeline (`TrianglePipelineRenderer::submit_admitted_triangle`,
reached via a `#[cfg(test)]`-only `WgpuBackend::triangle_pipeline_for_test`
accessor) with a textured triangle whose three vertices carry genuinely
different UVs, and asserts the GPU-observed color at two algebraically
interpolated pixel-center sample points against the same CPU oracle chain.
Both sides are computed independently; the GPU side additionally asserts
every fragment's `tmem_sample_status` readback is `TMEM_SAMPLE_STATUS_OK`.

**Nonclaims.** No RT64 pixel/visual/silicon parity, no guest-visible
publication beyond this backend's own existing `last_triangle_draw()`
diagnostic accessor, no two-cycle combiner/LOD/filter-mode-selection wiring
(this slice hardcodes three-nearest bilerp, matching the existing
`filter_three_nearest_committed_cell` precedent as the most-tested of the
two filter paths), no base-renderer-behavior-matrix row promotion (the new
WGSL addressing/filter functions inherit no independent behavioral
authority of their own — their correctness is established solely by the
CPU-vs-WGSL differential above), and no performance/throughput claim (the
CPU-side upload adapter writes the full committed TMEM byte image once per
commit generation change, a correctness/mechanism choice, not a throughput
claim).

**Repair (independent adversarial review, this session): negative-UV
floor-vs-truncation bug in `fs_main`.** `triangle_pipeline_fragment.wgsl`'s
`fs_main` computed `i32(uv.x)`/`i32(uv.y)` directly on the rasterizer's
interpolated `f32` raw S10.5 coordinate before calling
`sample_committed_rgba16_three_nearest_bound`. `i32(f32)` in WGSL truncates
toward zero, not toward negative infinity — for any negative interpolated
coordinate this silently disagreed with the CPU oracle's own
`div_euclid`/`rem_euclid` floor convention (`tmem/sample.rs`'s
`relative_axis_coordinate`, already ported faithfully in
`tmem_sample.wgsl`'s own same-named function, which assumes its `raw_s`/
`raw_t` integer inputs are already floored). Fixed to
`i32(floor(uv.x))`/`i32(floor(uv.y))`. The prior differential fixture
(`fixture_tile_descriptor`, clamp-addressed, `mask_s = mask_t = 0`) could not
have caught this: under clamp addressing every negative `base_texel`
collapses to column/row 0 on both the correct and buggy path, and the
`filter_three_nearest` formula's two branches are provably identical at that
saturated boundary — a clamp fixture cannot discriminate floor from
truncation for negative input, only wrap/mirror addressing can (see
`cpu_oracle_sample_with_tile`'s doc comment in `production.rs` for the full
argument). The repaired differential adds `fixture_wrap_tile_descriptor`
(mask=1 wrap, non-clamp, non-mirror, over the same committed 2x2 RGBA16
texel layout) and two new discriminating assertion points:
- `required_cpu_tmem_oracle_matches_hand_derived_texel_colors`'s own
  `negative_coordinate` assertion (CPU-only, no GPU): raw point `(s=-1,
  t=0)` under the wrap tile, hand-derived to `[247, 8, 0, 255]` (shown
  arithmetic, not a magic constant) — this is the value truncation-toward-
  zero would have gotten wrong (it would instead address `base_texel=0`,
  producing pure red `[255, 0, 0, 255]`).
- `required_host_negative_uv_floors_toward_negative_infinity_not_truncation`
  (`host-gpu-tests`-gated, new test): geometry chosen so the rasterizer's
  own per-fragment interpolation lands the actual `f32` UV at exactly `-0.5`
  at pixel (0,0) (an exact binary value, no rounding drift), exercising the
  real bug site — the fragment shader's own `f32`->`i32` conversion of an
  *interpolated* value, which the CPU-only test cannot reach since it starts
  from an already-integer coordinate. Asserts the real GPU fragment output
  against the CPU oracle's `[247, 8, 0, 255]` at **exact** equality (zero
  tolerance), not the ±2 channel tolerance the pre-existing positive-UV
  differential test uses — the two candidate answers here differ by up to 8
  in one channel, well outside that tolerance, so exact agreement is the
  correct bar at this specific, deliberately-exact-valued point.

Both new assertion points keep every pre-existing positive-UV assertion
unchanged (`required_cpu_tmem_oracle_matches_hand_derived_texel_colors`'s
four texel-center points and the tile-center blend;
`required_host_textured_triangle_wgsl_sampling_matches_the_cpu_tmem_oracle`'s
two positive interpolated points) — this repair is additive, not a
replacement of prior coverage.

**Reliability status, corrected.** The CPU-only half of this repair's
differential (`required_cpu_tmem_oracle_matches_hand_derived_texel_colors`)
has been run a handful of times in this sandbox session — nowhere near
AGENTS.md's 10-consecutive-clean-run bar for a deterministic fix, and this
document does not claim that bar is met. The GPU-side half
(`required_host_negative_uv_floors_toward_negative_infinity_not_truncation`,
like every other `host-gpu-tests` test in this crate) has not executed at
all in this sandbox — `NoAdapter{AnyNative}`, identical to every pre-existing
host-GPU test here, is unsupported-host evidence, not a passing or skipped
GPU claim, and does not count toward any run total. No "10x" or other
throughput/scale claim is made anywhere in this repair; the only "10"
figure that applies to this work is AGENTS.md's *run-count* reliability bar,
and it remains unmet pending a real Metal adapter.

**Repair: `fs_main` sampled TMEM unconditionally, aborting SHADE-only
triangles with no tile bound.** After the coverage/cvg_dst port, the full
host-GPU lib gate failed at
`production::tests::wgpu_backend_draws_a_real_admitted_triangle_matching_the_combiner_oracle`
— a pre-existing SHADE-passthrough fixture (`combine_d=SHADE`, no
`SetTile`/`SetTileSize` issued, so its `TileBindingParams` is
`unbound()`). `fs_main` called
`sample_committed_rgba16_three_nearest_bound` unconditionally, so this
legitimately-textureless triangle hit
`TMEM_SAMPLE_STATUS_NO_TILE_BINDING` and aborted the draw even though its
combiner formula never reads `TEXEL0`/`TEXEL1`.

**Mechanism, not a one-off guard.** `CombineParams::references_texels_in_first_cycle`
(`combiner.rs`) is a selector-reference predicate over the real
`SetCombine` value: true iff any first-cycle color slot (A/B/C/D) decodes
to `ColorInput::{Texel0,Texel1,Texel0Alpha,Texel1Alpha}` or any first-cycle
alpha slot (A/B/C/D) decodes to `AlphaInput::{Texel0,Texel1}`, via the
crate's own existing typed decoders (`decode_color`/`decode_alpha`,
`second_cycle = true` — matching `run_one_cycle`'s own slot-decode call).
Slots A, B, and D are unconditional references whenever they decode to a
texture selector — `run_one_cycle`'s `(A-B)*C+D` formula adds `D`
unconditionally and reads `A`/`B` unconditionally to form the `(A-B)`
term. Slot C is the one narrow exception: it is `(A-B)*C`'s own
coefficient, and `(A-B)` is exactly zero whenever A and B decode to the
same selector, so C only counts as a reference when A and B decode to
*different* selectors. This is a fact about the formula's own coefficient
structure, not an approximation of it or a guess about which fixtures
happen to exist — every SHADE-passthrough fixture in this crate (including
the one that triggered this repair) sets alpha A=B=`COMBINED` and alpha
C=`TEXEL0` (`alpha_input_c`'s own table, index 1 — distinct from
`alpha_input_abd`'s table, where index 1 is `COMBINED`) purely because C's
coefficient is forced to zero, never because the texel value is wanted;
treating C as an unconditional reference the same as A/B/D would report
"texture referenced" for every one of those fixtures and reproduce this
exact bug.

**Wiring.** The predicate is host-serialized into the 48-byte
`FragmentCombineParams` uniform (`targets/triangle_pipeline/params.rs`'s
`fragment_combine_params_bytes`, no new binding): bytes 0..8 unchanged
(`low`/`high`, the raw `SetCombine` wire split), bytes 8..12 the
predicate's result as a `u32` (`texture_referenced`), bytes 12..16
`sampling_flags` (point-sampling bit 0, `is_rect` bit 1, presentation
sprite filter bits 2..4, presentation rectangle UV bounds bit 4), bytes
16..32 `uv_bounds` (`vec4<f32>`), and bytes 32..40 `rect_scale`
(`vec2<f32>`, padded to 48 bytes; bytes 16..48 stay zero when bit 4 is
clear). `fs_main` only calls
`sample_committed_rgba16_three_nearest_bound` when `texture_referenced !=
0u`; when the gate is closed, `tex_val0`/`tex_val1` are the fixed zero
color and the reported status is `TMEM_SAMPLE_STATUS_OK` — sampling is
conditional on selector references, not unconditional. The gate never
suppresses a real texture reference: both of this crate's real textured
differentials (`production.rs`'s TEXEL0-passthrough fixtures, `color_d =
TEXEL0`, an unconditional D reference) still evaluate to
`texture_referenced = 1` and the real sampler still runs for them, loud
failures included.

## 2026-08-17: Production alpha compare in the triangle fragment path

Wires `AlphaCompare::{None,Threshold}` into the real triangle fragment
path (`shaders/triangle_pipeline_fragment.wgsl`'s `fs_main`) as a real
per-fragment discard, reusing already-landed, already-admitted state —
`OtherMode` (previously discarded at `submit_admitted_triangle`'s own
`let _ = other_mode;`) and `SetBlendColor` (already durably retained in
`RdpState`, already admitted into the `RdpStateCommand` stream — no new
admission mechanism needed).

**BlendColor snapshot.** `PlanCollector` captures `G_SETBLENDCOLOR` at each
triangle's stream position. It seeds that register from durable RDP state and
applies any in-packet writes before taking the next snapshot. The register's
power-on value is zero.

**Alpha-compare admission.** The plan walk admits every mode. Wire
encoding 2 maps to `None`. The triangle pipeline evaluates `None` and
`Threshold` and refuses `Dither` by name: it has no fragment-callable noise
feed (`random.wgsl` stays an unwired `@compute`-only characterization shim).
The CPU executors evaluate `Dither` (see "Combiner `NOISE`, `G_AC_DITHER`
and combined-fill texels"). A `Threshold`-mode triangle
before any `SetBlendColor` compares against the blend register's power-on
zero; the `NoBlendColor`, `NoOtherMode` and `NoCombine` refusals this
section once described were all removed for modelling an "unset" register
state the RDP cannot be in.

**WGSL wiring.** `alpha_compare_fragment_fn.wgsl`'s existing
`alpha_compare_fragment_fn` callable (landed characterization-only, port
card `541c5c9e`) is concatenated into the combined fragment source
(`shader_manifest.rs`'s `triangle_pipeline_fragment_wgsl`) after
`tmem_sample.wgsl` and before `triangle_pipeline_fragment.wgsl`'s own
`@fragment` wrapper — reused verbatim, never re-typed inline. New binding
5, `FragmentAlphaCompareParams` (16-byte uniform: `mode`, `threshold_alpha`,
two reserved words), matching this crate's existing pad-to-16-byte-multiple
convention. `fs_main` calls the callable after `run_one_cycle` produces
`result.combiner_color` (the RDP alpha-compare stage's real input is the
combiner's output alpha, not the raw vertex/texel alpha) and discards
before `output` construction — `noise_byte` and `copy_cycle_rgba16` are
always `0u` literals at this slice's call site (no wired PRNG, no
copy-cycle triangle path yet).

**`submit_admitted_triangle` stops discarding `other_mode`.** The method
now derives `FragmentAlphaCompareParams::mode` from
`other_mode.alpha_compare()` (guaranteed `None`/`Threshold`: production
refuses `Dither` by name upstream; this call site itself asserts-unreachable
on `Dither` for defense-in-depth) and takes a new `blend_color:
Option<Color4>` parameter, threaded through `TriangleFixture`'s two new
fields (`alpha_compare_mode`, `blend_color`) into the per-draw uniform
buffer.

**Host GPU evidence.** A new required host-GPU differential
(`targets/triangle_pipeline/tests.rs`) submits two single-triangle draws —
one `None`-mode at a low alpha (must still write, proving `None` never
gates on alpha at all) and one `Threshold`-mode with the same low alpha
against a provably higher `blend_color` threshold (must be discarded,
leaving the `LoadOp::Clear` background and un-written depth untouched) —
mirroring the existing depth-differential precedent's "second triangle
drawn... performing a real GPU discard" shape.

**Nonclaims.** No blend equation, no coverage accumulation, no depth
clip/test wiring — unchanged, still out of scope. The diagnostic GPU draw
refuses `Dither` before submission. The CPU raster now evaluates it under
[hardware ambiguity 13](../../docs/HARDWARE-AMBIGUITY.md). No copy-cycle (`CycleType::Copy`) alpha-compare
special case — this pipeline has no copy-cycle triangle path to hang it
off of yet. No claim that discarded-fragment behavior matches real RDP
silicon pixel-for-pixel — WGSL `discard` is the standard GPU mechanism for
"this fragment contributes nothing," matching alpha-test semantics RT64
itself implements via `clip()`/discard in `RasterPS.hlsl`, but this slice
does not cite RT64's exact discard line.

## 2026-08-17: Production coverage node 1 — `cvg_dst`/coverage-alpha in the triangle fragment path

Wires the existing, already-GPU-differentially-validated `coverage_fragment_fn`
("Coverage, fragment-callable WGSL seam" above) into the real triangle
fragment path (`shaders/triangle_pipeline_fragment.wgsl`'s `fs_main`), the
`Full`/no-image-read subset only. This is node 1 of a three-node production
coverage plan (`.claude-handoffs/production-coverage-node1-card-v2.md`);
node 2 (`memory: Coverage` read/write-back — the framebuffer-read problem
both this file's own coverage sections and the alpha-compare section above
name and defer) and node 3 (`CoverageMask`/geometric sub-pixel coverage
machinery) remain separate, unresolved, out of scope here.

**Two authorities this section keeps explicitly distinct, by design.**

> `CoverageDestination::Full => Coverage::FULL` (count 8) is ported from
> `fn64-render-reference/src/raster/coverage.rs:89` under Programming Manual
> authority — the RDP's real 8-sample full-coverage value. RT64's own
> `CVG_DST_FULL` arm (`RasterPS.hlsl:249-250`, pin
> `f0728a2520d5aa735886240de3fee75cc805f6d6`) writes `7.0f/cvgRange`, one
> coverage unit below this port's value — a known, deliberate RT64
> approximation this port does not reproduce. This slice is
> **hardware-faithful, with RT64 cited only as structural precedent** (the
> alpha-channel-as-coverage-storage *resource choice*, and the fact that RT64
> independently also has no geometric 8-sample source to draw from for this
> mode) — **never as arithmetic authority, and never as a byte-for-byte
> match**. This matches this repo's standing policy of citing RT64 for
> structural/ordering inspiration only, per `RT64-GAP-REGISTER.md`'s existing
> convention.

RT64's real per-fragment order, re-read directly from `RasterPS.hlsl`: alpha
compare (`G_AC_DITHER`/`G_AC_THRESHOLD` discard, lines 204-213) runs first,
its `resultCvg` coverage estimate (lines 215-224, with its own
coverage-threshold discard) is computed second, and the `cvgDst`/
output-alpha composition switch (lines 241-255) runs last, once a fragment
has survived both. This slice's own `fs_main` sequencing — call
`coverage_fragment_fn` *after* `alpha_compare_fragment_fn`'s discard — is
consistent with that real RT64 order, not a divergence from it:

> Coverage/`alpha_coverage_select` composition does not depend on
> alpha-compare's outcome for a fragment that survives it — it only reads the
> already-computed combiner alpha. Sequencing coverage **after**
> `alpha_compare_fragment_fn`'s discard (i.e., call `coverage_fragment_fn`
> last in `fs_main`) avoids computing coverage arithmetic for a fragment about
> to be discarded — a dead-work/performance ordering choice, not a
> correctness-driven one, and this repo's own data-flow argument is
> sufficient on its own to justify the placement independent of any RT64
> citation. RT64's own real order (alpha compare first, coverage estimate
> second, `cvgDst` composition last) is cited here only as contextual
> precedent: this repo's placement (coverage after alpha-compare's discard)
> happens to be consistent with that real order, not a legitimate divergence
> from it.

**WGSL wiring.** `coverage_fragment_fn.wgsl`'s existing `Full`/`Save`
branches (the only independently GPU-differentially-validated ones —
`Clamp`/`Wrap` stay transcribed-but-unvalidated per that file's own boundary
doc) are reused verbatim, concatenated into the combined fragment source
(`shader_manifest.rs`'s `triangle_pipeline_fragment_wgsl`) after
`alpha_compare_fragment_fn.wgsl` and before `triangle_pipeline_fragment.wgsl`'s
own `@fragment` wrapper. New binding 6, `FragmentCoverageParams` (32-byte
uniform: `coverage_destination`, `image_read_enabled`, `force_blend`,
`antialias_enabled`, `coverage_times_alpha`, `alpha_coverage_select`, two
reserved words), the six already-decoded `OtherMode` coverage fields
verbatim, matching this crate's pad-to-16-byte-multiple convention. `fs_main`
calls the callable with `pixel_count = COVERAGE_FULL` (8u) and
`memory_count = 0u` always — this slice's rasterizer produces only
whole-pixel coverage (no `CoverageMask` sub-pixel geometry, node 3) and no
framebuffer-read mechanism exists to supply a real `memory` value (node 2) —
and, when `alpha_coverage_select` is set, overwrites `output.color.a` with
the callable's `adjusted_alpha`; otherwise `output.color.a` stays the
combiner's own alpha unmodified, exactly as before this slice.

**Loud rejection, not silent substitution.** `CoverageDestination::Save`
always, and `Clamp`/`Wrap` whenever `image_read_enabled` is set, panic in
`targets/triangle_pipeline/params.rs`'s `fragment_coverage_params_bytes` before GPU
submission — this pipeline has no framebuffer-read mechanism to supply the
real `memory: Coverage` value those paths need, so a value can never be
honestly synthesized. This is the pipeline's own submission-boundary
enforcement point, independent of alpha-compare admission — `raw_dpc`/`production.rs` are out of this node's scope and are
untouched. With `image_read_enabled` clear, `Clamp`/`Wrap` degenerate to
`pixel` (== `Coverage::FULL`, this slice's only supplied `pixel` value) and
pass through unrejected.

**`TriangleFixture`/`submit_admitted_triangle`.** Six new `TriangleFixture`
fields (`coverage_destination`, `image_read_enabled`, `force_blend`,
`antialias_enabled`, `coverage_times_alpha`, `alpha_coverage_select`),
populated in `submit_admitted_triangle` from `other_mode`'s existing
decoded accessors verbatim — no new admission mechanism, matching this
node's "reuse already-landed, already-admitted state" scope exactly the way
the alpha-compare production section above reused `OtherMode`/`SetBlendColor`.

**Host GPU evidence.** A new required host-GPU differential
(`targets/triangle_pipeline/tests.rs`,
`required_host_ordinary_vs_alpha_coverage_select_writes_distinct_alpha`)
submits two single-triangle draws at the same low combiner alpha (0.2, byte
51) — one with `alpha_coverage_select` clear (must write alpha 51
unmodified) and one with it set against `Full`/`coverage_times_alpha=false`
(must write alpha 255, `coverage_alpha_fn(8)`) — mirroring the alpha-compare
precedent's "real GPU-observed... not the CPU oracle called in isolation"
shape. The required differential test has been added; it has not been run
on a certified Metal adapter in this sandbox (`host-gpu-tests` tests are
`NoAdapter`-unsupported here, identical to every other host-GPU test in this
crate), so native evidence and the 10-consecutive-clean-run bar remain
unrecorded pending the final Metal gate. No passing or skipped GPU claim is
made here.

**Nonclaims.** No `memory: Coverage` source of any kind (node 2, the
framebuffer-read problem, named and deferred here exactly as the
characterization-only coverage section above already deferred it — this
slice does not narrow that frontier, it only routes around it by staying in
the `Full`/no-image-read subset). No `CoverageMask`/geometric sub-pixel
coverage (node 3). No `Clamp`/`Wrap` GPU validation — inherited unchanged
from `coverage_fragment_fn.wgsl`'s own boundary; this slice adds no new GPU
evidence for either mode, only a host-side rejection when they would need
`memory`. No RT64 arithmetic-parity claim for `Coverage::FULL` (see the
7-vs-8 authority statement above) and no RT64 textual-order-replication claim
(see the ordering statement above) — both are structural/contextual
citations only. No blend-equation wiring — `blend: None` still holds at both
`ColorTargetState` sites, so no fixed-function GPU blend consumes
`output.color.a` today; a future blend-wiring slice must be told `.a` may
already carry `alpha_coverage_select`-derived coverage for such triangles,
not raw combiner alpha (the same forward-compatibility note the alpha-compare
section above's coverage precedent already flagged). No RT64 pixel/visual
parity claim, no performance claim.

## 2026-08-17: Production combiner state capture — EnvColor/PrimColor command-time seam

Slice A, sub-step 5a (corrected per independent review): threads
`SetEnvColor`/`SetPrimColor` through the same command-time-snapshot seam
`blend_color` already uses, so a triangle's real `ENVIRONMENT`/`PRIMITIVE`
combiner inputs are typed, captured, and tested — but not yet reaching WGSL.
This slice is `production.rs`/`raw_dpc/triangle_draw_data.rs`-only: no
uniform, no `fs_main` change, no binding slot. It deliberately does not
change any rendered pixel; it only builds the typed seam the WGSL half
(serialized after Coverage Node 1, per the corrected slice plan) will read
from.

**EnvColor/PrimColor snapshot.** `PlanCollector` applies
`RdpStateCommand::SetEnvColor` and `SetPrimColor` in stream order and
snapshots both registers onto each triangle. Durable carry-in seeds the
registers, and both read as zero at power-on. One- and two-cycle combiners
can select `ENVIRONMENT` and `PRIMITIVE` under any alpha-compare mode.

**Wire conversion.** `RdpStateCommand::SetEnvColor { color: NeutralColor4,
.. }` converts via the existing `Color4::from_wire(color.value)`, identical
to `SetBlendColor`'s own conversion. `RdpStateCommand::SetPrimColor { color:
NeutralPrimColor { lod_frac, lod_min, color }, .. }` converts via the
existing `PrimColor::from_wire(w0, w1)`, reconstructing `w0` as `lod_frac as
u32 | (lod_min as u32) << 8` and passing `color` as `w1` directly —
`NeutralPrimColor.lod_min` is already `PrimLod::from_wire`'s masked 5-bit
value (`raw_dpc::production_adapter`'s own `neutral_prim_color` produces it
that way), so shifting it back into wire bit position 8:12 and letting
`PrimColor::from_wire`'s own `& 0x1f` mask apply is idempotent, not a
re-derivation of new masking logic.

**Characterization tests.** Tests cover in-packet updates between two
triangles, durable register values carried into a later packet, and
power-on values before the first register write.

## 2026-08-16: RawTriangle sealed-plan admission

Admits `RawTriangle` into the sealed `ExactRawDpcPlan`/
`production_adapter.rs` production mechanism via a real
`RawDpcSemanticCommandRef::Triangle`/`RdpTriangleCommand`/`push_triangle`
admission path, not a bypass reading `DecodedRawDpc::commands()` directly
(an earlier draft's rejected "escape hatch").

**New types.** `render_ir.rs` gains a third
`RawDpcSemanticCommandRef` variant, `Triangle(&RdpTriangleCommand)`
(alongside `TmemLoad`/`State`; the enum stays `#[non_exhaustive]`), and
`RdpTriangleCommand { location, raw_words, vertices: [NeutralTriangleVertex;
3] }` — deliberately no before/after identity fields: `ExactRawDpcPlanWriter::
finish()`'s access-ordering contract only compares `self.accesses` against
the journal's own access list and has zero coupling to `self.commands`, so a
triangle command pushing zero `ResourceAccess` entries trivially satisfies
it. `NeutralTriangleVertex` mirrors T1's private `TriangleVertex` shape
field-for-field (`fn64-render-wgpu` depends on `fn64-render`, not the
reverse, so the wgpu-crate type cannot be named directly).

**Stream-position `OtherMode` tracking.** `production_adapter.rs` decodes
each triangle against the `OtherMode` current AT ITS OWN STREAM POSITION,
never a later or final value: a local `OtherMode` walked forward through the
push loop, seeded from `decoded.base_state.other_mode()` (the durable RDP
state a caller held before this decode) and updated on every in-plan
`SetOtherMode`. The other-modes and combiner registers are registers with a
defined power-on value, all-zero wire words (`OtherMode::POWER_ON`,
`CombineParams::POWER_ON`; citation on `RdpState` in `src/state.rs`), so a
triangle before any `SetOtherMode` decodes against that value. An earlier
revision rejected it as `TriangleBeforeAnyOtherMode`; that modelled an
"unset" state the RDP cannot be in.

**Variable-width slicer.** A new `triangle_command_raw_words`, keyed off
`fn64_render::raw_rdp_command_width`, since triangle opcodes `0x08..=0x0f`
span 32..176 bytes depending on their shade/texture/depth coefficient flags
— `tmem_command_raw_words`'s fixed-2-word assumption cannot be reused.

**Sealed-plan composition.** `raw_dpc/triangle_draw_data.rs` defines the
`NeutralTriangleVertex` to `RasterVertex` adapter and the per-draw
`RetrievedTriangleDraw` snapshot. `PlanCollector` takes the snapshot at
each triangle's position in the sealed plan. With neither an in-packet write
nor a durable value, `OtherMode` and `CombineParams` snapshot their power-on
values (the earlier `MissingTriangleDrawState` refusal is gone).

**`targets/triangle_pipeline/submit.rs`** gains `TrianglePipelineRenderer::
submit_admitted_triangle` — a thin function accepting real retrieved
vertices/`OtherMode`/`CombineParams` plus caller-supplied
`raster_params`/`extent` and forwarding into the existing `submit_triangle`
entry point. `other_mode` is accepted but not yet consumed: this slice's
vertex shader hardcodes `is_rect=false`/no Z-override, matching the
GPU-pipeline card's own fixed-fixture scope. (Superseded by the
TextureRectangle/Flip admission and batching described in "Raw RDP
TextureRectangle decode and six-vertex conversion" above: `is_rect` is no
longer hardcoded, and `draw_admitted_triangles` now batches every draw in
one `execute_raw_dpc` call into a single `submit_triangles` submission.)

**Out of scope, held (at this slice).** No multi-triangle batching, no texture
sampling/blend/alpha-compare/coverage-write, no two-cycle combiner branch,
no real draw-command-stream/frame assembly. Does not touch `combiner.rs`,
`state.rs`, `fn64-render-reference`, any GPU/WGSL shader file, or
`raster_vs.rs`/`raster_vs.wgsl`.

**Evidence.** 10 consecutive clean `cargo test -p fn64-render-wgpu --lib`
runs (925/925 passed) and 10 consecutive clean runs with `--features
host-gpu-tests` (932/932 passed, real Metal execution evidence for the
end-to-end host-GPU test `required_host_draws_a_real_admitted_triangle_
matching_the_combiner_oracle`, which reaches its sealed plan through a real
`RawDpcCoordinator` — `authority.into_coordinator(())` — not a bare-authority
route, matching how `WgpuBackend` reaches its own plan in production).
`cargo clippy -p fn64-render-wgpu --no-deps --all-targets` clean on both
feature sets. One bounded independent adversarial review ran against the
final diff and reported zero findings at or above its confidence threshold,
after two earlier review passes during implementation caught and fixed real
bugs (the decode-time ordering/silent-default gap, and the retrieval-time
whole-plan-final-value bug, both described above).

## 2026-08-17: Production blend wiring slice 1 — admitted-subset blend-cycle compositing

Wires the already-landed `crate::blend` CPU characterization ("Blender: full
selector/cycle semantics (port-card §1)" above — `blend.rs`,
`shared/rt64_blender.h:68-81,366-504`, pin
`5473732a822a4423b5696e7cb18fecc425a59875`) into the real triangle fragment
path, for the **admitted subset only**: Copy/Fill bypass, and OneCycle/
TwoCycle whose active cycles' `P`/`M`/`B` selectors never name
`BlendColorInput::Framebuffer`/`BlendBInput::FramebufferAlpha`. A triangle
whose real `OtherMode` needs a framebuffer sample is rejected before GPU
submission with a named `WgpuRawDpcExecutionError::BlendRequiresFramebuffer`
error — never silently rendered opaque, never given a manufactured
destination sample. The memory-dependent sub-case (native dual-source
blending under `wgpu::Features::DUAL_SOURCE_BLENDING`, or
`manual_blend_composite`'s integer-arithmetic fallback with a
destination-color read) is explicitly deferred to a follow-up slice — no
dual-source/manual-fallback wiring exists yet in this pipeline.

**Command-time state.** `G_SETBLENDCOLOR` is now tracked unconditionally at
every triangle's command-time position (`PlanCollector.current_blend_color`/
`RetrievedTriangleDraw.blend_color`), not only under
`AlphaCompare::Threshold` as before — both alpha-compare's threshold gate
and the new blend-cycle wiring's `BlendColorInput::Blend` selector read the
same real register value; each consumer validates presence only when its
own selector/mode requires it (a `Threshold` compare with no prior
`SetBlendColor` reads the register's power-on zero). `G_SETFOGCOLOR` is
threaded the same way as a new field (`current_fog_color`/`fog_color`),
mirroring `env_color`/`prim_color`'s existing unconditional
command-time-snapshot pattern exactly — no second register-tracking shape
invented.

**Typed host-side parameter object.** `targets/triangle_pipeline/params.rs` adds
`ResolvedFragmentBlendParams` (cycle count, both cycles' four selectors as
`crate::blend`'s own closed enums, `blend_color`/`fog_color`) and
`fragment_blend_params_bytes`, an 80-byte fixed serialization matching the
new `FragmentBlendParams` WGSL uniform exactly. Built once per admitted
triangle in `production.rs`'s `draw_admitted_triangles`, from
`BlendModeState::cycle_count()`/`cycle()` constructed directly from the
triangle's own decoded `OtherMode` plus its resolved `blend_color`/
`fog_color` — no parallel `OtherMode` decode. Construction only proceeds
after `ResolvedBlendCycle::requires_framebuffer_sample()` has rejected every
active cycle that needs a memory sample; a `cycle_count == 0`
(`ResolvedFragmentBlendParams::NO_OP`) value is the same byte-identical
Copy/Fill bypass every pre-existing fixture already reused unmodified.

**WGSL wiring.** `shaders/blend_fragment_fn.wgsl` (new file, concatenated by
`shader_manifest.rs`'s `triangle_pipeline_fragment_wgsl` after
`coverage_fragment_fn.wgsl` and before the `@fragment` wrapper) is an
ordinary-WGSL re-expression of `blend_fragment`'s admitted-subset control
flow: the sequential 1-or-2-cycle composite, the no-`FORCE_BL` last-cycle
bypass gated on the same `coverage_fragment_fn`-produced `blend_enabled`
value (no second gate), the zero-factor divisor collapse, and the general
`(P*A + M*B) / (A+B)` divide — all restricted to selectors that never read a
destination color; the `Framebuffer`/`FramebufferAlpha` arms are
structurally unreachable (host-rejected before this shader ever runs) and
fall back to a defensive, never-actually-taken value rather than indexing
out of bounds. New binding 8, `FragmentBlendParams`, added at every
bind-group-layout/bind-group site (prewarm and per-draw).

**Shader source hash.** `shader_manifest.rs`'s frozen
`TRIANGLE_PIPELINE_FRAGMENT_SOURCE_SHA256`/`_FIXTURE_SHA256`/`_SOURCE_BYTES`
constants are recomputed and refrozen for the new six-file combined source
(previously five), via this file's existing `#[ignore]`
freeze-print-and-paste convention.
`triangle_pipeline_fragment_matches_frozen_shader_source` checks the
assembled source against the frozen values.

**Out of scope, held (this slice).** The memory-dependent sub-case (§3c of
the originating card): no storage-texture read-back binding, no second
render pass, no native dual-source `@blend_src` output, no
`manual_blend_composite` wiring — naming
`WgpuRawDpcExecutionError::BlendRequiresFramebuffer` is a rejection, not an
implementation of that path. No parity claim against RT64 or real hardware.
No presentation/full-ROM/performance claim.

**Evidence.** `cargo test -p fn64-render-wgpu --lib` clean (1091/1091
passed, 3 ignored freeze-print tests) after refreezing the manifest hash;
`cargo clippy -p fn64-render-wgpu --lib --tests --no-deps` clean (default and
`--features host-gpu-tests`); `rustfmt --check` clean on every file this
slice touches. All three `#[cfg(feature = "host-gpu-tests")]` tests added by
this slice have now run on this crate's certified M2.2 Metal adapter (Apple
M5 Pro): `draw_admitted_triangles_rejects_a_blend_cycle_that_reads_the_framebuffer`
(`production.rs`, 1/1 passed); card §3f's WGSL-vs-Rust differential
(`blend::tests::host_gpu_tests::required_host_fragment_fn_matches_cpu_oracle_across_frozen_fixtures`,
`blend/tests.rs` — a compute shim wrapping `blend_fragment_cycle_fn`
unmodified, dispatched over 11 frozen fixtures spanning Copy/Fill bypass,
both zero-factor collapses, the general divide, both directions of the
two-cycle sequential handoff, the documented fog-then-pass pattern, and the
no-`FORCE_BL` last-cycle bypass, each fixture's expected value computed by
calling `blend_fragment(..., memory: None, ...)` itself — the existing Rust
oracle, not a second formula, 11 fixtures x 4 channels passed); and card
§3f's physical-Metal general-divide draw fixture
(`targets::triangle_pipeline::tests::host_gpu_tests::required_host_general_divide_blend_draw_matches_the_rust_oracle_with_no_memory`,
`targets/triangle_pipeline/tests.rs` — a real `TriangleFixture` draw with a
`Blend`/`Fog`/`Fog`/`One` OneCycle selector combination chosen so neither
zero-factor collapse applies, `force_blend: true` so the last-cycle bypass
does not apply either, real-GPU readback compared against
`blend_fragment(..., memory: None, ...)`, 1/1 passed). 3/3 named tests
passed one run each. The first pre-repair run on this hardware failed the
11-fixture differential: `blend/tests.rs`'s `case_data` packer wrote
`RawCase`'s `src`/`blend_color`/`fog_color` `vec4<f32>` fields at tightly
packed Rust `repr(C)` offsets instead of the WGSL host-shareable layout's
required 16-byte-aligned offsets, so WGSL read `src`/`blend_color`/
`fog_color` starting 8/20/20 bytes earlier than Rust had written them. The
repair moved those three fields to their WGSL-correct offsets 48, 80, and 96
(stride 112 total, `WGSL_CASE_STRIDE`), after which the same run passed
3/3 clean. Final-source reliability then ran those same three exact tests in
10 consecutive fresh-process ordinals on the same Apple M5 Pro: 30/30 test
processes passed with no retry or source change. This satisfies AGENTS.md's
deterministic 10x bar for this bounded slice; it is not a broader parity,
performance, or full-ROM claim.

## 2026-08-17: Framebuffer-blend Slice B — manual destination-color read (plain `Framebuffer` only)

Extends the already-landed "Production blend wiring slice 1" mechanism (§
above) in place — no second uniform, no second entry point, no second
admission predicate — to admit and render the **destination-*color*** half
of the framebuffer-dependent blend selectors:
`BlendColorInput::Framebuffer` on an active cycle's `P`/`M`. The
destination-*alpha* (coverage-count) half, `BlendBInput::FramebufferAlpha`,
remains explicitly deferred and rejected — no coverage-count GPU write
exists anywhere in this crate yet (`coverage_fragment_fn`'s WGSL call in
`fs_main` still hardcodes `memory_count` to `0u`).

**Admission split.** `crate::blend::ResolvedBlendCycle` gains one new method,
`requires_framebuffer_alpha` — `true` exactly when the cycle's `B` selector
is `FramebufferAlpha` — alongside the unchanged
`requires_framebuffer_sample`. `production.rs`'s `draw_admitted_triangles`
now rejects on `requires_framebuffer_alpha` (not the broader
`requires_framebuffer_sample`) and separately computes
`reads_framebuffer_color` (`true` when any active cycle's `P`/`M` is
`Framebuffer`) to thread onto the fixture. `BlendRequiresFramebuffer`'s
`Display`/doc text now says "references `FramebufferAlpha`"; a plain
`Framebuffer`-selecting cycle is admitted, not rejected. The pre-existing
rejection test now exercises a real `FramebufferAlpha` selector (bit 18 of
cycle 1's wire word) instead of the now-admitted `Framebuffer` color
selector it previously (and, since Slice 1 landed, incorrectly) used.

**Typed host-side surface.** `ResolvedFragmentBlendParams` gains one new
field, `reads_framebuffer_color: bool` — `NO_OP`'s only new default is
`false`, so every existing call site compiles unchanged. `fragment_blend_
params_bytes` gains a `row_stride_words: u32` parameter (see "Row stride
correctness" below) and now serializes both of `FragmentBlendParams`'s
`u32` reserved words: `has_framebuffer_color` (was `_reserved_0`) and
`row_stride_words` (was `_reserved_1`); the third (`_reserved_2`) stays
zero/unused. The struct's byte size is unchanged (80 bytes).

**Binding 9 and the snapshot buffer.** A new read-only storage-buffer layout
entry at binding 9 (binding 8 is `FragmentBlendParams`, landed by Slice 1):
`framebuffer_color_snapshot`, one padded-row-stride-packed RGBA8 word per
pixel. A fixture whose `reads_framebuffer_color` is `false` still binds
*some* buffer here (wgpu requires every layout entry to have a resource) —
a single always-allocated 4-byte dummy buffer
(`TrianglePipelineRenderer::framebuffer_color_dummy_buffer`), reused across
every non-reading fixture and every submission, never a per-fixture or
per-submission allocation.

**Pass splitting.** `submit_triangles` was previously exactly one render
pass for the whole `fixtures` slice. A framebuffer-color-reading fixture
must snapshot the color attachment *after* every earlier-ordered draw has
landed and *before* its own draw runs — impossible within an already-open
pass. `split_fixture_runs` (new, pure, independently tested) partitions the
draws into maximal contiguous runs, with every framebuffer-color-reading
fixture a singleton run of its own; a run of only non-reading fixtures still
costs one pass, not one per fixture. Only the first run's color/status/depth
attachments use `LoadOp::Clear`; every later run uses `LoadOp::Load` on all
three — the status attachment's `LoadOp::Load` is load-bearing, since
`complete()`'s single post-loop `status_readback` copy would otherwise lose
every earlier run's `tmem_sample_status` writes. The final three-texture
readback (`complete()`) is unchanged — only how many passes produced the
color texture's content before that readback runs.

**Row stride correctness.** The snapshot buffer is written at
`padded_bytes_per_row`-aligned stride (`wgpu::COPY_BYTES_PER_ROW_ALIGNMENT`-
rounded, the same computation the final color/depth/status readback buffers
already use) but this crate's actual fixture sizes have an unaligned natural
row width (8×8: 32 vs 256 padded bytes/row; 16×16: 64 vs 256) — writing at
padded stride while indexing at `extent.width`-word stride in WGSL would
corrupt every row after row 0. `submit_triangles` computes
`row_stride_words = padded_bytes_per_row / 4` once and threads that single
value into both the serialized uniform and the copy's own `bytes_per_row` —
one source of "width," not two independently computed ones. A CPU-side
layout test (`row_stride_words_differs_from_extent_width_for_both_real_
fixture_sizes`) asserts `padded_bytes_per_row / 4 != extent.width` for both
8×8 and 16×16 and that the serialized bytes carry the former, never the
latter.

**WGSL: extends `fs_main`, no second entry point.** `fs_main` gains one new
`@builtin(position)` parameter and a conditional branch after its existing
`blend_fragment_cycle_fn` call site: when `has_framebuffer_color != 0u`, the
fragment's `(x, y)` position indexes `framebuffer_color_snapshot` at
`y * row_stride_words + x`, decodes the packed RGBA8 word, and calls a new
`blend_fragment_memory_composite_fn` (in `blend_fragment_fn.wgsl`, alongside
the existing `blend_fragment_cycle_fn`/`blend_one_cycle_fn`/
`blend_color_fragment_fn` family) **instead of**
`blend_fragment_cycle_fn` — the two are mutually exclusive per fragment,
matching `blend_fragment`'s own single Rust-oracle dispatch. `pipelines`
stays exactly 4 precreated variants (`DEPTH_STENCIL_VARIANTS`) — no new
pipeline variant is needed since the single entry point handles both cases
via the uniform flag.

`blend_fragment_memory_composite_fn` is a **second, independent
transcription** of `blend_fragment`'s entire cycle loop
(`blend.rs:400-499`), not a post-hoc patch bolted onto
`blend_fragment_cycle_fn`'s already-collapsed two-cycle result — the
admitted-subset function has already discarded the per-cycle `final_alpha`
history and any memory involvement by the time it returns, so a patch
applied afterward cannot reproduce cycle 0's `Combined`-reads-prior-cycle
handoff into cycle 1 or the last cycle's `final_alpha` correctly. It ports:

- The three-way `Framebuffer` dispatch (`cycle.p == Framebuffer` /
  `cycle.m == Framebuffer` / general A/B divide) via a new
  `blend_color_memory_fragment_fn` — `blend_color_fragment_fn`'s
  counterpart, taking one additional `dst_rgb` parameter and returning the
  real destination sample on the `Framebuffer` arm instead of the admitted
  subset's defensive `running_rgb` fallback.
- The no-`FORCE_BL` last-cycle bypass arm (`blend.rs:421-437`) — for the
  last cycle only, when `blend_enabled` is false, evaluates **only** `P`
  (never `M`/`A`/`B`) and sets `final_alpha` to `0.0` iff `P == Framebuffer`
  else `1.0`, a materially different rule from the three-way branch's own
  `final_alpha` derivation. Checked first, mirroring
  `blend_one_cycle_fn`'s own bypass priority but with memory-aware
  arithmetic (`blend_one_memory_cycle_fn`).
- The full final composite (`blend.rs:488-496`), **both channels**: RGB per
  channel as `blender_rgb[c] * final_alpha + dst_rgb[c] * (1.0 -
  final_alpha)`, and a *separately* derived output alpha,
  `255.0 * final_alpha + dst_alpha * (1.0 - final_alpha)` — not `src.a`
  passed through unchanged (drops the destination's own alpha contribution
  whenever `final_alpha != 1.0`) and not `final_alpha` itself returned as
  the alpha channel (conflates the blend fraction with the actual output
  alpha).

**Shader source hash.** `shader_manifest.rs`'s frozen
`TRIANGLE_PIPELINE_FRAGMENT_SOURCE_SHA256`/`_FIXTURE_SHA256`/`_SOURCE_BYTES`
constants are recomputed and refrozen for the extended combined source
(86,405 bytes, up from 75,087), via this file's existing `#[ignore]`
freeze-print-and-paste convention.

**Out of scope, held (this slice).** `BlendBInput::FramebufferAlpha`
(coverage-count reads) — still loudly rejected, now scoped precisely to
that condition rather than over-broadly covering color too. Slice A (native
`DUAL_SOURCE_BLENDING`) — orthogonal, still blocked on the `R32Uint`
second-color-target conflict this crate's status capsule already names.
`coverage.rs`, `alpha_compare.rs`, and the existing
`CoverageDestination::Save`/`Clamp`+`image_read_enabled` panic path are
untouched — `image_read_enabled` adds no admission invariant for this slice
(`blend_fragment`'s Rust oracle never reads it; it is an independent
hardware bit from the blend selectors this slice admits). No RT64 parity
claim, no performance claim (one extra texture-to-buffer copy plus one
extra render pass per framebuffer-color-reading fixture, unmeasured).

**Evidence.** `cargo test -p fn64-render-wgpu --lib` (CPU-only, no
`host-gpu-tests`): 1156/1156 passed, 3 ignored freeze-print tests.
`cargo clippy -p fn64-render-wgpu --lib --tests --features host-gpu-tests
--no-deps` clean on every file this slice touches (two findings fixed
during development: a dead `row_stride_words` field on the since-simplified
`FramebufferColorSnapshot`, and a `needless_range_loop` in the new
pass-splitting draw/bind-group loops, resolved with direct slice
iteration/`zip`). `rustfmt --check` clean on every file this slice touches.

**GPU evidence: unavailable, typed.** This slice's required physical-Metal
nonzero-row differential is written --
`required_host_framebuffer_color_blend_matches_the_rust_oracle_at_nonzero_row`
(`targets/triangle_pipeline/tests.rs`) -- a two-triangle fixture (an opaque
uniform-color destination draw, then a reading draw whose blend cycle
selects `P=Framebuffer`/`M=Framebuffer`), asserting the row-`y>=4` readback
color against `blend_fragment`'s own Rust computation for the identical
selectors/inputs, and folds in both review-required characterization cases
in the same test: the no-`FORCE_BL` last-cycle bypass pair (review Bug A --
asserts `final_alpha == 0.0`/output alpha exactly the destination's alpha
byte when `P == Framebuffer` under `force_blend == false`) and the
memory-alpha-differs-from-source-alpha case (review Bug B -- asserts the
output alpha equals the real two-term composite, distinct from both
`src.a`-passthrough and `final_alpha`-as-alpha). It was not *run* to
completion (10 consecutive clean runs per AGENTS.md's deterministic-fix
bar): this build environment has no GPU adapter for any backend, reproduced
identically by **every** pre-existing `host-gpu-tests` test in this crate --
including tests in `alpha_compare.rs` and `coverage.rs` -- confirming this is an
environmental sandbox limitation, not a regression this slice introduced.
All CPU-derivable evidence (compile, lint, format, and every non-GPU
characterization test named above, including the row-stride layout test,
the run-splitting table test, and the admission-split predicate/fixture
tests) is green; the new differential test panics with the same typed
`NoAdapter` reason as the 32 other `host-gpu-tests` tests, not a distinct
failure. Next slice/session with real Metal hardware access must run this
test 10 consecutive clean times before this mechanism can be marked
hardware-verified.

## RDP LOD-fraction / tile-index selection (`computeLOD`, `texture_lod`)

`texture_lod` is a characterization-first literal port of the permitted MIT
RT64 Rust-port source pinned at commit
`5473732a822a4423b5696e7cb18fecc425a59875` (`docs/rt64/RT64-PORT-AUTHORITY.md`),
`src/shaders/TextureSampler.hlsli:27-72` (`computeLOD`, whole-file SHA-256
`927ca2d1c748862f683b3d6115bc97a56cc2ff343474a641046a64788fecef3a`). Like
`texture_gen`/`math_hlsli`/`color_hlsli`, `fn64-render-wgpu` has no crate
dependency on `fn64-render-reference`, so this is a self-contained literal
re-expression citing RT64's source directly. `TextureSampler.hlsli`'s other
functions (`clampWrapMirrorSample`, `sampleTextureNative`,
`sampleTextureLevel`, `sampleTexture`) all bind `Texture2D`/`GPUTile`/
`RDPTile`/TMEM resources and are out of scope for this literal-CPU-port
slice; only `computeLOD`, the file's one pure scalar/vector formula, is
ported here.

**Reused accessors, no `state.rs` edit.** RT64's `otherMode.textLOD()`/
`textDetail()` map onto this crate's existing `OtherMode::texture_lod() ->
bool` and `OtherMode::texture_detail() -> u8` (`state.rs`), already landed
and unit-tested before this slice. `texture_lod()` reads other-mode high bit
16 (`G_MDSFT_TEXTLOD`) as a bare bit test, which is already
`textLOD() == G_TL_LOD` collapsed to a `bool` (`G_TL_LOD = 1 << 16`,
`G_TL_TILE = 0 << 16` are the field's only two values), so this port's
`uses_lod` is `other_mode.texture_lod()` directly. `texture_detail()` reads
high bits 17:18 (`G_MDSFT_TEXTDETAIL`) already right-shifted to a plain
`0..3` ordinal, so `lodSharpen` is `texture_detail() & 1 != 0`
(`G_TD_SHARPEN = 1 << 17`, ordinal bit 0) and `lodDetail` is
`texture_detail() & 2 != 0` (`G_TD_DETAIL = 2 << 17`, ordinal bit 1). This
slice adds no new `OtherMode` accessors and makes no edit to `state.rs`.

**`inout`/`out` params as an owned return value.** `tileIndex0`/`tileIndex1`
are HLSL `inout` parameters and `lodFraction` is an `out` parameter. This
port follows this crate's established conversion of HLSL out-params to owned
return values: [`LodTileIndices`] carries the caller-supplied
`tile_index0`/`tile_index1` *input*, and [`LodSelection`] is the owned
result. This input/output split matters because RT64's `!usesLOD` branch
writes only `lodFraction = 1.0f` and leaves `tileIndex0`/`tileIndex1`
untouched -- a naive port that defaults them to `0` instead of threading the
caller's prior value through would silently change behavior. `compute_lod`
preserves the pass-through literally.

**Arithmetic, in RT64's exact operation order.** `maxDdUV = max(|ddxUV|,
|ddyUV|)` per component; `maxDst = max(maxDdUV.x, maxDdUV.y) * resLodScale`;
when `lodDetail || lodSharpen`, `maxDst` is further maxed against
`primLOD.y` (and *only* then -- a dedicated fixture proves `primLOD.y` is
inert when neither flag is set, even when it would otherwise dominate).
`tileBase = floor(log2(maxDst))`, `lodFraction = maxDst / 2^max(tileBase, 0)
- 1.0`. Sharpen then may override `lodFraction` to `maxDst - 1.0` (strictly
`maxDst < 1.0`); detail then may replace a still-negative `lodFraction` with
`maxDst` and always advances `tileBase` by one; otherwise (`!lodDetail`) a
`tileBase >= tileMax` clamps `lodFraction` to `1.0`. A final gate --
`lodDetail || lodSharpen` clamps `tileBase` to `>= 0`, else `lodFraction` is
clamped to `>= 0` -- determines which of the two values receives the
non-negative floor. Both tile indices are `clamp(tileBase [+1], 0, tileMax)`.

**No defensive guards the source doesn't have.** `log2(x)` for `x <= 0` is
undefined in the HLSL source; this port lets plain IEEE-754 `f32::log2`
propagate (`0.0 -> -inf`, negative -> `NaN`, `inf -> inf`) rather than
special-casing it, matching `depth_strict_less`'s precedent.
`int(rdpTileCount) - 1` has no guard against `rdpTileCount == 0`, so
`tileMax` can go negative -- preserved rather than clamped away. Two extra
consequences follow directly from admitting these unguarded values, and this
port makes an explicit, literal choice for each:

- HLSL's `clamp(x, lo, hi)` is `min(max(x, lo), hi)` and never panics when
  `lo > hi` (it resolves to `hi`). Rust's `i32::clamp` instead panics on
  `lo > hi`, which `rdpTileCount == 0` (`tileMax == -1`) reaches directly.
  This port defines a small `hlsl_clamp_i32` helper reproducing the
  `min(max(...))` composition instead of calling `i32::clamp`.
- HLSL 32-bit `int` addition has no trap-on-overflow semantics. The extreme-
  `maxDst` fixtures this slice's sweep requires (`1e30`, `+inf`) drive
  `tileBase` to `i32::MAX`/`i32::MIN` via the `as i32` float-to-int cast, and
  `tileBase + 1` would then panic in a debug build under Rust's default
  overflow checking. This port uses `i32::wrapping_add` at both increment
  sites so the result is the same 32-bit two's-complement wrap in every
  build profile, not a build-profile-dependent panic.

**Tests.** `usesLOD == false` pass-through across several arbitrary
(including zero and negative) prior tile-index pairs, always producing
`lodFraction == 1.0`; the full sharpen/detail 2x2 cross product exercised at
representative `maxDst` values (a moderate in-range case, at-or-past-`tileMax`
clamping, the sharpen sub-`1.0` override boundary and its non-triggering
sibling just at `1.0`, the detail negative-fraction-replacement path and its
non-triggering sibling); `primLOD.y` proven inert when neither flag is set
and dominant when either is; `rdpTileCount == 0` proving the unguarded
negative-`tileMax` path does not panic; `ddxUV`/`ddyUV` sign and per-axis
dominance combinations; `maxDst` at `0.0`, exactly `1.0`, an exact power of
two, `1e30`, and `+inf` (the last two exercising the `wrapping_add` and
`hlsl_clamp_i32` decisions directly); and a mutation sweep pinning each `<`/
`<=`/`>=` boundary direction and each `||`/`&&` logical gate the formula
depends on, so a flipped comparison or connective fails a fixture rather
than passing silently.

**Scope.** No GPU, WGSL, texture sampling, TMEM wiring, mip-level selection
at a real draw call, combiner integration (`combiner_inputs_from_fragment_
registers` does not gain a `lod_fraction` producer here -- `combiner.rs`'s
`ColorInput::LodFraction`/`PrimLodFrac` selectors remain caller-supplied
typed fields), triangle/rasterizer integration, or RT64 visual/pixel/silicon
parity or performance claim. This module does not modify `state.rs` or any
other existing file besides `lib.rs`'s module registration. No WGSL
companion: `computeLOD` is not called from any of this crate's existing WGSL
fixtures.

## Guarded 3D Motion Replay Bridge (Slice 1E)

- **Depth completeness in ordinary HD gate (`src/hle/provenance.rs`):**
  `ProvenanceBatchJoiner` tracks whether any draw in a pass had depth compare
  enabled (`OtherMode::depth_compare_enabled()`). If depth compare was used
  without a fresh Z clear (`DepthRegime::SharedOrAliasedZ`),
  `replay_ops_complete` is cleared so ordinary HD replay cannot assume fresh
  depth ownership.
- **Unified `SceneEpoch` and worker-cached endpoints
  (`src/production/presentation_geometry/worker.rs`,
  `src/production/presentation_geometry/motion.rs`):**
  `worker::Shared::scene` is the single authoritative `SceneEpoch` counter
  shared between `HleProvenanceStore` snapshots and `submit_motion` validation;
  toggling `set_motion_capture_enabled` or calling `invalidate_scene` bumps
  the epoch and discards stale motion jobs atomically. `MotionEndpoints::WorkerCached`
  resolves unmodified 2× Direct endpoints from a bounded 3-entry worker-side
  cache without perturbing `GpuComposer`'s pool `Arc::strong_count` tracking.
  See `docs/MOTION-QUALIFICATION.md` for V1 scope and qualification gates.
