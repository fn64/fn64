# RFC: Deterministic Boot-Capture Pass (`#765`)

Status: Implemented foundation (`crates/fn64-discover-core/src/boot_capture.rs`, `crates/fn64-discover/src/commands/boot_capture.rs`, `crates/fn64-discover/src/commands/gate_rom_recompile.rs`).

Clean-room provenance: VR4300 User's Manual (Chapter 3 MMU/TLB address spaces and translation, Chapter 5 COP0/TLB operations, Chapter 16 instruction semantics), public N64 hardware memory-map documentation / n64brew wiki (KSEG0/KSEG1 RDRAM, 8 MiB Expansion Pak window, PI Domain 1/2 windows, PI DMA, SP/DPC registers), ISC-licensed ares N64 PI/SP bus semantics (AD16 open-bus on unmapped PI windows, absent 64DD `PI_DOM1_ADDR1` = `0`, unpopulated RDRAM read-zero/write-discard, 12-bit word-aligned `SP_PC`, `SP_STATUS` clear+set halt no-op), and fn64's own `docs/DESIGN.md` and `docs/DISCOVER-DESIGN.md`.

## 1. Problem Statement: Why Static ROM Bytes Cannot Close Compressed or TLB-Mapped Boot Code

Standard N64 boot copies a fixed 1 MiB physical cartridge window (`ROM [0x1000, 0x101000)`) into RDRAM as the resident `boot` bank (`crates/fn64-discover-core/src/banks/mod.rs`). Across a large fraction of the residual ~50-ROM N64 corpus tail, `boot` is only a stage-1 loader:

1. **Compressed RDRAM and Expansion Pak main segments (`OutsideAllMappings`):** Stage-1 code reads an encoded stream from cartridge ROM (either via direct PI Domain 1 CPU loads or PI DMA into a staging buffer), decompresses executable MIPS III code into upper 4 MiB RDRAM (`0x8010_0400..0x803f_ffff`) or Expansion Pak RDRAM (`0x8040_0000..0x807f_ffff`), flushes caches (`cache` / `osWritebackDCache` / `osInvalICache`), and transfers control via `j`, `jal`, `jr`, or `jalr`. Because those post-decompression instruction words do not exist at any affine `[rom_start, rom_end)` slice of the normalized ROM — and game-specific codecs (custom LZSS, RLE, bitpackers, modified deflate headers) are not bounded by a fixed container decoder list — static discovery classifies the handoff target as `DestinationReason::OutsideAllMappings` (`DestinationClass::Unsupported`).
2. **Runtime-installed TLB virtual segments (`KUSEG` / `KSEG2`):** Titles that execute from `KUSEG` (`0x0000_0000..0x7fff_ffff`) or `KSEG2` (`0xc000_0000..0xffff_ffff`) populate COP0 `PageMask`, `EntryHi`, `EntryLo0`, and `EntryLo1` at runtime and commit mappings via `tlbwi` or `tlbwr` (`crates/fn64-discover-core/src/boot_tlb_alias.rs`). When the underlying physical pages are themselves materialized or relocated during boot, static ROM inspection knows neither the materialized physical words nor the live virtual-to-physical translation active at the control transfer.

Shipping a runtime JIT or fallback interpreter in release builds is ruled out by fn64's architecture (`docs/DESIGN.md`): shipped titles must execute **100% typed static Rust** with zero runtime code generation or interpretation.

## 2. Recompile-Time Deterministic Boot Capture

Instead of interpreting dynamic code at play time, fn64 executes the ROM's deterministic early boot corridor **at recompile time only** under a bounded instruction budget, captures the materialized executable RDRAM banks and their virtual mappings, proves bit-exact reproducibility across independent runs, and compiles the captured banks through the standard static AOT pipeline.

### 2.1 Hermetic Bare-Metal Execution Model

`execute_boot_capture_run` in `crates/fn64-discover-core/src/boot_capture.rs` constructs a fresh, headless VR4300 execution environment on an isolated scoped host thread using `fn64-cpu-runtime`'s `DynamicMappedUnitCatalogV1`:

- **Zero host nondeterminism:** No wall-clock reads, no OS randomness, no threads racing on shared memory, and no GPU/audio backend (`wgpu` is absent from `fn64-discover-core` and `fn64-discover`). COP0 `Random` advances strictly by retired guest instruction count (`RecompContext::advance_cop0_random`).
- **Deterministic initial state:** Fresh 8 MiB zeroed `Rdram` (`0x0080_0000` bytes), the cold-boot IPL globals the runtime installs (`fn64_runtime::IplBootGlobals::cold(TvType::Ntsc, Ipl3Build::identify(rom))`: `osTvType`, `osRomType`, `osRomBase`, `osResetType`, `osMemSize = 0x0080_0000`, plus `osCicId` and the CIC-6105 RDRAM-size word at `0x3f0` where that IPL3 build is measured to store them), IPL3 boot copy installed at `[boot_phys_start, boot_phys_end)`, then the [6105/7105 RSP writeback](../HARDWARE-AMBIGUITY.md#10-61057105-rsp-handoff) for that build (`InvalidBootGeometry` on any row overlapping the boot bank), fresh `RecompContext` with `initialize_invalid_tlb_entries()` (`K0BASE` distinct invalid entries), kernel-mode `COP0 Status` (`CU0 | CU1 | FR`), stack pointer `$sp = 0x807f_f000`, and thread-return sentinel `$ra = 0xffff_fffc`.
- **Deterministic cartridge, PIF, RCP MMIO, and VR4300 exception plumbing:**
  - Direct CPU loads (`lw`, `lhu`, `lh`, `lbu`, `lb`) from PI Domain 1 Address 2 (`0x9000_0000..0x9fc0_0000` and `0xb000_0000..0xbfc0_0000`) read immutable normalized `.z64` ROM bytes; aligned reads completely beyond populated mask ROM return AD16 repeated-halfword open-bus (`((low & 0xffff) << 16) | (low & 0xffff)`), and partial EOF straddles fault loudly. Direct CPU stores to cartridge ROM never mutate ROM bytes and mirror `fn64-runtime`'s PI write latch (`DeviceFabric::{post_cart_write, take_cart_write, expire_cart_write}`): the first store while idle latches its word for `RcpPiTiming::direct_word_read_cycles(pi_domain1)` retired instructions and sets `PI_STATUS_IO_BUSY` (`0x02`), further stores while busy are ignored, and the next direct cart read returns that latched word once and clears the latch (as do expiry and `PI_STATUS_RESET`). Domain 1 BSD timing initializes from the normalized ROM header (`0x8037_1240`) and both Domain 1 and Domain 2 BSD registers (`0x0460_0014..=0x0460_0030`) read back written values.
  - Only an explicit allowlist of canonical KSEG0/KSEG1 N64 early-boot hardware windows is handled: unpopulated RDRAM above 8 MiB (`0x0080_0000..0x03f0_0000`, reads `0`, writes discarded), 8 KiB SP DMEM/IMEM and its mirrors (`0x0400_0000..0x0404_0000`; see [SP memory](#22-sp-memory-and-fill-independence)), 64-byte PIF RAM (`0x1fc0_07c0..0x1fc0_0800`, including the `0xbfc0_07fc` CIC lockout termination write), RDRAM/RI config (`0x03f0_0000..=0x03f0_0024`, `0x0470_0000..=0x0470_001c`), MI (`0x0430_0000..=0x0430_000c`), VI display/timing (`0x0440_0000..=0x0440_0034`), output-only 2-slot AI FIFO (`0x0450_0000..=0x0450_0014`: `AI_DRAM_ADDR`, `AI_LEN` remaining-byte readback, `AI_CONTROL`, `AI_STATUS` exposing `ENABLED | BUSY | FULL` where bit 31 `FULL` holds when 2 slots are occupied and acknowledges `MI_INTR_AI` on write, `AI_DACRATE`, `AI_BITRATE`, with deterministic drain and `MI_INTR_AI` retirement driven by the VI-synchronized capture instruction clock at 60 fields of the capture's [VI cadence](#capture-vi-cadence) per second (`2_016_000` instructions/s at `Legacy33600`, `15_000_000` at `Realistic250k`) and zero RDRAM mutation), PI DMA, `PI_STATUS` (`PI_STATUS_IO_BUSY` / `PI_STATUS_RESET`), & BSD timing (`0x0460_0000..=0x0460_0030`), cartridge save storage (`0x0800_0000..0x1000_0000`; see [save storage](#23-cartridge-save-storage)), SI (`0x0480_0000`, `0x0480_0004`, `0x0480_0010`, `0x0480_0018`), halted SP status, ready DPC status (`DPC_STATUS` `0x0410_000c` reporting `DPC_STATUS_CBUF_READY` `0x80`, matching live `fn64-runtime`), read-only idle DPC counters (`DPC_CLOCK`/`DPC_BUFBUSY`/`DPC_PIPEBUSY`/`DPC_TMEM` `0x0410_0010..=0x0410_001c` reading `0`), & 12-bit word-aligned `SP_PC` (`SP_STATUS`/`SP_DMA_FULL`/`SP_DMA_BUSY`/`SP_SEMAPHORE`/`SP_PC`/`DPC_STATUS`; writing both clear-halt and set-halt bits to `SP_STATUS` is a hardware no-op), absent 64DD windows unconditionally matching cartridge-only hardware (`PI_DOM2_ADDR1` `0x0500_0000..0x0600_0000` AD16 open-bus, `PI_DOM1_ADDR1` `0x0600_0000..0x0800_0000` zero, writes discarded — matching `fn64-abi`'s cartridge-only default when no 64DD image is attached), and absent IS-Viewer (`PI_DOM1_ADDR3` `0x1fd0_0000..=0x1fff_ffff` AD16 open-bus, writes discarded). Unsupported MMIO operations (`PI_RD_LEN` aimed at anything but save storage, reads of SP DMEM/IMEM a modeled task may have written, and — under `RspLaunchPolicyV1::StopAtFirstLaunch` — any pre-unpack SP DMA, clearing `SP_STATUS_HALT`, or `DPC_START`/`DPC_END`) fault loudly rather than silently succeeding. Under `StopAtFirstLaunch`, once non-boot code has materialized (either executed or CFG-reachable from `boot` in written/TLB-mapped RDRAM), hitting the first RSP/RDP task submission (`SP_MEM_ADDR..=SP_WR_LEN`, clearing `SP_STATUS_HALT`, or `DPC_START`/`DPC_END`) terminates capture deterministically before unmodeled RSP/RDP work runs.
  - Writes to `PI_DRAM_ADDR` (`0xa460_0000`), `PI_CART_ADDR` (`0xa460_0004`), and `PI_WR_LEN` (`0xa460_000c`) synchronously copy the requested cartridge, save, or absent PI Domain 1 Address 3 (`0x1fd0_0000..0x8000_0000`, public Programming Manual §27.1; AD16 incrementing halfword open bus via `fn64_runtime::rom::fill_open_bus_dma`) range into `Rdram` at the instruction boundary, attribute the mutation as `WriterChannel::PiDma`, advance `PI_DRAM_ADDR`/`PI_CART_ADDR`, and latch `MI_INTR_PI` (`0x10`). `PI_RD_LEN` (`0xa460_0008`) copies `Rdram` into save storage only and leaves both PI addresses as written. `PiBusTarget` decodes the raw `PI_CART_ADDR` latch, with no 29-bit masking, into ROM, save storage, or Domain-1 Address-3 open bus (raw addresses `>= 0x8000_0000` never mirror ROM or save). A transfer refuses capture unless its whole fetched range stays inside one of those windows and within 8 MiB RDRAM. Synchronous 64-byte SI DMA (`0xa480_0000`/`0xa480_0004`/`0xa480_0010`) copies between `Rdram` and PIF RAM and latches `MI_INTR_SI` (`0x02`).
  - SI uses the runtime’s DMA latch and ABI command executor (n64brew PIF-NUS “Joybus frame” and “Command 0x02”). A configured frame executes on every read. A CIC challenge replaces it and runs once. Malformed frames and unbacked devices (such as Controller Pak) refuse capture.
  - V1/V2 fix the runtime’s neutral profile (one idle controller, no pak, and the cartridge save chip statically inferred from the boot bank: FlashRAM, 4K/16K Joybus EEPROM, banked SRAM, or absent). When the profile infers `Eeprom4k` or `Eeprom16k`, `BootCapturePif` attaches a fresh, correctly sized `InMemorySaveStorage` filled with the run's save fill byte (`0xff` canonical, `0x5a` contrast) to its capture-local `PiDma` and runs the existing Joybus EEPROM implementation (`cmd 0x00`/`0xFF` status/info, `cmd 0x04` read, `cmd 0x05` write with busy timing). Any successful EEPROM block read sets `BootCapturePif::contents_read()` and feeds the save fill-independence contrast gate identically to PI Domain 2 saves. Runtime save-type overrides remain outside V1 and V2 (V2 binds `rsp_launch_policy`, `input_schedule` and `vi_cadence`; supporting a save-type override would require a receipt schema binding that save profile).
  - **Closed deterministic input schedule (`BootInputScheduleV1`, V2 receipts):** `BootInputScheduleV1` is a closed, ROM-agnostic enum (`Neutral` | `TitleAdvanceV1` | `MenuConfirmV1` | `MenuNavigateV1` | `AnalogMenuV1`) with zero arbitrary scripts and zero per-ROM branching. `Neutral` keeps port 0 idle (`[0, 0, 0, 0]`) and, under legacy timing, emits V1 receipts (`fn64.boot-capture-receipt.v1`, omitting `input_schedule`) and `MaterializationEvaluatorV1::DeterministicBootCaptureV1` unchanged. `TitleAdvanceV1` feeds a deterministic VI-field-indexed pulse cadence (`vi_field = retired_instructions / vi_cadence.instructions_per_vi_field()`, `33_600` at the legacy cadence) to controller port 0 through `BootCapturePif::execute_with_port0`: neutral warm-up for fields `0..60`, then 30-field slots (4-field press, 26 neutral fields) in a 10-slot repeating cycle (`START`, `A`, `START`, `A`, `START`, `A`, `START`, `A`, `B`, neutral), centered analog stick. `AnalogMenuV1` uses the same Joybus path. After 60 neutral fields it alternates START and A for 408 slots, waits 56 slots, then repeats trials with 0, 4, 4, 3, 2 and 1 downward stick steps (Y = −80). Each trial ends with A and four idle slots. Each active slot holds its input for 8 fields and releases for 16. Every non-neutral capture emits a V2 receipt (`fn64.boot-capture-receipt.v2`) binding `input_schedule`, uses `MaterializationEvaluatorV1::DeterministicBootCaptureV2` (with distinct receipt digest domain tag `7` so V1 and V2 evaluators can never collide), and retains all two-run equality, fill-independence contrast, overlap reconciliation, and self-overwrite checks. Validation fails closed on any V1/V2 schema-schedule mismatch (`BootCaptureError::InconsistentInputScheduleSchema`).
  - **Menu input.** The confirmation and navigation schedules idle for 60 fields, then hold each input for eight fields and release for 16. `menu_confirm_v1` repeats START, A, A, A. `menu_navigate_v1` repeats START, A, down, A, A, A. Down combines D-pad down with stick Y = −80. Other inputs center the stick. These are scripted Joybus responses, with no writes to guest state outside the normal SI path. Evaluator and field probe digests assign these two schedules tags 2 and 3, preserving the earlier tags.
  - <a id="capture-vi-cadence"></a>**Closed capture clock (`BootCaptureViCadenceV2`, V2 receipts):** capture has no cycle clock; it raises `MI_INTR_VI` every fixed number of retired instructions and times the AI FIFO at 60 such fields per second. `BootCaptureViCadenceV2` is a closed, ROM-agnostic enum of two rates: `Legacy33600` (`33_600` instructions per field, the default and the only rate a V1 receipt can have) and `Realistic250k` (`250_000` per field). A boot whose per-field or per-buffer interrupt work costs more than a legacy field never returns to its main thread at `Legacy33600`; `Realistic250k` exists for those. The legacy cadence is omitted from JSON (`vi_cadence` absent), so V1 receipts and legacy V2 scripted receipts are byte-identical to earlier ones. Every `Realistic250k` capture emits a V2 receipt binding `vi_cadence: "realistic250k"` whatever its input schedule, and `MaterializationEvaluatorV1::DeterministicBootCaptureV2` carries the same field: a legacy-cadence evaluator keeps receipt digest domain tag `7` and its earlier identity, any other cadence takes tag `8` followed by the cadence. A V1 receipt naming a non-legacy cadence, and a V2 receipt naming no non-default timing or input parameter, fail `InconsistentInputScheduleSchema`; a receipt replayed at a cadence it was not captured at fails `RederivationMismatch`. Neither rate is a hardware measurement ([HARDWARE-AMBIGUITY](../HARDWARE-AMBIGUITY.md#69-how-many-instructions-the-boot-capture-retires-per-vi-field), entry 69). `fn64-discover boot-capture --vi-cadence legacy33600|realistic250k` selects one for a single capture.
  - `COP0 Count` advances at half guest-instruction rate matching `fn64-runtime`'s `Executor` (`cop0_count_phase` preserved across steps, latching `Cause.IP7` whenever `Count` crosses `Compare`, including wrapping through `Compare == 0`, and clearing `IP7` on `mtc0 Compare`). `VI_CURRENT` (`0xa440_0010`) / `MI_INTR_VI` (`0x08`) step purely as a function of retired instructions: `MI_INTR_VI` latches each time the retired count crosses a multiple of the cadence's instructions per field, and `VI_CURRENT` sweeps its 525 half-lines once per field (64 instructions per half-line at the legacy cadence, as before).
  - Masked RCP interrupts (`MI_INTR & MI_INTR_MASK` -> `Cause.IP2`), timer interrupts (`Cause.IP7`), and guest architectural execution or instruction-fetch `CpuFault` exceptions (such as TLB refill or lazy FPU `CoprocessorUnusable`) vector through `CpuFault::enter_exception` into installed guest handlers in `[0x8000_0000, 0x8000_0400)` with bounded instruction accounting while excluding the low-memory exception vector / OS globals page (`< 0x0400`) from captured code banks.
- **Observation across cache, DMA, TLB, and fetch boundaries:**
  - `set_write_observer` records every committed physical RDRAM word `>= 0x0400` touched by `CpuInstructionStore`, `PiDma`, or `SiDma`. Capture tracks `boot_executed` for every physical word inside `[boot_phys_start, boot_phys_end)` executed as original cold IPL3 `DirectBootBank` code. Any store or DMA that modifies a previously executed `DirectBootBank` word fails closed with `BootCaptureError::CapturedCodeOverwrittenDuringBoot` (identical-byte rewrites change nothing).
  - Non-boot instruction fetches — including guest-written overlays loaded over the **unexecuted** trailing data/BSS portion of `[boot_va_start, boot_va_end)` (`guest_written` set, never in `boot_executed`, and differing from the cold IPL3 ROM word, plus contiguous delay/follow-on words) as well as any VA outside `[boot_va_start, boot_va_end)` or PA outside `[boot_phys_start, boot_phys_end)` — are classified as `FetchRegion::CapturedCandidate`. Fetches outside `[boot_va_start, boot_va_end)` are backed when the target physical word is guest-written OR lies within `[boot_phys_start, boot_phys_end)` accessed through a distinct VA (such as a runtime-installed `KUSEG`/`KSEG2` TLB alias). Executing an unwritten physical word outside `[boot_phys_start, boot_phys_end)` fails closed (`BootCaptureError::ExecutedUnwrittenRdram`).
  - `Cache` (`osInvalICache` / `osWritebackDCache`) instructions execute coherently against `Rdram`, while `tlbwi` and `tlbwr` update `RecompContext::tlb_entries`.
  - Every instruction unit fetched as `CapturedCandidate` is translated through the live `RecompContext` (`KSEG0`, `KSEG1`, or TLB-mapped `KUSEG`/`KSEG2`), recording `(virtual_pc, physical_address)` and every cross-region or call entry root (`seed_roots`).
  - A write that changes an already-executed captured word keeps the earlier code as its own generation (see [generations](#27-generations)). An instruction unit that changes its own word, by a store or by a DMA it starts, still fails closed with `BootCaptureError::CapturedCodeOverwrittenDuringBoot`; rewriting its own word with the identical bytes changes nothing.

### 2.2 SP memory and fill independence

Each SP word is in one of three states:

- **Known.** A measured IPL3 exit, a CPU store or RDRAM-to-SP DMA set it. The
  entry point finds the exit banks `fn64_abi::post_ipl3_sp_banks` returns.
- **Unmeasured cold.** The ROM's IPL3 has no measured exit. A read is answered
  with a fill, and the capture is rerun with a different one. It is refused
  (`BootCaptureError::ColdSpDependentCapture`) unless the captured banks are
  byte-identical or pass code-only contrast with non-code `.bss`/data trimming
  below. Retirement counts may differ. See
  [HARDWARE-AMBIGUITY.md](../HARDWARE-AMBIGUITY.md#59-state-the-deterministic-boot-capture-cannot-establish).
- **Unknown after a task.** A modeled RSP task ran. A CPU read or SP-to-RDRAM
  DMA faults.

**Code-only fill-independence contrast & `.bss` trimming (`crates/fn64-discover-core/src/boot_capture/contrast.rs`):**
When a contrast rerun produces raw byte-identical banks, identical
`superseded_banks`, and identical `executed_vas_by_bank`, capture keeps the
fast path unchanged. When a bank's raw bytes or executed VAs differ between
canonical and contrast fills (for example, a scheduler telemetry ring buffer or
save scratch buffer inside `.bss` within a captured span), contrast verification
still requires identical bank set, geometry, generations, `seed_roots`,
`executed_vas`, and `superseded_banks`, and then proves via
`build_cfg_value_set_closed` (`reconcile::analyze_captured_bank`) that:
1. Value-set-closed CFGs and indirect/jump-table resolutions are 100% identical
   on both images;
2. Every differing aligned word is strictly non-code, non-CFG, non-jump-table,
   and guest-written in both runs (any code, delay-slot, or jump-table/memory-source
   word difference fails closed immediately);
3. All fill-dependent non-code words accumulated across every required contrast
   subset are trimmed or split out of the published bank(s) BEFORE computing
   `bytes_sha256` and sealing the receipt, preserving 100% of protected code
   and indirect/jump-table words so every published byte is contrast-identical
   and deterministically re-derived by `DeterministicBootCaptureV1` / `DeterministicBootCaptureV2`.
   Contrast-identical segments holding no protected word are dropped, and split
   segments receive fresh canonical bank names (`boot_capture_<va_start>` with
   generation suffix when nonzero) and recomputed `seed_roots` (including
   incoming CFG entries).

Whenever contrast verification refuses, capture emits a single-line structured
`boot-capture-contrast-diff.v1` JSON diagnostic to stderr naming the varied
axes, superseded/bank counts, and exact coalesced physical ranges of code vs.
guest-written data differences.

### 2.3 Cartridge save storage

Capture answers PI Domain 2 with `fn64_abi::BootCaptureDom2` (running the
runtime's FlashRAM command engine and PI save storage with no host state) and
Joybus channel-4 EEPROM with `fn64_abi::BootCapturePif` (attaching an isolated
512-byte or 2048-byte `InMemorySaveStorage` to its capture-local `PiDma`). The
[neutral profile](#21-hermetic-bare-metal-execution-model) picks the device
from static boot-bank save-chip inference: FlashRAM, 4K/16K EEPROM, banked
SRAM, or absent. A FlashRAM command written under the SRAM profile refuses
capture, because SRAM would echo it back as the chip's answer.

The save starts erased to `0xff`. If any result depended on its contents (a
PI Domain-2 data read, a DMA from it, a FlashRAM program whose status reports
the bytes it landed on, or a Joybus EEPROM block read), the capture is rerun
erased to `0x5a` and refused (`BootCaptureError::SaveDependentCapture`) unless
the captured banks are byte-identical or pass
[code-only contrast with non-code `.bss`/data trimming](#22-sp-memory-and-fill-independence).
When a run reads multiple unestablished inputs (cold SP, save, post-task DPC
addresses, post-task SP DMA readback), capture tests every non-empty subset
ordered by subset size (singles first for exact attribution, then pairs,
triples, and all four). See
[HARDWARE-AMBIGUITY.md](../HARDWARE-AMBIGUITY.md#59-state-the-deterministic-boot-capture-cannot-establish).

### 2.4 Span Extraction

At the end of the bounded run (`ThreadReturn`, `Yield`, post-materialization RSP/RDP task-launch boundary, or `instruction_budget` exhaustion):

1. **Executed spans:** Executed non-boot physical anchors (both guest-written RDRAM and IPL3 boot physical words executed through a non-boot `KUSEG`/`KSEG2` TLB alias or `KSEG1` uncached alias, strictly excluding `< 0x0400`) are expanded into maximal contiguous backed sub-spans where each anchor's pre-execution `RecompContext` preserves exact `va -> pa` translation (`KSEG0`/`KSEG1` direct or active `tlbwi`/`tlbwr` page mappings) without overlapping `BOOT_BANK`'s VA span or previously claimed physical/virtual spans. When an alias maps into `[boot_phys_start, boot_phys_end)`, the aliased boot bytes are re-captured under their disjoint alias VA so static AOT composes an independent proven bank for that view.
2. **Value-set-closed CFG-reachable written-span promotion:** Starting from `derive_boot_authority_roots` (seeded by the ROM header entry point when inside `BOOT_BANK` or `boot_va_start` otherwise, recovering `osCreateThread` / semantic-callback entries in `BOOT_BANK` and failing closed via `BootAuthorityRootDerivationFailed` on ambiguity/analysis error, unioned with observed boot roots) and `build_cfg_value_set_closed` across `BOOT_BANK` and all Step-1 executed banks, any authoritative outgoing transfer (direct jump/call/branch or value-set-resolved indirect transfer) targeting a VA outside `BOOT_BANK` that translates under the final `RecompContext` (unlike Step 1's per-anchor pre-execution snapshot) to a backed physical word whose entry decodes cleanly with at least one non-zero instruction (rejecting zero-filled BSS buffers and undecodable data) and is disjoint from already-claimed physical/virtual spans promotes its maximal contiguous backed & VA-mapped span as a captured bank with the target VA as a `seed_root`, iterating in batched rounds to a deterministic fixed point (strictly terminating because each external target is processed at most once). A target inside a bank that already exists adds no span and becomes a `seed_root` of that bank only when the word at it ran there, or when it decodes cleanly with at least one non-zero instruction (the same test a new span must pass, so a call into zero-filled `.bss` beside captured code is not a root) and the address did not run only in an image the bank has since [replaced](#27-generations). Trailing all-zero BSS/memset runs of at least `64 KiB` past the last non-zero, executed, or observed/promoting seed-root word (preserving two trailing words for any final delay-slot `nop`) are trimmed so multi-megabyte zero clears do not bloat receipts or encroach on adjacent ranges. Scratch, heap, and stack writes that are never targeted by reachable control flow are discarded.
3. Capturing complete contiguous backed spans (not merely the subset of basic blocks taken on one path) ensures untaken branch arms, adjacent gap-split sections, secondary TLB pages, internal callees, and jump tables materialized alongside the entry routine are present for static CFG closure.

### 2.5 Capture-Only RSP Task Model and Capture Ladder (`#765e`)

Many compressed or overlay-heavy boots load the code their `boot` bank calls only after the first RSP frame, so stopping at the first RSP launch captures nothing outside `boot`. Two capture policies continue past RSP tasks without running microcode.

- **Boundary:** the model lives in the private module `crates/fn64-discover-core/src/boot_capture/rsp_task_model.rs`. `fn64-runtime`, `fn64-cpu-runtime`, and `fn64-abi` cannot depend on `fn64-discover-core` without a Cargo cycle, so the model cannot reach the live path.
- **Registers:** `SP_MEM_ADDR`/`SP_DRAM_ADDR` latch writes for the next CPU-initiated `SP_RD_LEN`/`SP_WR_LEN` DMA (length, count, and skip fields per the public RSP register documentation), which commits at the instruction boundary with RDRAM writes attributed as `WriterChannel::SpDma`. Readback of `SP_MEM_ADDR`/`SP_DRAM_ADDR` starts at `0`, updates to transfer end on CPU SP DMA commit without reflecting unstarted latches (matching live `SpDmaReadback`), and becomes unestablished after every modeled task until a subsequent CPU SP DMA commits: post-task reads before the next CPU DMA are answered with masked fill words (`0` vs contrast `0x15a8` / `0x00a5_3c98`) and checked by [§2.2 fill-independence contrast](#22-sp-memory-and-fill-independence) (refusing with `BootCaptureError::ModeledSpReadbackDependentCapture` on any code/CFG/jump-table/control-flow dependence, and trimming non-code fill-dependent `.bss` words before `bytes_sha256` sealing), while starting another DMA without fresh address writes still fails with `DmaAddressUnknown`. `DPC_START`/`DPC_END`/`DPC_CURRENT` (`0x0410_0000..=0x0410_0008`) read reset `0` under either modeled policy before the first modeled graphics task; after a modeled graphics task, reads are answered with an unestablished fill word (`0` vs contrast `0x005a_5a58`) and checked by §2.2 fill-independence contrast (`BootCaptureError::ModeledDpcDependentCapture` on code/CFG dependence, trimming non-code fill-dependent `.bss`). CPU writes to `DPC_START`/`DPC_END` still mark the launch boundary and `DPC_CURRENT` writes still fault. `SP_STATUS` writes apply the halt, broke, interrupt, interrupt-on-break, and signal set/clear bits.
- **Task completion:** clearing `HALT` without setting it reads the `OSTask` type word at DMEM `0x0fc0` (libultra manual, `osSpTaskLoad`). Under `CompleteModeledTasks`, `M_GFXTASK` and `M_AUDTASK` complete immediately. `SP_STATUS` becomes `HALT | BROKE | TASKDONE`, `MI_INTR_SP` latches when interrupt-on-break is set, and graphics tasks also latch `MI_INTR_DP`. CPU-driven `DPC_START`/`DPC_END` still ends capture.
- **Asynchronous graphics.** `--rsp-tasks async-graphics-v1` selects `AsyncGraphicsV1`. At launch the model forgets scratchpad state, clears HALT, BROKE and TASKDONE, and schedules SP completion. At SP completion the model again invalidates DMEM, IMEM and DMA address readbacks because microcode can overwrite intervening CPU stores or DMA results. SP sets all three bits and samples INTR_ON_BREAK. Later DP completion leaves newly established SP state intact. DP retires independently one stage later, even if SP has since launched another task. Each stage uses the retired-instruction clock ([ambiguity 70](../HARDWARE-AMBIGUITY.md#70-when-modeled-graphics-tasks-complete-during-boot-capture)). Explicit MI acknowledgements affect latched bits only. Masks affect delivery only. Halt and relaunch requests while SP is active fail closed. Audio remains synchronous.
- **Identity.** The asynchronous policy always requires a guarded V2 receipt, including with neutral input at the legacy cadence. The evaluator and field-probe cache hash policy and schedule in separate positions. Asynchronous graphics uses policy tag 2 and analog navigation uses schedule tag 4. Earlier tags and default omissions stay unchanged. The capture report names `boot_capture_rsp_launch_policy` only for `async_graphics_v1`.
- **Fail-closed rules:** any other task type, or a launch before the `OSTask` header was loaded, fails with `BootCaptureError::RspTaskModelRefused`. The model writes no RDRAM, so executing code only the RSP would have produced trips `ExecutedUnwrittenRdram`. DMEM/IMEM become unknown after every modeled task, so CPU reads or `SP_WR_LEN` DMA of RSP-produced scratchpad fault loudly.
- **Receipts:** receipts record `rsp_launch_policy` and `rsp_modeled_tasks` (both omitted for `StopAtFirstLaunch`, so earlier receipts are unchanged). Admission and both evaluator versions replay under the recorded policy. A stop-policy receipt that claims modeled tasks is rejected. `gate-rom-recompile` reports `boot_capture_rsp_modeled_tasks` so corpus summaries can keep RSP-modeled Stage A passes in a separate bucket.

The V1 recompile report records `gate_input` as `"capture"` when the gate
used a validated `FN64_BOOT_CAPTURE_RECEIPT` and `"cold"` otherwise.
Both inputs can report zero modeled tasks. Earlier reports without this
field need separate evidence to establish the input. When a V2 receipt is used, `RecompileReportV1` also records
`boot_capture_input_schedule` for a scripted schedule and
`boot_capture_vi_cadence` for a non-legacy cadence (each omitted for cold
runs and for a neutral schedule or the legacy cadence).

**Ladder.** A longer or modeled run can reach an overwrite or fault that an earlier stop avoids, so no single configuration dominates. `BOOT_CAPTURE_LADDER_V1` tries, in order, `StopAtFirstLaunch` at 20M and 200M instructions, then `CompleteModeledTasks` at 20M and 200M under `BootInputScheduleV1::Neutral`. `BOOT_CAPTURE_LADDER_V2` (`fn64-discover boot-capture --ladder`) appends `BOOT_CAPTURE_SCRIPTED_LADDER_V2` (`CompleteModeledTasks` at 20M and 200M under `BootInputScheduleV1::TitleAdvanceV1`) and then `BOOT_CAPTURE_CADENCE_LADDER_V2` (`CompleteModeledTasks` at 200M under `BootCaptureViCadenceV2::Realistic250k`, first `Neutral`, then `TitleAdvanceV1`) after the first six attempts. The ninth of eleven attempts combines `AsyncGraphicsV1` with `AnalogMenuV1` at the legacy cadence for 420M instructions before the two longer menu attempts. The neutral realistic rung comes first because a held button can itself skip the load a boot is waiting to make.

### 2.6 Selecting a receipt for the whole-ROM gate

A successful capture can still leave a call outside every mapped bank.
`fn64-discover select-boot-capture --rom <input> --output <new-file>` tries
all four V1 `Neutral` rungs (`BOOT_CAPTURE_LADDER_V1`) first, stopping
immediately on zero unsupported destinations. Only when all four `Neutral`
rungs fail or the best `Neutral` rung still leaves unresolved
`OutsideAllMappings` targets does the selector try the tail
`BOOT_CAPTURE_SCRIPTED_LADDER_V2` (`TitleAdvanceV1`) rungs, and only when
those too fail or the best receipt so far still leaves such targets does it
try the two `BOOT_CAPTURE_CADENCE_LADDER_V2` (`Realistic250k`) rungs. The same condition
gates the `BOOT_CAPTURE_ANALOG_LADDER_V2` attempt. If it still holds, the final
`BOOT_CAPTURE_MENU_LADDER_V2` group tries `MenuConfirmV1` for 800M instructions
and `MenuNavigateV1` for 1.2B, both at `Realistic250k` with modeled tasks.
Each attempt in the report names its `input_schedule` and `vi_cadence` unless they
are `Neutral` and `Legacy33600`. It runs automatic discovery once and gives each
receipt a fresh copy of the discovered facts. The same preparation used by
`gate-rom-recompile` replays admission, composes the banks and materializes
the pack. A capture or preparation refusal has no score.

The selector keeps the receipt with the fewest unsupported destinations
in the whole-program closure scoreboard. Earlier attempts win ties. A zero
ends the search immediately. Each attempt stands alone, so a bank or
translation observed in one attempt cannot supply another attempt's
missing destination.

The JSON report on stdout includes the normalized ROM digest, each attempted
configuration and its refusal or count, and the zero-based `selected_index`.
If no attempt completes preparation, that index is null and the command
fails without writing a receipt. Otherwise it writes the selected receipt
in the existing format, even when its count is positive. The output path
must be new.

Selection does not compile or run a runner. Pass the receipt through
`FN64_BOOT_CAPTURE_RECEIPT` to `gate-rom-recompile` for the full gate.
Only a successful compilation and harness run with zero unsupported
destinations counts as a Stage A pass. When capture observations establish zero
writes to a resident-boot zero-initialized guard word and zero writes or
fetches to an unmapped direct-mapped RDRAM target page whose static incoming
transfers are all strictly edge-dominated by that guard branch, the Stage A
gate may admit the destination as a fail-closed `guarded_unmapped_exits` trap
(`CpuFaultKind::GuardedUnmappedTransfer`) and record `guarded_unmapped_exits`
explicitly in `RecompileReportV1` (omitted when zero) so strict unconditional
closure (`guarded_unmapped_exits == 0`) remains distinct from guarded
fail-closed closure (`guarded_unmapped_exits > 0`); see
[DISCOVER-PLAN.md](../DISCOVER-PLAN.md#guarded-fail-closed-unmapped-exits).

### 2.7 Generations

A boot that loads or unpacks over code it has run no longer stops there. At
each instruction boundary capture compares the words written with RDRAM as of
the previous boundary. When a write changes an executed word:

- The executed span holding it is captured as RDRAM stood when the replaced
  code last ran. Capture keeps the values words held while captured code ran,
  so a load that stored other words of the span first does not leak into the
  bank. The bank is one instant of memory in which its code ran. Code that
  itself runs from a half-replaced span is captured as it ran.
- Code loaded into the span after that instant stays live and is not part of
  the old bank.
- Capture forgets that the old code ran, so the rest of the same load does not
  make another generation, and drops the entry roots of the changed words.
- Rewriting a word with the value it holds changes nothing.
- Neighbors mapped at different virtual-to-physical offsets keep their
  boundary. The old bank stays within the bounds its span has when it is
  replaced. While RDRAM holds the words that ran in a superseded bank, a span
  at another offset does not grow into that bank, unless it starts inside it,
  even if capture has since forgotten that those words ran.

An instruction unit that changes its own words, by a store or by a DMA it
starts, has no earlier image and is refused.

`BootCaptureBankV1.generation` separates banks that hold the same addresses.
Banks of one generation are disjoint. A new image takes one more than the
highest superseded generation it overlaps. A repeat of a superseded image is
the same bank, so a slot that alternates between two images yields two banks
and the number is not a timeline. Generation 0 is omitted from JSON, so a
receipt without reloads is unchanged. Calls out of a superseded bank do not
promote targets in Step 2. A call the boot bank makes into a slot proves what
the slot held when the call ran: Step 2 does not root a later image at an
address that ran only in an image it replaced. An address that ran in the live
image, or in an earlier load of that same image, stays a root.

For an external target inside an existing capture, the VA alone cannot
identify which occupant the caller expects. Step 2 preserves execution at
that VA and physical word. Otherwise the entry must pass the same bounded
decode as a new span, including the reserved-field masks from the TLB
flow analysis and the first transfer's delay word. Snapshot composition
repeats that check for new cross-bank roots so it cannot recreate rejected
roots from interval membership. This is a filter for invalid entries, not
evidence that a particular overlay is active.

A resident exception hook can save the general vector in five blank words
between a hook return and a jump past the overwritten vector. The full
receipt still has to replay. The capture ledger must show five ordered,
single-word stores from the corresponding vector loads, with matching live
values and no other writer to the slots. A saved register jump and its delay
word must match the chain shape. Only matching generation-zero single-word
images may then be omitted from bank admission. The block proof and gap
planner reserve the entire save area for live dynamic fetch, including the
jump's delay word. A synthetic PI interrupt reaches the original handler
through the saved words and executes its exception return. Tests also cover
an extra same-value store, static pack exclusion and live dispatch with a
changed handler. Other resident aliases retain the existing refusal.

A 4 KiB page holds at most `MAX_GENERATIONS_PER_PAGE` (8) generations. A
capture holds at most `MAX_TOTAL_GENERATIONS` (32) superseded banks, and as
many banks past generation 0. Past either cap it fails with
`BootCaptureError::GenerationCapExceeded`.

**Generational, scripted-input, realistic-cadence, in-boot-shadow, and
swappable-overlay guarded admission.** Receipts with `superseded_banks > 0` or
any bank past generation 0 (`BootCaptureReceiptV1::is_generational()`), **all**
V2 receipts (scripted input, realistic cadence or asynchronous graphics) even when
`superseded_banks == 0`
(`BootCaptureReceiptV1::requires_guarded_catalog_admission()`), receipts
containing an in-boot-shadow overlay that supersedes `boot`'s unexecuted
trailing data/BSS portion (`BootCaptureAdmissionV1::boot_trim_va_end.is_some()`),
and V1 `Neutral` receipts that introduce competing code over a proven swappable
overlay slot (`BootCaptureAdmissionV1::requires_guarded_catalog`) or compose
beside an unbounded `LoadOnlyFallback` / conflicting admitted overlay arena are
admitted exclusively through the guarded generation catalog —
`MaterializationEvaluatorV1::DeterministicBootCaptureV1` (V1 Neutral) or
`DeterministicBootCaptureV2` (V2, keyed by `rsp_launch_policy`, `vi_cadence`, `input_schedule`,
`generation`, `physical_start`, and `byte_len`), and composed via
`GenerationTopologyV1` (`CatalogGenerationRoleV1::BootCapture`) +
`BackedPrecompiledGenerationCatalogV1` (`CodeOrigin::BootCapture`, live
SHA-256 activation verification + write-watch invalidation) +
`compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1` —
and never through unguarded flat resident admission, because scripted-input,
in-boot-shadow, and swappable-overlay banks may only load dynamically at play
time, and banks reached only at the realistic cadence may load at a different
point of a live boot. Only V1 `Neutral` legacy-cadence receipts with
`superseded_banks == 0`, all banks at generation 0, zero in-boot-shadow overlap,
and disjointness from every admitted overlay arena keep the resident fast-path
unchanged. During span extraction, only spans genuinely anchored inside `boot_va` may grow inside
`boot_va` (bounded strictly above `boot_executed_max_pa`); anchors outside
`boot_va` never grow backward into `boot_va`. Before sealing an in-boot-shadow
bank (live or superseded), capture trims demonstrably non-code leading material
inside `boot_va` strictly before the bank's earliest protected word (executed
words, `seed_roots`, reachable CFG blocks/classified words, and indirect/jump-table
memory sources) while recording every trimmed in-boot word mutated away from
cold IPL3 ROM bytes (`trimmed_in_boot_overwrites`, verified deterministic across
runs and conservatively unioned across contrast runs) so contiguous guest-written
`boot` `.data`/`.bss`/heap does not encroach on resident `boot` or trip play-time
write-watches without ever hiding overwritten resident code. Before trimming
`boot`'s unexecuted tail at `split`, `validate_resident_boot_prefix_trim_with_overwrites`
(`crates/fn64-discover-core/src/banks/boot_tail.rs`) proves that the hardware
boot entry point (`rom.header.entry_point - load_delta`, handling CIC-6103/6106
relocations), every proven `boot` entry/executable range, every empirically
executed `DirectBootBank` word (checked across both canonical two-run replays,
folded via conservative maximum across contrast-fill runs, and threaded
in-memory via `BootCaptureAdmissionV1::boot_executed_max_pa` into both
capture-time and downstream static tail trims), every intra-function
branch/fallthrough, and every reachable indirect memory source stays strictly
inside `[boot_va_start, split)` (an `Open` indirect call `jalr` reading a tail
slot is permitted only when the target register has proven unchanged-load
provenance from that single tail slot, the cold `boot` word at that slot is
non-4-byte-aligned — hardware-impossible as a VR4300 PC — and every covering
overlay replaces it with a clean overlay entry) — and that zero trimmed in-boot
overwrites overlap any resident `boot` entry, executable range, CFG block/branch
target, or indirect table/memory source
(`BootTailTrimRefusal::OverwrittenResidentPrefixWord`).
Any catalog-bound capture that aliases resident `boot` physical memory — or
fails prefix-trim validation — fails closed atomically
(`BootCaptureError::GenerationalBootPhysicalAlias`, preserving the typed
`BootTailTrimRefusal`, and `GenerationTopologyError::ResidentAliasConflict`). Static `RecoveredOverlays`
and `BootPiDma` overlays targeting `boot`'s unexecuted stale tail use the same
prefix-trim proof plus `validate_static_boot_tail_trim` (requiring raw IPL3
tail bytes at `boot`'s outgoing calls into `[split, boot_va_end)` to fail clean
resident-code checks while cleanly decoding in the covering overlay(s),
preserving genuine `ResidentTail` code untouched) and likewise compose through
`GenerationTopologyV1` + `BackedPrecompiledGenerationCatalogV1`. Duplicate or
inconsistently mapped overlapping generations fail closed in
`BackedPrecompiledGenerationCatalogV1` (`AmbiguousImageIdentity`,
`InconsistentOverlappingMappings`).

## 3. Mandatory Two-Run SHA-256 Determinism Gate

A single dynamic run is never accepted as authority. `run_deterministic_boot_capture` executes **two independent runs** (`run1`, `run2`) from fresh allocations and passes both snapshots to `verify_two_run_boot_capture`:

- Enforces identical `normalized_rom_sha256`, `instruction_budget`, `retired_instructions`, bank count, sorted per-bank geometry (`bank`, `va_start`, `va_end`, `physical_start`, `generation`), raw `bytes`, SHA-256 digests (`bytes_sha256`), and `seed_roots`. Any 1-bit discrepancy fails closed with `BootCaptureError::NonDeterministicCapture`.
- Enforces structural validity on every captured bank: non-empty 4-byte-aligned `[va_start, va_end)` and `physical_start`, physical extent within 8 MiB RDRAM (`<= 0x0080_0000`), canonical bank identifier distinct from `"boot"`, virtual and physical spans pairwise disjoint within one generation, the [generation caps](#27-generations), and non-empty sorted 4-byte-aligned `seed_roots` strictly inside `[va_start, va_end)`.
- Enforces identical `rsp_launch_policy`, `rsp_modeled_tasks`, `input_schedule`, and `vi_cadence`.
- Emits `BootCaptureReceiptV1` with `deterministic_runs = 2` and `schema = "fn64.boot-capture-receipt.v1"` for `BootInputScheduleV1::Neutral` at `BootCaptureViCadenceV2::Legacy33600` with either original launch policy, or `schema = "fn64.boot-capture-receipt.v2"` (binding `rsp_launch_policy`, `input_schedule` and `vi_cadence`) for scripted input, realistic cadence or asynchronous graphics.

Each attempt uses at most two scoped workers. The canonical pair runs
concurrently with private RDRAM, CPU state, device state and thread-local
hooks. Both workers join before the caller checks run 1 and then run 2.
Fill contrasts run in pairs when two subsets are already required. After
each comparison the caller checks the ordered subset list again, deferring
the second result if a newly discovered input takes priority. This keeps
refusals, diagnostic attribution and trimming in serial order. Selector
rungs remain sequential and share no capture results.

## 4. Discovery Ingestion and Static Rust Compilation Pipeline

Captured banks enter `fn64-discover-core` through the existing typed evaluated-image architecture rather than a parallel codegen path:

```text
NormalizedRom (.z64)
  ├─► fn64-discover boot-capture (2 fresh runs + SHA-256 equality)
  │     └─► BootCaptureReceiptV1 (out-of-tree local JSON receipt)
  │
  └─► gate-rom-recompile (FN64_BOOT_CAPTURE_RECEIPT=<receipt.json>)
        ├─► validate_boot_capture_receipt + admit_boot_capture_receipt
        │     ├─► MaterializationEvaluatorV1::DeterministicBootCaptureV1
        │     ├─► Fact::EvaluatedImage (content-free EvaluatedImageReceiptV1)
        │     └─► Fact::FunctionEntryClaim (Proven seed_roots)
        ├─► compose_materialized_banks_validated_v2_with_limits
        │     └─► ValidatedComposedSnapshotsV2 (re-derives & verifies bytes from ROM)
        ├─► emit_validated_block_pack_v2 (BLOCK_PACK_SCHEMA_V3, zero bytes on wire)
        ├─► materialize_block_pack_with_facts (re-verifies per-block SHA-256)
        └─► fn64-cpu-runtime-codegen dense shards ─► rustc ─► 100% static Rust
```

Within one gate preparation, pack emission reuses the backing-span cache
populated by admission's fresh two-run replay after exact receipt equality.
The input receipt cannot populate that cache. Emission still checks each
span against its validated snapshot, and final pack materialization
independently re-derives the backing and verifies block hashes.

1. **Content-free `FactDb` and `BlockPackV1`:** `MaterializationEvaluatorV1::DeterministicBootCaptureV1 { instruction_budget, rsp_launch_policy, physical_start, byte_len, generation }` (for V1 `Neutral` captures) and `MaterializationEvaluatorV1::DeterministicBootCaptureV2 { instruction_budget, rsp_launch_policy, input_schedule, vi_cadence, physical_start, byte_len, generation }` (for V2 captures, rejecting configurations that require V1) let `evaluate_materialized_image_v1` and `rederive_materialized_image_v1` (`crates/fn64-discover-core/src/materialized_image.rs`) deterministically re-derive each generation's captured bank bytes (and reconciled same-generation sub-spans) directly from `NormalizedRom`. Containment slicing is strictly confined to the requested `generation` so a trimmed sub-span can never pull bytes from a different generation. Consequently, neither `FactDb` (`Fact::EvaluatedImage`) nor `BlockPackV1` (`BLOCK_PACK_SCHEMA_V3` `BankBackingSpanV1::Materialized`) embeds raw captured bytes, and tampering with `bytes`, `bytes_sha256`, `generation`, `superseded_banks`, `schema`, `input_schedule`, or `vi_cadence` in a receipt JSON is caught by validation and re-derivation mismatch during admission and snapshot composition.
2. **Cross-bank closure to zero `unsupported`:** For V1 `Neutral` legacy-cadence non-generational receipts, `BOOT_BANK` and the reconciled admitted captured bank(s) compose through `compose_materialized_banks_validated_v2_with_limits`; for generational receipts (`BootCaptureReceiptV1::is_generational()`) and ALL V2 receipts (`BootCaptureReceiptV1::requires_guarded_catalog_admission()`) with published captured banks, `BOOT_BANK` and the reconciled admitted captured generations compose exclusively through `build_generation_topology_with_boot_captures_v1` + `build_backed_dense_generation_catalog_with_boot_captures_v1` + `compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1`, isolating conflicting generations while resolving unambiguous or physically-compatible transfers and driving `unsupported` destinations to `0`.
3. **Overlap reconciliation & composition beside recovered overlays (`#765f`, `#312`):** Admission reconciles a captured bank that overlaps one or more pre-existing proven bank images (such as a `boot_tlb_alias` view or an active `recovered_overlay` bank) only after verifying compatible physical backing and exact code/CFG agreement over the intersection (exact byte equality, or guest-written non-code `.data` mutations absent from both captured protected code/delay-slot/jump-table words and proven CFG code with identical value-set-closed CFGs on both images). Every non-swappable overlapping proven bank (including resident `boot`, which is never treated as swappable) must reconcile for both resident and guarded-catalog captures (failing closed with `OverlapsProvenBank` on any disagreement), and cross-VA physical aliases (such as KSEG1 or KUSEG TLB views aliasing a KSEG0 proven bank) enforce exact physical byte identity on non-swappable banks and promote `requires_guarded_catalog = true` on swappable overlays. Reconciled overlaps publish only disjoint non-overlapping captured code spans as trimmed `DeterministicBootCaptureV1` sub-spans preserving `generation` (dropping non-code `.bss`/heap tails and deduplicating identical trimmed sub-spans across generations by merging `seed_roots` so multi-generation trims do not trigger spurious `AmbiguousImageIdentity`). When a captured bank introduces unreconciled competing code or protected CFG/jump-table words exclusively inside proven swappable overlay slot(s), reconciliation keeps the entire connected competing slot intact (without subtracting unreconciled sibling overlays in that slot) and promotes `BootCaptureAdmissionV1::requires_guarded_catalog = true` even when `superseded_banks == 0`, re-verifying resident `boot` physical immutability (`GenerationalBootPhysicalAlias`) before mutating `FactDb`. Trimming also verifies that no protected word is orphaned in a rootless dropped segment and no emitted indirect site is split from its in-bank memory sources: when every bridging subtracted bank is swappable, reconciliation preserves the contiguous guarded capture across those swappable banks without manufacturing fake executable roots; otherwise it fails closed with `OverlapsProvenBank`. When discovery selects `RecoveredOverlays` (or `BootPiDma` tail overlays) and proves overlay banks, captured banks that are proven physically disjoint from every admitted overlay arena (and every generation's invalidation interval) may compose as resident banks beside `GenerationTopologyV1`; whenever `requires_guarded_catalog` is set, a captured bank conflicts with an admitted overlay arena, or a `LoadOnlyFallback` descriptor table does not bound all admitted arenas, captured banks enter `GenerationTopologyV1` (`CatalogGenerationRoleV1::BootCapture`) and `BackedPrecompiledGenerationCatalogV1` (`CodeOrigin::BootCapture`) directly alongside the recovered overlays - enforcing `AmbiguousImageIdentity`, `InconsistentOverlappingMappings`, and resident-boot physical isolation (`ResidentAliasConflict`).

## 5. Planned Play-Time SHA-256 Verification Contract (Wave 2 Runtime Integration)

At play time, zero interpreter or JIT is linked (`production-aot`). Execution begins in compiled static Rust for `BOOT_BANK`, which runs the game's own decompression/loader code natively into live `Rdram` (and executes any `tlbwi`/`tlbwr` setup).

**Current implementation status:** `verify_live_rdram_against_boot_capture_bank` in `crates/fn64-discover-core/src/boot_capture.rs` implements and unit-tests the digest verification primitive, while `gate-rom-recompile` currently runs arbitrary-PC smoke probes with `verify_live_words = false` and does not yet wire a live handoff guard into `fn64-cpu-runtime` dispatch. Full play-time dispatch integration is planned for Wave 2:

1. Before dispatching the compiled static runner for `BootCaptureBankV1`, the runtime will snapshot `[physical_start, physical_start + (va_end - va_start))` from live `Rdram` (and verify that `[va_start, va_end)` translates contiguously to `[physical_start, physical_end)` when `va_start` lies in `KUSEG`/`KSEG2`).
2. `verify_live_rdram_against_boot_capture_bank` will compute the live SHA-256 digest and compare it against the build-time `bytes_sha256` baked into the static bank metadata.
3. On exact match, execution will enter the compiled static Rust shard runner directly; on any mismatch (corrupt dump, unexpected decompression branch, or stale TLB mapping), the runtime will trigger a loud trap naming the bank, expected digest, and actual digest — never a silent fallback.

## 6. Generalization Roadmap and Clean-Room / `#455` Invariants

### 6.1 Roadmap Across the ~50-ROM Compressed / Dynamic / TLB Tail

- **Wave 1 (landed here):** Bare-metal deterministic CPU + PI Domain 1 + synchronous PI/SI DMA + PIF RAM + deterministic `MI_INTR`/`VI_CURRENT`/`COP0 Count+Compare` + VR4300 `enter_exception` vectoring + `tlbwi`/`tlbwr` capture runner, two-run SHA-256 gate (`BootCaptureReceiptV1`), `DeterministicBootCaptureV1` evaluated-image re-derivation, `fn64-discover boot-capture` CLI, `FN64_BOOT_CAPTURE_RECEIPT` ingestion in `gate-rom-recompile`, and 100% synthetic compressed-loader CI verification (alongside local out-of-tree end-to-end validation flipping a real 2 MiB compressed custom-loader N64 ROM from `OutsideAllMappings` to `0` unsupported destinations and passing `rustc_compiles=true` / `harness_runs=true`).
- **Wave 2 (span bridging & wider peripheral coverage):** Contiguous-section bridging across small zero-padded alignment gaps in decompressed `.text` regions, final-context TLB span extension across multi-page `tlbwi` setups, and wider early-peripheral/SP-task stepping to close remaining multi-bank compressed/TLB titles.
- **Wave 3 (multi-generation boot/post-boot epochs — catalog admission landed):** Epoch-indexed capture (`boot_capture/generations.rs`) and generational admission (`CatalogGenerationRoleV1::BootCapture`, `build_generation_topology_with_boot_captures_v1`, `build_backed_dense_generation_catalog_with_boot_captures_v1`, and `compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1`) admit titles that load or decompress multiple generations into shared arenas, with per-generation SHA-256 activation guards in `BackedPrecompiledGenerationCatalogV1`. Play-time runtime dispatch wiring remains coupled to Wave 2's live handoff guard.

### 6.2 Strict `#455` and Clean-Room Guarantees

- **Zero private ROM bytes or identities in git:** `BootCaptureReceiptV1` files generated from user-owned retail cartridges contain ROM-derived `bytes` and `normalized_rom_sha256` and are strictly local, untracked build inputs (`tools/private_input_admission.py`). All in-tree tests and fixtures synthesize 100% original MIPS III machine code in memory with zero retail ROM bytes or digests.
- **Portable artifacts stay byte-free:** `EvaluatedImageReceiptV1`, `ProgramSnapshotV1`, and `BlockPackV1` (`BLOCK_PACK_SCHEMA_V3`) store only geometry and SHA-256 commitments, never instruction bytes.
- **Clean-room compliance:** No GPL emulator or runtime source (ultramodern, librecomp, MAME, ddisasm, m2c) is consulted. All CPU, cache, and TLB behavior derives from the VR4300 manual and fn64's existing `#![forbid(unsafe_code)]` `fn64-cpu-runtime`; PI/SP/DPC/open-bus/unpopulated-RDRAM register behavior derives from public N64 hardware docs (n64brew) and ISC-licensed ares (`docs/DESIGN.md`).
