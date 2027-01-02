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

## CP0 at cartridge and flashcart entry

- **Decision.** `fn64-session::context::derive_cic_boot_context` starts a
  cold boot with Cause.CE = 3 and all ones in EPC and ErrorEPC. Ordinary
  cartridge entry keeps Status `0x34000000`. An explicit flashcart handoff
  starts Status at `0x241000e0`. Neither the ROM nor its IPL3 selects it.
  Writes and exception entry take over normally (see entry 30).
- **Sources.** The *VR4300 User's Manual* section 6.3.6 leaves CE undefined
  outside Coprocessor Unusable. The public-domain
  [CP0 tests](https://github.com/PeterLemon/N64/tree/7085543e4a19d8c539fc9e0a4d2869e788b4ed4b/CPUTest/CP0)
  expect both CE bits set through software interrupt and Compare writes.
  MIT nemu64-test [StartupTest](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/startup/mod.rs#L51-L89)
  distinguishes the loader's Status from ordinary cartridge entry and
  reports both exception PCs usually read as all ones on first power-up.
- **Alternatives.** Zeroing CE and the exception PCs loses these observations.
  Always using the loader's Status would enable extended addressing and set
  soft reset on ordinary boots. Reset-button state remains outside this choice.
- **Affected ROMs.** `b4c1dca0e1c5` and `49b54ea468ca`.
- **Capture.** Read Cause, Status, EPC and ErrorEPC before exception or
  kernel setup across repeated cold and warm starts on both launch paths.

## Texture rectangle edges with antialiasing disabled

- **Decision.** `planned_texrect_viewport_and_origin_offset` and the
  reference rasterizer use coverage sample zero for one- and two-cycle
  RDP texture rectangles with AA disabled. On quarter-pixel wire edges,
  testing the first eighth of a pixel rounds both half-open bounds up.
  Texture stepping still starts at the floored origin. AA retains its
  center approximation. S2DEX object bounds retain the pixel centers used
  to validate their filter footprints.
- **Sources.** The triangle rule in `AttributeSampleRow::fragment_mask`
  follows MIT paraLLEl-RDP `shading.h` (`shade_pixel`) and `coverage.h`
  (`compute_coverage`). The public-domain
  [quarter-pixel test](https://github.com/PeterLemon/N64/tree/7085543e4a19d8c539fc9e0a4d2869e788b4ed4b/RDP/TextureCoordinates1)
  and its 160 by 120 reference agree at every native RGB pixel.
- **Alternative.** Testing the pixel center with AA off selects the
  wrong phase for a strip one quarter of a pixel high.
- **Affected ROM.** `f0df21324e38`.
- **Capture.** Read back color and coverage before VI filtering for each
  edge phase on both axes, with AA on and off, in both cycle modes.

## RSP polling

- **Decision** — `run_pollable_slice` checks the last 64 steps of a
  65,536-step slice for a repeating state. After a proven poll, the ABI
  retries on a host or device boundary once the slice time has elapsed.
  A changed SP status can wake a status poll sooner. Device retries
  follow the committed events at that boundary, including any SI input
  gate. A resumed task schedules SP completion and DPC retirement from
  that instant. This scheduling interval is a host policy. Instruction
  accounting continues across retries, including when no CPU write arrives.
- **Graphics pacing (#1346).** A host budget expiry while a raw RSP
  graphics command is incomplete advances one interpreter step at a time
  to the first closed DPC stream, up to one further 65,536-step retry
  interval. BREAK, HALT and live status checkpoints still take precedence.
  The ordinary structural check rejects any tail left at that stop.
  Two private replay traces showed a suspension after the first eight
  bytes of a texture rectangle. Treating that suspension as task completion
  rejected the command. The retry limit bounds host work. The RSP Programmer's
  Guide, "RDP command buffer operation", describes fetch progress but
  does not define a host slice. To measure the timing difference, vary
  the delay between END writes and sample CURRENT and SP signals from
  the CPU on hardware.
- **Signal-write checkpoints and persistent queues (#1374).** Checkpointed
  raw RSP code (IMEM with a conditional `SP_STATUS` exit) suspends right
  after any effective `MTC0 SP_STATUS` signal or interrupt write (including
  in a branch delay slot) so the deferred write publishes and CPU RDRAM
  updates land before subsequent RSP read DMAs or status reads. Running
  past a signal-clearing `MTC0 SP_STATUS` and a later `DMAIn` in one slice
  read pre-update RDRAM while deferring the signal clear past a later CPU
  signal set, orphaning high-priority command queues in `4b621cccc2f6`.
  Resumed paced slices also enforce `MAX_TASK_STEPS` per slice so a
  continuously fed command queue that runs across frames without `BREAK`
  does not trip the single-slice admission bound. Sources: N64brew RSP
  Interface (`SP_STATUS` signals) and Unlicense libdragon `rspq.c` /
  `rsp_queue.inc`. To settle exact sub-slice interleaving, measure CPU
  epilog-overwrite vs RSP signal-clear and DMA timing on hardware.
- **Evidence** — [N64brew RSP Interface](https://n64brew.dev/wiki/Reality_Signal_Processor/Interface)
  defines software-controlled SP signals and the read DMA registers.
  The public RSP Programmer's Guide, “Task Yielding”, describes the CPU
  request and microcode acknowledgement. `d3b01e935aec` and `e8e3734c5d24`
  poll SIG0. `1cc9cb70686b` repeatedly fetches a branch to itself while
  the DMA busy and full flags are clear.
- **Alternatives and capture** — running through BREAK without CPU progress
  strands these producers. Cycle-interleaved DMA could observe the update
  earlier. Vary a CPU store's delay on hardware and capture the first
  changed word, signal acknowledgement and SP interrupt time.
- **Issue clock (#1087)** — Any `SP_STATUS` change wakes a polling RSP in the
  cycle of the change: inside the CPU's store, or after the device events of
  the cycle that made it. Everything else, such as a changed RDRAM word, is
  seen at the poll's next retry, one 65,536-step slice after the last. Both
  instants are deadlines, so the host's stops and unrelated events move
  neither. Three limits remain. The position inside the RSP's loop is not
  modelled. A signal that arrives while the RSP is still working before its
  loop also takes effect at once, because the slice does not record when the
  loop began. Signals the RSP sets in a resumed slice are published when that
  slice starts, not at their own cycles.

## RSP waits with a counted timeout

- **Decision** (#1160) — A raw kick can wait for a CPU signal and give up after a
  number of passes. Such a loop never repeats its state, so the rule above does
  not find it, and the RSP used to count to the end before the CPU ran again.
  `counted_wait.rs` recognizes a loop of one SP_STATUS read, one mask of its
  signal bits, one branch out on them, one counter and one branch back on that
  counter, with NOPs. Any other instruction in it, such as a read of the semaphore,
  a DMA or a store, makes it no wait. The RSP looks after 64, 128, 256 and so on
  up to 4,096 steps and then every 4,096. The RSP then stands still
  (`RspWait::Counted`) until a CPU write changes SP_STATUS or the count is over.
  The passes in between are added at once, and a pass under way at the write still
  sees the old status. Signals set in front of the wait, and those set after it,
  keep their issue cycles.
- **Why not paced slices** — A paced slice runs up to 4,096 steps ahead of the
  clock. A signal that the CPU sets and takes back within one is lost, and the count
  is that far ahead. A wait can stand still because nothing outside the RSP can see
  it count.
- **Evidence** — MIT nemu64-test 3.0.0
  ([rsp/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rsp/mod.rs),
  `ParallelRunning`) waits for 10,000 passes and fails if none is left when the
  CPU answers its first signal.
- **Limits** — The start of the wait is found with a delay, up to as many steps as
  the program ran before it and at most 4,096. Until the clock gets there a signal takes
  effect at that point, and one taken back by then is lost. A wait of fewer passes
  than that delay runs whole. So does any loop with other instructions. The
  position inside a pass is not modelled. An IMEM write by the CPU during the wait
  is seen at the next retry, 65,536 steps after the last.
- **Affected ROMs** — None known. No such wait was found in `3e82a0ca1dd7` and
  `b8b0db1259ca` over 10,800 fields, or in `d3b01e935aec`, `e8e3734c5d24`,
  `1cc9cb70686b`, `d42bf9fd1a49` and `df1b87cac94b` over 3,600, and no column of
  their field traces changed. The rest of the corpus was not run.
- **Capture** — Have the CPU set a signal and clear it after a varied number of
  cycles, and record the passes that the RSP had left.

## Chunks of a high-level graphics task

- **Decision** — On the issue clock (#1087) a resumable renderer's chunk takes
  one RCP cycle (`HLE_CHUNK_RSP_CYCLES` in `lifecycle.rs`), and the first chunk
  also takes its rspboot's cycles. The next chunk starts at that deadline. SIG0
  is sampled there; a yield completes one RCP cycle later. The last chunk also
  waits for the microcode time below.
- **Evidence** — None from hardware: the RSP has no such chunks. The values are
  the ones the block clock already gives a chunk's completion. There, each host
  request ran one chunk, so before the microcode time below a five-chunk test
  task completed at cycle 5, 23, 3,002, 10,002, 2 or 30,002 depending only on
  the host's stops.
- **Alternatives and capture** — The accuracy path runs the real microcode and
  needs no such choice. A cost per display-list command would be closer to
  hardware but needs a measured model. To settle it, record on hardware the time
  from a yield request to the SP interrupt for a known display list.

## Microcode time of a high-level graphics task

- **Decision** — A graphics task that the renderer finishes or yields takes at
  least its rspboot's cycles plus 2,000 RCP cycles, 32 us, from its start
  (`HLE_GFX_UCODE_RSP_CYCLES` in `lifecycle.rs`). Chunks count toward that time
  and a task that runs longer gets nothing added. It had been one cycle, so a
  task without chunks completed 0.47 to 1.12 us after its start. A resumed task
  takes the time again from its own start. A task that the guest asks to yield
  (SIG0) still yields at the next chunk boundary, however early. If the CPU
  halts a task that the renderer has already finished, its FullSync keeps its
  deadline, and `osSpTaskLoad` of another graphics task waits for it: the DP has
  one completion slot. A load in the cycle between the SP and DP completions of
  a task that ran to its end does not wait, nor does one on the accuracy path.
  A raw kick that reaches FullSync in that time still traps.
- **Evidence** — None from hardware for the value. It is a floor: the smallest
  round count that stays clear of the 20 us heuristic bound of
  `rcp.task_turnaround` in `docs/timing-invariants.toml`. The microcode has to
  load its data and decode the list before its BREAK, so one cycle is wrong.
- **Alternatives** — A cost per command would be closer. The renderer does not
  report how many it decoded. `OSTask.data_size` is the guest's own figure for
  the first list only, and nothing on the console checks it. A wrong one would
  then move the SP interrupt. The accuracy path runs the real microcode and
  needs no such choice.
- **Limits** — A heavy list completes too early. DP completion still follows one
  master cycle after SP. Audio tasks under a translated microcode still take
  one cycle.
- **Capture** — Record on hardware the time from the SP start to the SP
  interrupt for an empty display list and for lists of known length.

## Raw RSP signal publication

- **Decision** — For a raw kick, up to its first polling loop, `RspMachine` records the
  eight signal command pairs at the end of each modeled issue cycle. This
  includes transfer stalls and excludes the bubble after a taken delay slot.
  The issue rules in `fn64_audio::rsp::pipeline` choose pairs before stalls.
  A vector partner can therefore move an earlier scalar write to a later
  cycle. An open pair survives a slice limit. The next issue resolves it,
  or the end of the run fixes the final unpaired cycle. A stall in an
  unpaired successor leaves the write time unchanged.
  Convert each cumulative count from kick, including
  IMEM replacements, once with `rsp_cycles_to_master`. The existing SP
  completion and MI deadline still use the full count through BREAK.
  Retained polls and shim tasks keep their existing commit boundaries.
- **Evidence** — The public signal and yield references under
  [RSP polling](#rsp-polling) describe software control. The timing is a
  model choice. On `d42bf9fd1a49`, a recorded-input trace at `8f238a282a25`
  placed two late SIG2 sets 33,504 and 33,969 master cycles after the
  respective CPU clears on the committed clock. Publishing the terminal
  status at kick let the clears erase both future sets. A deadline-only
  control preserved the earlier behavior. A synthetic split at an
  instruction boundary independently checks clear-before and clear-after.
- **Limits and capture** — CPU MMIO is sampled at committed slice time.
  Close races can change order with finer CPU timing. A raw run still
  executes synchronously, so an RSP read cannot observe a later CPU change
  during that run. The model does not interleave every instruction. To
  settle timing, vary CPU clear delays around a hardware RSP signal write,
  including a delay slot, and record status samples and MI-SP assertion.
  A yield request during such a run has [its own rule](#yield-requests-to-a-whole-rsp-run).

## Yield requests to a whole RSP run

- **Decision** (#1089, #982) — The CPU sets SIG0 to ask a task to yield. A raw kick
  that ran whole cannot see that, because it ended inside the kick. If it read
  SP_STATUS at least once, it now finishes 4,096 RSP cycles after the request (6,144
  master cycles, the length of `PACED_SLICE_STEPS`) unless it ends sooner. Its
  type is `SpYieldResponse::FinishEarly`, and `DeviceFabric::answer_sp_yield_request`
  moves its events. Signals it has not set by then come out at that cycle, in order
  and before the SP interrupt. YIELDED stays clear: the task is done, not suspended.
  The RDP's retirement keeps its deadline. The task's own FullSync without a batch keeps
  following the SP by one cycle, because it holds the only DP slot. One that a halted task
  or the CPU's DPC range left there stays. Paced audio, a run that suspended
  in a wait, high-level tasks and a run that never read SP_STATUS keep their end.
- **Evidence** — The public RSP Programmer's Guide, “Task Yielding”: the request is
  SIG0, the microcode looks at it between commands, and a task may finish before it sees
  it, which the CPU tells from SIG1. In `ddafa01182ae`, fields 8,078–8,097, seven graphics
  tasks took 34 to 60 ms of RSP time each. They did real work: 5,020 to 8,088 DMAs and 4,578
  to 6,747 DPC_END writes each, and never more than 0.3% of a task without one. They read
  SP_STATUS 5,661 to 8,824 times, at most 5,167 RSP cycles apart, and it never changed for them.
  Six of the seven got the request 24,606 to 28,968 master cycles after their kick. Audio got one
  buffer per task, its queue never filled, and the thread that reads the controller stopped.
  `12cd9cde3c40` stopped the same way at the start of a match. With this rule both go on.
- **Limits** — A console would usually report YIELDED and take the rest of the task's RSP
  time later. Here that time is gone, so a game that does not wait for the RDP can
  start its next graphics task sooner than on a console. A later graphics task also pulls in the
  retirement of the one before. The usual boot microcode reads SP_STATUS once, so a
  raw task that never looks again still counts as one that can yield. Memory written by the
  rest of the run is visible from the kick, as before.
- **Alternatives and capture** — Running graphics in paced slices lets the microcode
  save itself and yield, which is what a console does. A trial of it (#982) stopped the
  controller in `5e2901b55a23`. The rest of a task could also be charged to the next
  one. To settle the delay, record on hardware the time from a SIG0 write to the
  SP interrupt, and SIG1, over many points of one long display list.

## RSP progress against PI transfers

- **Decision** — A raw kick whose DMEM task header names `M_AUDTASK` runs in
  slices of 4,096 instructions (`PACED_SLICE_STEPS` in `dispatch_lle.rs`).
  Each slice runs when the master clock reaches its first cycle, after every
  device event of that cycle, so its RDRAM accesses happen at most one slice
  early. Signal pairs keep their issue cycles, and the completion time is
  unchanged. Every other RSP program still runs whole at the kick, up to the first
  wait for the CPU. The slice
  length is a host policy.
- **Evidence** — `df1b87cac94b` kicks its synthesis task while up to ten
  384-byte sample transfers are still on, or queued for, the PI bus. Over 30
  emulated seconds, 278 of 1,561 audio tasks read 714 spans that a transfer
  replaced after the kick. At the modeled RSP cycle of each read, every
  transfer had landed, by at least 0.24 ms. Running the task whole at the kick
  mixed the old contents: a crackle that a reference emulator (Mupen64Plus
  2.6.0, RSP-HLE, black-box recording) does not produce. With slices, 9
  seconds of music went from 82 waveform transients to 0, as in the recording.
- **Alternatives and capture** — Interleaving every SP DMA is exact but costs
  a context switch per transfer. Committing PI bytes at the length write, as
  the libultra shims do, cannot help transfers the guest has not started yet.
  To settle it, record on hardware the SP DMA and PI completion times of one
  such task.

## Instruction fetch from unbacked physical ranges

**Decision.** For static KSEG0/KSEG1 jumps, calls and taken branches,
`UnbackedFetchRegion::classify` in `fn64-cpu-runtime` treats the unpopulated
space above 8 MiB, RDRAM configuration, and RCP registers as impossible code
targets. As an fn64 unbacked-fetch modeling limit (matching live
`try_load_physical_w`, `primary_cache`/`read_line`, and [DESIGN.md](DESIGN.md)'s
uncached SP execution rule), SP DMEM/IMEM repeat mirrors
(`0x0400_2000..=0x0403_FFFF`) and cached KSEG0 SP DMEM/IMEM
(`0x8400_0000..=0x8400_1FFF`, where cached 32-byte I-cache line fills cannot
execute from RCP SP memory) also classify as `NoDevice` and compile to a loud
fault, while uncached KSEG1 canonical SP DMEM/IMEM
(`0xA400_0000..=0xA400_1FFF`, matching libultra `rcp.h` and IPL3 execution)
stay eligible for code and still refuse. Treat 64DD ASIC and
IPL space and the PI save domain as absent execution devices. This policy
leaves data accesses alone (SP memory data accesses still alias across
`0x0400_0000..0x0404_0000` in both segments). Revisit the 64DD ranges before
supporting a mounted drive.

**Evidence and alternatives.** [DESIGN.md](DESIGN.md) records the SP
mirrors, RDRAM, save and cartridge-only 64DD data-access rules.
`fn64-runtime`'s `BUS_COST_TABLE` records the PI domain boundaries.
Neither establishes what instruction a CPU would fetch there. Stage A
previously refused the whole image for any such edge. The new gate admits
only edges that compile to an explicit trap, without synthesizing an
instruction from zero or open-bus data. See [the gate rules](DISCOVER-PLAN.md#transfers-into-memory-that-holds-no-code).

**Affected ROMs.** Cold Stage A on be8b26b7c refused 2802bf413584,
49acd3885f13, 52501f827a67, 68a16a82f7f4, 93c8a1be8939, a16a6d76f7ba,
a59e65822d46, bd50055d2559 and c489d247f13d on these targets alone.
3292d99dd93c, 83c4964d5137, 8ea70445136f, c86664acd35c and 467fcb503f38
also have destinations that must still block.

**Settlement.** A hardware trace of cached and uncached transfers with
known cache contents, device population and save data, recording the
fetched word or exception and EPC, would establish actual fetch behavior.
A cartridge trace showing execution from save media would require modeling
that path.

## Set Texture Image address width

- **Decision** — preserve the 26-bit payload from SGI *RDP Command Summary*
  Table 3 in the captured command. The raw and HLE wire decoders and the
  render-join census use the low 24 bits for the texture base, matching
  fn64's color and depth image addressing. The register write makes no
  memory request. The load checks the range against the packet layout.
- **Evidence** — MIT RT64 `d9817c68` with extended RDRAM off masks the
  address to 24 bits (`src/hle/rt64_rdp.cpp` lines 241–247, 283–287 and
  `src/hle/rt64_rdp.h` line 29). In Stage D, `89e15df6042d` issued
  `0x861a0b20` before LoadBlock. The 26-bit check rejected it at field
  1474. The 24-bit policy maps it to `0x001a0b20`. For `363c84be17c7` and
  `9025db18dfa8`, the subsequent LoadTLUT still exceeds installed RDRAM.
- **Alternatives and capture** — bits 25 and 24 could select unpopulated
  memory, or the transfer could be ignored. On hardware, prime TMEM with
  one pattern, place a different pattern at a low RDRAM address and load
  it with each combination of those two bits. Compare the rendered texels
  against the low pattern, the previous TMEM contents and zero.

## Reserved image formats

- **Decision** — Set Texture Image and Set Tile latch image formats 5, 6 and
  7. The raw and HLE decoders keep the value (`ImageFormat::Reserved`), and a
  load moves the same bytes as with format 0. A 32-bit load tile keeps its
  existing non-RGBA lane gap. With the TLUT on, sampling ignores the tile
  format, as for every other format. With the TLUT off, sampling such a
  tile traps by name. `fn64-render-reference` stores the raw field and traps
  on the same sample. Set Color Image still rejects 5 to 7 in the raw
  decoder. The reference refuses them for 16- and 32-bit targets when it
  draws, not when it decodes, so an early rejection is a temporary lane gap.
- **Evidence** — paraLLEl-RDP (ares 99a40a4) `op_set_texture_image` and
  `op_set_tile` in `rdp_device.cpp` store the three bits unchecked. Its
  `shaders/texture.h` `sample_texture` has no case for 5 to 7 and leaves the
  texel uninitialized, so it does not settle sampling. In Stage D,
  `d24b70cb3303` uses format 5, 16-bit for Set Texture Image and Set Tile
  at field 7,259 for a Load Block through tile 7, then samples the bytes
  through tile 0 as CI4. The surrounding commands are all defined and in the usual order.
- **Alternatives and capture** — direct sampling could alias a defined
  format. On hardware, load a known pattern, then draw it through a tile of
  each reserved format at each size with the TLUT off, and compare the
  texels with formats 0 to 4.

## Mirrored 32-bit texture loads

- **Decision** — For a non-YUV 32-bit image and non-YUV 16-bit load tile,
  each pair of 64-bit source words writes one linear TMEM word in order.
  The second wins. An unpaired word lands whole. Each LoadTile row starts
  a new pair sequence. LoadBlock uses this rule while every word stays on
  T=0. If DXT advances T, wgpu still declines and the reference retains
  its previous split-bank layout pending evidence.
- **Evidence** — The reference `gbi/tmem.rs` function `load_mirrored_rows`
  matches wgpu's `MirroredLinear64` (#329). The wgpu geometry tests compare
  this mapping with the paraLLEl-RDP 388d70f TMEM update model. RT64
  f0728a25 HLE also selects the RGBA32 split by load tile size. The public
  load descriptor permits different image and tile sizes. The precise
  overwrite rule remains unverified on hardware. Synthetic cases only,
  with no known affected corpus hash.
- **Alternatives and capture** — A source-sized split would populate both
  halves. A linear copy without mirroring would keep every word. On hardware
  prime both halves, load five distinct 32-bit texels plus a sixth padding
  texel, then read both halves through RGBA16 tiles. Repeat with a second
  row and with LoadBlock DXT just below and at the first T advance.

## TMEM reads from unpopulated RDRAM

- **Decision** — On an 8 MiB system, raw LoadBlock, LoadTile and LoadTLUT
  take zeroes for reads in `[0x00800000, 0x01000000)` and wrap addresses
  modulo the 24-bit RDP bus (`0x01000000`). `ResourceRegion::tmem_source`
  classifies each contiguous segment, and `push_source_byte_regions` in
  `crates/fn64-render-wgpu/src/tmem/wire.rs` splits a row or span crossing
  `0x00800000` or wrapping past `0x01000000` into contiguous backed (`Rdram`)
  and unpopulated (`UnpopulatedRdram`) segments while `word_source_bytes_buf`
  in `crates/fn64-render-wgpu/src/production/execute.rs` bridges any 64-bit
  word straddling such a boundary and counts `read.rdp_unpopulated_rdram_zero`.
  The transfer still overwrites TMEM. Smaller captures retain their installed
  bounds.
- **Evidence** — The SGI *RDP Command Summary* describes the load fields,
  but does not establish the return value of an absent memory module.
  This follows the CPU and SP DMA policy in fn64 (see the unpopulated
  RDRAM discussion in [DESIGN](DESIGN.md)). In Stage D, `363c84be17c7`
  loaded 16 palette entries at `0x009750a0` and `9025db18dfa8` loaded
  256 at `0x00b75f08`. These commands establish the addresses only.
- **Alternatives and capture** — On hardware with 8 MiB, prime TMEM and
  low RDRAM with distinct patterns. Repeat each load above 8 MiB while
  varying the preceding bus data. Render the texels and palette indices
  to a backed target and compare against zero, retained TMEM, the low
  address alias and the preceding bus pattern.

## LoadTLUT source span

- **Decision** — For a single row with integral coordinates, LoadTLUT
  reads 16-bit entries from SL through SH inclusive. The first source
  entry is `TL * image_width + SL`. The tile descriptor selects the first
  destination word. See `tlut_source` in
  `crates/fn64-render-wgpu/src/tmem/wire.rs`, the reference GBI decoder,
  the ABI render-join census and the TMEM inspector. Both wire decoders
  and the reference reject reversed S. Fractional coordinates and multiple
  rows remain temporary gaps in the raw and HLE wire decoders.
- **Evidence** — The public libultra `gDPLoadTLUTCmd` macro sets SL to
  zero and encodes the count minus one in SH. It cannot distinguish a
  count from an endpoint for shifted loads. MIT RT64 `d9817c68`, HLE
  `src/hle/rt64_rdp.cpp` lines 549–555, offsets the source and computes
  the width from both endpoints. With diagnostic IPL3 stage 2 enabled,
  `4e51142acac6` selected entries 568 through 583 at field 1994. Treating
  SH alone as a count minus one would exceed the 256-entry palette.
  The same batch selected entries 16 through 31 on row 1008 with image
  width one, placing the first source entry at index 1024.
- **Long transfers** — A 10-bit integer S span can select up to 1024
  entries. The 256-entry limit applies to CI lookup. We require a starting
  word in high TMEM, then write each 16-bit entry four times across one
  word, advancing modulo 512 words. Later writes replace earlier ones.
  At field 1845, `46bc15e6fa24` requested entries 0 through 1023 at word
  256. SGI *RDP Command Summary* Table 10 describes the high-half start,
  quadrication and normal indices 0 through 255. It leaves overflow
  unspecified. MIT RT64 `d9817c68` uses both endpoints for the transfer
  length and a full TMEM mask for ordinary TLUT writes
  (`src/hle/rt64_rdp.cpp` lines 400–437 and 549–555). This is emulator
  evidence. To distinguish this policy from clamping, ignoring the load
  or wrapping within the high half, prime both halves on hardware and
  load 257, 513 and 1024 distinct entries starting at word 256. Render
  each half as RGBA16 with lookup disabled and compare words 0, 255,
  256 and 511 to the corresponding source entries.
- **Alternatives and capture** — SL could be ignored or could offset the
  destination instead. On hardware, prime TMEM with a known palette and
  supply distinct colors at source entries 0 through 7. Load entries
  4 through 7 and render indices 0 through 7. Compare the first changed
  index, number of changed entries and returned colors. Repeat with a
  distinct second row and TL and TH both set to one.

## Active VI window with zero stride

- **Decision** — `ViPresentation::source_blanked` treats zero effective
  `VI_WIDTH` as a black field. Preserve the live words and active extent,
  continue retraces and resume reads once a stride is programmed. Reserved
  pixel types still fail validation.
- **Evidence** — `e34165bdcfcf` latches an active window with no stride.
  [N64brew VI_WIDTH](https://n64brew.dev/wiki/Video_Interface) defines the
  12-bit width but leaves this transient output unspecified.
- **Alternatives and capture** — set the width to zero for one field between
  two distinct test patterns on hardware. Compare black with a repeated
  source row and the previous field.

## VI filter reads beyond installed RDRAM

- **Decision** — the reference and wgpu scanouts use their existing held-edge
  sampling rule when only the filter needs rows beyond installed memory.
  `ViSourceFootprint::fit_filter_rows` keeps only whole rows. A missing
  centre row in a partially backed image still fails validation.
  When the origin itself selects an unpopulated slot, the ABI presents a
  black field and counts `read.vi_unpopulated_zero`, following the CPU and
  SP DMA policy for unpopulated RDRAM. The latched origin stays intact.
- **Alternatives** — zero-fill or wrap the extra reads, or reject the field.
  [N64brew VI_ORIGIN, VI_WIDTH and VI_V_SCALE](https://n64brew.dev/wiki/Video_Interface)
  describe the address and vertical step but do not settle this bus edge.
  See [VI filters](VI-FILTERS.md) for the bounded digital rule.
- **Evidence** — `83c4964d5137` ends exactly at the limit. `8160abe7d4b9`
  leaves 64 bytes past its last complete row in Stage D. For `c489d247f13d`,
  the guest doubles `osMemSize` before subtracting a framebuffer and writes
  the resulting 24-bit VI origin directly. The [memory map](https://n64brew.dev/wiki/Memory_map)
  and VI register docs do not specify the returned colour from absent RAM.
- **Settle** — capture fractional vertical scaling on hardware with a coloured
  final row and a contrasting row at address zero. Compare the bottom line
  against held, wrapped and black inputs. Then move the origin beyond
  installed memory and check for black, wrap or stale bus data.

## 1. Shade on rectangles and unshaded raw triangles

- **Decision:** zero in the combiner. These commands lack shade coefficients. Texture
  rectangles read 0 first (docs/rt64/RT64-GUARD-AUDIT.md A1). A raw-DPC
  triangle without shade coefficients has admitted `SHADE`/`SHADE_ALPHA` and
  read 0 since c06ce1845, in the combiner admission of
  `crates/fn64-render-wgpu/src/targets/fragment/shading.rs`.
- **Rectangle blender:** texture rectangles and combined fills also supply
  zero for `A = Shade`. Each visible rectangle selecting it in either cycle
  counts once as `rdp.rectangle_shade_alpha_zero` (Unmodeled). See
  `BlendShadeAlphaSource::RectangleZero` in `targets/fragment/stages.rs`.
  Unshaded triangles still refuse this blender selector.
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
  Its rectangle validation still rejects combiner and blender `SHADE`
  (`crates/fn64-render-reference/src/backend/validate.rs`), where wgpu reads 0.
- **ROMs:** fad992120c1e (`G_CC_DECALRGB`, alpha `D = SHADE`; the task
  aborted at about field 370). It is filed under the #359 signature, which
  #358 shares in form. The ledger cuts both signatures at 160 characters,
  before the refused selector, so the other ROMs under them are not yet split
  between shade and texel refusals. A texture rectangle selects blender
  shade alpha at field 540 on e6da7c261277 with the JR correction.
- **Settle:** a raw-DPC silicon vector (docs/RDP-SILICON-VECTORS.md). Draw a
  shaded triangle with a known shade, then an unshaded triangle whose
  combiner outputs `SHADE`. Read back the framebuffer. Repeat with a different
  first shade: a result that tracks it means stale, and a constant black means
  zero. Repeat with a texture rectangle and a combined fill blending two
  distinct constant colors using shade alpha and its complement. Vary the
  preceding triangle's alpha and compare against a zero-weight control.

## 2. TEXEL0 on an untextured raw triangle

- **Decision:** sample the triangle's current tile at S = T = 0 (landed in
  a219ede8d). The command carries no texture coefficients, so the
  interpolants read 0, as shade does in entry 1. With perspective correction
  on, W is also 0 and 0/0 has no quotient, so S and T are used undivided.
  The combiner admission is in
  `crates/fn64-render-wgpu/src/targets/fragment/shading.rs`.
- **Alternatives:**
  - Refuse, loudly (fn64's behavior before a219ede8d).
  - Sample at the coordinates the previous primitive left.
  - Read a zero texel.
- **Sources:** none found that states the value.
- **ROMs:** 8be27129642a draws with it.
- **Settle:** a raw-DPC silicon vector. Load a tile whose texel (0,0) differs
  from every other texel. Draw a textured triangle with distinct S/T, then an
  untextured triangle that selects `TEXEL0`. Run it with perspective
  correction off and again with it on.

## 3. CP0 Count at game entry

- **Decision (#959):** `crates/fn64-session/src/boot_clock.rs` applies the estimate in
  [IPL3 elapsed Count](design/toolchain-and-lanes.md#ipl3-elapsed-count) for the five observed
  builds. Keep zero for unmeasured builds and honor explicit diagnostic
  overrides. Every replayed build resets Count before RDRAM setup, so
  pre-IPL3 elapsed time contributes zero even though its duration is unknown.
- **Alternatives:**
  - A value measured at the IPL3 handoff: one constant per IPL3 variant, since
    each CIC's IPL3 runs different code. Never one value per ROM.
  - The boot-capture context from a reference core.
  - Run the cart's own IPL3 (ROM 0x40 to 0x1000, not PIF firmware) and
    count its cycles. Boot capture already runs a bare-metal VR4300 with PIF
    RAM and PI and SI DMA, so running it is feasible. It would not give the
    hardware value alone. Count also runs during the PIF ROM's code before
    IPL3, which fn64 may not source. IPL3's own time goes to instruction
    fetches from SP DMEM, its checksum loop over the copied code, and the
    1 MiB boot copy by PI DMA. Boot capture charges none of these at a
    hardware cost: its DMA completes at once and its Count is half the
    retired instructions. The result would come from fn64's timing model
    and still need one measurement per IPL3 variant to
    calibrate.
- **Sources:** no allowed document states Count at the handoff. From ares'
  source (ISC): Count is 0 at power-on and advances through the real PIF and
  IPL3 code, with no fixed value at the handoff. The mupen64plus-core
  debugger build, single-stepped, reads 12,044,508 at entry on c5b7cf3523de
  (#413). That is the core's boot model, not hardware.
- **ROMs:** 3190fbb3e565, 88268ce770ff and c5b7cf3523de under GuestKernel,
  the default since the #767/#768 A/B (#412, #413). The nightly watch list
  follows all three.
  - Before timer init, `osContInit` compares raw Count with its 0.5 s
    threshold (23,437,500 ticks). Below it, `osContInit` calls `osSetTimer`
    on a timer list that is not yet initialized. A TLB fault follows, and the
    idle thread spins.
  - The game's own order causes it, not a missed init: a write watch on the
    list head (3190fbb3e565, GuestKernel) sees one store before the fault,
    the zero of BSS clearing. Since the carts run on hardware, Count there
    must already be at or above the threshold.
  - HostKernel hides this because the host `osContInit` never calls the
    guest's `osSetTimer`.
  - e323fa5e4822 fails a different way for the same reason. Its controller
    thread waits in `osContInit`'s 0.5 s timer, using the same queue it later
    uses for SI completions. The main thread posts two commands to that
    queue in the meantime, and `osContInit` takes them as SI completions. It
    then starts its read DMA while the write DMA is still running, so the
    read is dropped as SI-busy. The game's controller state machine then
    waits forever (RDRAM dumps walked with libultra's thread list, write
    watches on the queue).
  - Seeding Count at 23,437,500 at entry (a local k10-probe build, 600
    fields, nightly flags, 2026-12-16) recovers all four: 3190fbb3e565 249
    gfx tasks, 88268ce770ff 249, c5b7cf3523de 248, e323fa5e4822 14. Control
    515b2302fefe is unchanged; 1a4672323200 has 542 gfx tasks against 515 in
    #768, not checked for run noise. The other 8 ROMs in the live-VI,
    no-gfx list did not move.
  - The mupen debugger reads 17,838,726 at `osContInit`, under the
    threshold. Either its HLE boot clock runs short of hardware or that read
    was not this call; not settled. The fix may also need the time from
    entry to `osContInit` (2.5M ticks in fn64 against 5.8M in the
    reference), for example IPL3 PI DMA duration.
- **Settle:** on hardware, a test ROM (libdragon, Unlicense) that reads Count
  in its first instruction, booted through each IPL3 variant. Or an ares GDB
  session (tools/ares/README.md) that breaks at the entry PC and at
  `osContInit` and reads Count at both. Tried 2026-12-15 on ares v148 with
  HLE boot (no PIF firmware) on both ROMs plus 1a4672323200. The game runs,
  but entry-PC breakpoints never fired, so no value was captured (#413). Then
  seed one documented value per IPL3 variant and rerun the four ROMs and
  controls40 under GuestKernel.
- **Validation:** timer-threshold probes measure sensitivity only. Freeze
  independently derived timing before paired replays. Any protected tier
  loss blocks promotion. Do not calibrate against a target's pass rate.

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

## 6. Power-on TMEM and tile state

- **Decision:** zero. A TMEM byte no load wrote reads as 0, and a tile no
  `SetTile`/`SetTileSize` defined reads as the all-zero descriptor and
  extent (RGBA at 4 bits, which decodes as I4, over TMEM word 0, one texel).
  A half-defined tile keeps its defined half and reads the other as zero.
  Each such read counts a `NeverWritten` diag, so the census ranks the ROMs
  that depend on it:
  - `tmem.texel_byte` per byte the CPU texel reader reads
    (`crates/fn64-render-wgpu/src/tmem/read.rs`, `read_tmem_byte`), and
    `tmem.rank_one_texel`/`tmem.rank_one_palette` on the rank-one texrect
    path (`targets/texrect/rank_one.rs`). A bilinear corner with zero weight
    is not read.
  - `rdp.tile_unset` per draw that binds an undefined tile
    (`TexrectTileBinding::or_power_on` and `try_from_neutral_slot` in
    `targets/fragment/shading.rs`), and per pixel under the LOD stage.
  - `tmem.gpu_tile_footprint` per GPU draw whose tile rows cover a
    never-loaded word (`TmemGpuProjection::tile_footprint_has_unwritten`).
    For reversed clamp bounds it checks the two endpoints and adjacent
    taps after addressing on each axis, excluding the gap between them
    (render-wgpu README M4.3.3d).
    `shaders/tmem_sample.wgsl` reads such bytes as 0 and does not report
    them, so this counts draws that may read power-on bytes, not reads.
  A real load-emulation bug looks the same as power-on state, so it shows up
  as a ranked diag rather than a refusal.
- **Alternatives:** refuse the draw (fn64's behavior before this entry: it
  aborted the render task); a fixed non-zero pattern; whatever an earlier
  power cycle left (not modelable).
- **Sources:** n64brew (Reality Display Processor/Pipeline and /Commands)
  says nothing about TMEM or tile descriptor contents after reset. Zero is
  this log's choice, not a sourced value. The RGBA-at-4/8-bit decode follows
  docs/rt64/RT64-LANE-DIVERGENCES.md D6 (RT64, MIT, "replicated by
  observing hardware behavior"; the reference lane already did it).
- **ROMs:** 6ac38612aaae samples a never-set tile (2-cycle TEXEL1 alpha on
  tile + 1) in its first packet. b440ff2e3bdc reads a never-loaded TMEM byte
  (0x17c) as a bilinear neighbour. Both drew those rows only once colour
  images taller than the host height kept their rows.
- **Settle:** a silicon vector run straight after a cold boot: draw a
  textured rectangle through a tile nothing set, then one through a set tile
  over TMEM nothing loaded, both before any load, and read back the colour
  image. Repeat across several cold boots, because power-on SRAM may not be
  stable.

## 7. Power-on `SetConvert`/`SetKey` registers, and the `K4`/`K5` scale

- **Decision:** the combiner's `K4`/`K5` read the `SetConvert` and
  `KEY_CENTER`/`KEY_SCALE` read the `SetKeyR`/`SetKeyGB` current at the
  draw's stream position (`RdpDrawState` in
  `crates/fn64-render-wgpu/src/production/state.rs`). A register the guest
  never wrote reads zero and counts a `NeverWritten` diag per draw that reads
  it: `rdp.convert_unset`, `rdp.key_unset` (`TexrectShading::base_inputs`).
  `K4` is its signed nine-bit field over 255 and `K5` over 256; centers and
  scales are over 255 (`CombinerConstantRegisters` in `state.rs`). The GPU
  tile raster uploads none of these, so such draws run on the CPU lane.
  The reference also initializes all six conversion coefficients to zero.
  Dual-tile raw triangles follow its `Texture::sample_rdp` rule on each
  sampled input. Mode 0 converts a point sample, mode 5 converts after
  filtering, and mode 6 bypasses conversion. This includes non-YUV samples
  on this path. The non-YUV behavior is a renderer parity choice pending
  hardware evidence (see D11 in `docs/rt64/RT64-LANE-DIVERGENCES.md`).
- **Alternatives:** refuse an unset register, start from the public
  `gbi.h` `G_CV_K0`..`G_CV_K5` YUV preset, normalize `K5` over 255,
  or restrict conversion to YUV tiles as the wgpu rectangle path does.
- **Sources:** SGI's public *RDP Command Summary* ("Set Convert", "Set Key
  R/GB") gives the field layouts and names `K4` an offset and `K5` a scale;
  neither it nor n64brew gives the registers' reset contents. The scales
  follow fn64-render-reference (`gbi/types.rs` `ConvertState::k4`/`k5`,
  `KeyState::center_unit`/`scale_unit`), which is fn64's own reading, not a
  silicon measurement.
- **ROMs:** b5470d259dfe reads `K5` in colour slot C on a raw triangle;
  8ea70445136f reads `KEY_SCALE` in colour slot C on a texture rectangle.
  Both aborted the render task on the refusal.
- **Settle:** silicon vectors after a cold boot that draw with
  `(PRIMITIVE - K4) * K5` and `(PRIMITIVE - KEY_CENTER) * KEY_SCALE` before
  any `SetConvert`/`SetKey*`, then again after writing extreme fields (`K4`
  = -256 and 255, `K5` = -256 and 255, scale 255), reading back the colour
  image.

## 8. XBUS DPC_END past the end of DMEM

- **Decision:** with DPC_STATUS XBUS set, a DPC_END write more than 4 KiB
  (all of DMEM) past CURRENT fetches nothing. END keeps only its DMEM offset
  (bits 11:3) and CURRENT stays put, so the next END inside DMEM resumes from
  CURRENT. Each such write counts as the unmodeled census id
  `write.xbus_dpc_end_past_dmem_fetches_nothing`. The `c9` arm of
  `RspMachine::write_cp0` in `crates/fn64-audio/src/rsp/recomp/runtime/mod.rs`
  holds the rule. Its other shape, an offset above CURRENT, traps, because no
  ROM exercises it. This is an open differential.
- **A range of at most 4 KiB that crosses 0x1000** goes on at the start of
  DMEM. CURRENT and END keep the address past it. The CPU's END writes do this
  (`xbus_submission` in
  `crates/fn64-abi/src/task_dispatch/rsp_commit/scheduled.rs`). An RSP's still
  trap, and so does a CPU range longer than 4 KiB. MIT nemu64-test 3.0.0
  ("RDP STATUS: Run from DMEM (xbus) (overflowing dmem)", in
  [rdp/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rdp/mod.rs))
  draws from such a range and reads CURRENT back.
- **Alternatives:** wrap the 24-bit CURRENT through DMEM modulo 4 KiB until
  it reaches END (ares' behavior); drop the transfer and move CURRENT to END.
- **Sources:** n64brew "Reality Display Processor/Interface" documents the
  XBUS bit and the 24-bit START/END/CURRENT registers, but not an XBUS range
  past DMEM. ares (ISC) was observed as a behavioral reference only, and none
  of its code is used in fn64. Its command loop runs CURRENT to END over 24
  bits, and its DMEM read masks the address, so it wraps.
- **ROMs:** 159dde164c47's restart ucode reads DPC_CLOCK and writes it to
  DPC_END whenever the clock's low 13 bits are zero. In a 1,835-task census,
  exactly one task hit that case, at field 3419 of a Stage D explore run. A
  static scan finds the same routine in 9 of 358 corpus ROMs, 3 byte for byte
  and 6 that differ only in one branch offset. That count is a lower bound,
  because compressed ucode can't be scanned.
- **Experiment** (an experiment-only Stage D build, never landed; evidence in
  the lane's corpus-audit `xbus/arm-*` directories):
  - The wrap arm replays non-command DMEM bytes and stops on an opcode with
    no public command width.
  - The offset arm (the decision above) and the drop arm both run 4800
    fields. Their frame hashes are identical, and the picture moves smoothly
    through the event (80 distinct frames in fields 3400-3480).
  - For this ucode the two arms cannot differ: END's DMEM offset is 0.
- **Settle:** a silicon vector that sets XBUS, writes START inside DMEM and
  END more than 4 KiB past it, once with an END offset below START and once
  above. It then reads back DPC_CURRENT, DPC_END and DPC_STATUS, and the
  framebuffer.

## 9. `ZMODE_INTER` coverage adjustment on a wrapping fragment

- **Decision:** a wrapping interpenetrating fragment that is in front and
  within the DeltaZ range (`farther`) is written as the opaque wrap rule
  writes it: strict in-front compare, its coverage unadjusted. Every other
  wrapping relation already took that rule. Each such fragment counts an
  `Unmodeled` diag `rdp.zmode_inter_cvg_unadjusted`
  (`DepthModeDecision::PassWithoutInterpenetrationAdjustment` in
  `crates/fn64-render-wgpu/src/depth_mode.rs`; both CPU raster paths count
  it). fn64-render-reference does the same, so the lanes agree.
- **Alternatives:** refuse the draw (fn64's behavior before this entry: it
  aborted the render task); scale the fragment's coverage by some function
  of the Z difference over DeltaZ (no allowed source gives one); reject the
  fragment.
- **Sources:** Programming Manual 15.7, "Blender Modes and Assumptions",
  section "Interpenetration, OPA_INTER, XLU_INTER": the mode "requires using
  the wrapping of coverage to select whether to do the coverage adjustment",
  and in opaque mode "the lines of intersection will alias". Neither that
  section nor 15.5 (whose compare equations are images) nor n64brew
  (Reality Display Processor/Pipeline and /Commands, which only name the
  mode) publishes the adjustment's arithmetic. paraLLEl-RDP `depth_test.h`
  locates the case (`overflow && front && farther`), as
  `docs/RDP-SILICON-VECTORS.md` already notes.
- **ROMs:** on main eb0ac229, a 180-second Stage D run aborts on this
  refusal in 15 corpus ROMs, including 19ab87158253, 357f26c6cd72,
  42e4d8cde3c1 and 7de1a8fb2a95 (issue #271).
- **Settle:** the `z_mode_inter_coverage_sweep` capture in
  `docs/RDP-SILICON-VECTORS.md` (384 points over cycle mode, relation,
  incoming coverage and stored coverage) gives the stored coverage and
  admission per point; fit nothing beyond what it shows.

## 10. 6105/7105 RSP handoff

- **Decision:** For this IPL3 digest, start the RSP program with
  `SP_DRAM_ADDR = 0x3d8` and release its semaphore after the modeled 1 MiB
  PI transfer. Convert CPU cycles to RSP cycles at 2/3 and count complete
  iterations of the measured two-branch poll. The CPU and RSP start offset,
  sub-iteration phase and pre-program DMA address lack a hardware capture.
- **Sources:** [n64brew Initial Program Load](https://n64brew.dev/wiki/Initial_Program_Load)
  (IPL2, Nintendo proprietary IPL3), [RSP interface](https://n64brew.dev/wiki/Reality_Signal_Processor/Interface)
  and [CPU pipeline](https://n64brew.dev/wiki/Reality_Signal_Processor/CPU_Pipeline).
  The relocation from cartridge offsets `0x554..0x888` to physical 4, RSP
  image at `0x7d4..0x874`, semaphore loop and two-bank exit fill are local
  observations of this IPL3 build under the clean-room protocol. The initial
  DMA address is inferred from two independent first-task consumers of r11.
- **IMEM writeback:** The same IPL3 program sets up an IMEM write DMA at
  cartridge offsets `0x848..0x868`. Its register writes select IMEM `0x120`,
  physical RDRAM `0x2fb1f0`, and 24 eight-byte rows with stride `0xff0`.
  The boot RDRAM owners install those rows because the register handoff
  runs in scratch memory. Leaving the destination zero stalls b6347d9f1f75
  before VI setup. A scan of 19 matching inputs (13 distinct after byte
  order normalization) found references to the two row addresses in seven
  distinct images. Comparisons in 159dde164c47 and 21c0c73d97d5 identify
  the second word of row 0 and first word of row 3
  with unique words at offsets `0x73c` and `0x750` in this stage 2 image.
  b6347d9f1f75 checks the latter. Both positions give the
  same cartridge offset minus IMEM offset, `0x618`. Model the contiguous
  source `0x120..0x1e0` from `0x738..0x7f8` in the normalized cartridge.
  This is an inference for the DMA window. Only two of its words have
  independent comparisons. This includes an assumption that the last
  36 bytes also cover the beginning of the RSP program at `0x7d4`. Its
  interpreter PC is relative to the isolated program. The IPL3 prologue
  at `0x40..0x78` updates SP memory using prior contents. The cartridge
  alone does not establish the full pre-start IMEM image.
- **Alternatives and evidence:** Resetting the RSP loses the register file.
  On 49acd3885f13 and 159dde164c47, the first task takes a different path.
  Subsequent SP DMAs replace CPU instructions at physical `0x828e0` and
  `0x96f60` respectively. Preserving registers alone misses the second case
  because the first task also reads DMEM. No guest code or DMA is suppressed.
- **Settlement:** Capture SP DMA registers before the RSP start and use a
  first-task register dump on hardware to check r5, r11, vector state and
  both banks. Capture IMEM before the write DMA or read all 24 destination
  rows at cartridge entry to verify the contiguous mapping. Recheck the
  full digest cohort.

## 11. The combiner's `NOISE` value

- **Decision:** `NOISE` (color slot A) reads one byte per fragment from
  `FragmentNoise` in `crates/fn64-render-wgpu/src/targets/fragment/noise.rs`:
  a SplitMix64 finalizer of the draw's seed and the pixel's screen position.
  The seed is the draw's command ordinal in its packet, salted with the
  destination target's generation, so the pattern changes from one draw to
  the next. The per-draw CPU executors (raw triangle, texture rectangle,
  combined fill) evaluate it; every draw that reads it counts the
  `Unmodeled` diag `rdp.combiner_noise_policy`. The GPU tile raster, its CPU
  twin and HLE decline such a draw (`RdpRasterError::UnsupportedCombinerNoise`),
  so the guest-resolution image always comes from a CPU executor. The
  host-resolution replay (`host_noise` in
  `shaders/presentation_host_fragment.wgsl`) hashes the guest pixel position
  alone, so its grain is fixed in place.
- **Alternatives:** refuse the draw (fn64's behavior before this entry: it
  aborted the render task); a constant per draw (a flat color where hardware
  shows grain); a sequential stream like fn64-render-reference's
  `NoiseState`, which advances once per covered fragment. A sequential
  stream makes the byte depend on raster order, which the banded parallel
  rasters do not fix. The two lanes' bytes differ; both are policies.
- **Sources:** the Programming Manual defines one random value per pixel and
  routes it to combiner `NOISE`, RGB/alpha dither noise and `G_AC_DITHER`
  (as `fn64-render-reference/src/raster/mod.rs` `NoiseSample` cites). It
  publishes neither the generator nor its seed, and n64brew only names the
  input.
- **ROMs:** on main 79e56cd7, a 180-second Stage D run aborts on the
  slot-A `Noise` refusal in 5476523049dd (a triangle) and 8160abe7d4b9 (a
  texture rectangle).
- **Settle:** a capture of a one-cycle rectangle drawing `NOISE` passed
  through, over several frames and positions, read back from the color
  image. It can show the value distribution and whether the pattern moves
  per frame or per draw; the generator itself stays unrecoverable unless the
  capture reveals its period.

## 12. Texel inputs on a one- or two-cycle `FillRectangle`

- **Decision:** a combined `FillRectangle` reading `TEXEL0` or `TEXEL1`
  reads the all-zero texel for both. `TEXEL0` already did; `TEXEL1` is
  admitted on the same ground. Each visible fill reading either texel
  counts the `Unmodeled` diag `rdp.fill_rect_texel_zero` (`targets/fill.rs`).
- **Alternatives:** refuse the draw (fn64-render-reference refuses any
  texel input on a combined `G_FILLRECT`, "carries no texture
  coordinates"); sample the tile at S = T = 0, as an untextured raw
  triangle does (entry 2).
- **Sources:** the `FILL_RECTANGLE` command carries no texture coordinates
  and no tile index (n64brew Reality Display Processor/Commands). Nothing
  public says what the texture unit outputs while one runs in one- or
  two-cycle mode.
- **ROMs:** on main 79e56cd7, a 180-second Stage D run aborts on the
  slot-C `Texel1` refusal in af2ac2550273. On d7f9fe6cf, the same refusal
  occurs at field 4961. A second fill on cd5fb12c0295 reads `TEXEL1` in
  alpha slot A at field 7611, multiplied by environment alpha in cycle 0.
- **Settle:** a one-cycle `FILL_RECTANGLE` with color `TEXEL0` (then
  `TEXEL1`) passed through, after loading a non-zero texture into TMEM and
  setting tile 0 (then tile 1) to cover it, read back from the color image.

## 13. The `G_AC_DITHER` alpha-compare sample

- **Decision:** a fragment under `G_AC_DITHER` writes iff `alpha * 256 >
  byte * 255`, where `byte` is the draw's `FragmentNoise` byte at the
  fragment's screen position (entry 11): the same byte combiner `NOISE`
  reads there. `DitherSample` in
  `crates/fn64-render-wgpu/src/targets/fragment/noise.rs` maps a texture
  rectangle's draw-relative column and row to the screen. The per-draw CPU
  executors (raw triangle, texture rectangle, combined fill) evaluate it,
  and each such draw counts the `Unmodeled` diag
  `rdp.alpha_compare_dither_policy`. The GPU tile raster and its CPU twin
  still refuse the mode (`NoiseThresholdUnavailable`), and the diagnostic GPU
  triangle draw refuses it by name
  (`WgpuRawDpcExecutionError::AlphaCompareDither`). These are GPU lane gaps.
  The host-resolution replay compares against its own noise (entry 11). The reference raster admits the
  mode. The plan collector used to panic on every such triangle.
- **Alternatives:** an independent sample (the comparison and combiner
  `NOISE` would then disagree where a program reads both); a threshold
  endpoint like the `Noise` dither modes' (a gate has no bounded effect, so
  either endpoint draws all or nothing where hardware draws a fraction).
- **Sources:** the Programming Manual (§15.5.4) compares alpha against a
  random value per pixel and routes one random value to combiner `NOISE`,
  the dither noise modes and `G_AC_DITHER`; `fn64-render-reference`
  (`raster/blend.rs` `alpha_compare_value`) and RT64's shader (one
  `nextRandUint` sample, docs/DESIGN.md) both share it. The comparison is
  the reference lane's eight-bit cross-multiply.
- **ROMs:** on 88741da5 (main plus entry 11), the 180-second Stage D run
  stopped in triangle planning on `3e82a0ca1dd7`, `779fa692d07c`,
  `c41c9679fee7`, `d6b8538dd63f`, `f6070df42b54` and `f80cae340efa`.
  The combined-fill executor refused the same mode on `2be0f861c307`.
  With the policy, six reached 10,800 fields. `f80cae340efa`
  advanced from 234 to 4,516 fields before a separate `Intensity/Bits16`
  texture fetch refusal. All seven recorded the dither diagnostic.
- **Settle:** a capture of a one-cycle rectangle drawing `NOISE` as color
  with constant alpha 0x80 under `G_AC_DITHER`; every written pixel's noise
  value at or below the cutoff confirms the shared sample.

## 14. Low RDRAM left by IPL3

- **Decision:** the shared corpus cold boot installs measured IPL3 stage 2
  in low RDRAM before ROM publication, then restores the boot globals.
  The 6106/7106 build writes 6104 to `osCicId`. After ROM load, install
  measured SP exit banks, retaining the separate 6105/7105 RSP handoff.
  Unmeasured images retain their existing boot state. The k10 probe flag
  `--diag-ipl3-stage2` now reports the default installation.
  See `Ipl3Build::stage2`, `Ipl3Build::sp_exit` and `crates/fn64-session/src/start.rs`.
- **Sources:** local observations of each build's IPL3 bytes in the corpus
  (docs/CLEAN-ROOM.md, measured ROM observations). Each build copies ROM
  `[start, end)` from SP DMEM to KSEG1 RDRAM and jumps there: 6101
  `0x4b4..0x778`, 6102/7101 `0x4c0..0x774`, 6103/7103 `0x4c0..0x768`, 7102
  `0x4c0..0x750` (measured on `6604c219c283`), all to `0x0`; 6105/7105
  `0x554..0x888` to `0x4`. The 6106/7106 build XORs each
  word with a key stream: `k0 = s6 * 0x0260bcd5 + 1`, then `k * 0x0260bcd5`
  per word, with `s6` the CIC seed 0x85 that
  `derive_cic_boot_context` already passes. Decrypted that way, its stage 2
  stores 6104 at `0xa000_0310`. The 7102 stage 2 never writes `osCicId`
  (`CicIdStore::NotWritten`), ignores `header[0x08]`, and hardcodes
  `0x8000_0480` for both `PI_DRAM_ADDR` (`rom[0x4c8..0x4d4]`) and its final
  `jr` (`rom[0x740..0x748]`). Each stage 2 ends by filling both SP banks:
  6101, 6102/7101, and 7102 with zeros; 6103/7103 and 6106/7106 with
  `0xffffffff`, then IMEM word 0 with 6103 or 6104. The 6105/7105 exit is the
  RSP handoff (#10).
- **Why it matters:** two 6106 ROMs check this memory before they start.
  5320594232f0 compares `osCicId` with 6104 and words at `0x164`, `0x1bc`,
  `0x234`, `0x28c` and `0x2b8` with constants, and hangs if any differ.
  e8a63388c38f reads `0x164` and `0x2b8`. 7b4970b3e948 (6103/7103) sums
  three checks (ROM word `0x574`, IMEM word 0 is 6103, DMEM word 0 is
  `0xffffffff`) and runs its game loop only when all three pass (its SP bank
  exit is now also retained by default in `198edbda5`). With seed 0x85 the decrypted
  stage 2 matches all five constants; no other 8-bit seed matches any of
  the four tried (`0x164`, `0x1bc`, `0x234`, `0x2b8`). The words appear nowhere in either ROM, so they
  come from this decryption, not from a copy.
- **Not modeled:** anything else IPL3 leaves outside low RDRAM and SP
  memory. Stage 2's other stores to the `0x300` globals stay with
  `IplBootGlobals`.
- **Evidence:** the diagnostic A/B restored graphics on three targets and
  retained ten protected passes. This panel does not establish corpus parity.

## 15. Direct cartridge write readback and expiry

- **Decision.** A direct CPU store in PI Domain 1 Address 2 posts the first
  bus word. Further stores leave it and its deadline alone. The next direct
  cart read at any offset returns that word once. Reading, resetting PI or
  reaching the deadline clears `PI_STATUS_IO_BUSY`. DMA busy is independent.
  `DeviceFabric::post_cart_write` uses one direct word transfer at the
  current Domain 1 timing as the expiry interval (194 CPU cycles at the
  retail settings in `device/access_cost.rs`), and deterministic boot capture
  (`crates/fn64-discover-core/src/boot_capture.rs`) mirrors the same latch and
  interval on its retired-instruction clock. Rust block runners sample the bus at
  the checkpoint clock plus instructions already retired in the slice and
  stalls already recorded. The store starts the interval at that offset.
  Direct reads, further stores and PI status polls check expiry there, even
  inside a slice. A checkpoint advances the clock once and preserves any
  remaining interval. Typed Rust whole functions sample reads before
  yielding for each stall, since they have no block checkpoint. Generated-C
  cart reads also sample before yielding for their own bus stall. Other
  generated-C device reads keep their old order.
- **Evidence.** MIT n64-systemtest
  [cart memory write tests](https://github.com/lemmy-64/n64-systemtest/blob/196f5421173220eb2f63a7a99c64795dc0ea0698/src/tests/cart_memory/write.rs)
  exercise first-store priority, cross-address readback, IO busy and decay.
  The decay test observes retention after 10 three-instruction iterations
  and loss after 110. It does not establish a fixed cycle count. The
  existing PI domain timing model supplies a duration between those bounds.
  At 600 VI interrupts a9a3ad10d266 and b8b0db1259ca each issued over two
  million discarded stores while traversing cartridge space.
- **Limits.** Immediate discard loses the first read. Holding the value
  indefinitely fails the long-delay case. The model covers the word
  presented by the CPU MMIO hook. Where a byte or halfword access lands is
  settled (n64brew [Memory map](https://n64brew.dev/wiki/Memory_map), "Physical
  Memory Map accesses"; n64-systemtest `cart: Read16`): the PI starts at the
  CPU's halfword, and the CPU picks its lane as if the word were aligned. An
  `LH` from the last halfword of the ROM therefore gets the halfword after the
  ROM. fn64 returns the open-bus value of the address the access started at
  (`read_raw_mmio_word_inner` in `crates/fn64-abi/src/pi/timing.rs`); no source
  covers that halfword. This entry does not settle the absent devkit window, accesses racing DMA or the latency of individual
  stores. Branch and delay slot share a retirement instant. Pipeline and
  fetch stalls charged only at turn exit are visible on subsequent turns.
  Neither function lane counts instructions between charged accesses.
  A hardware sweep of read delays and IO busy at several Domain 1 settings,
  with and without concurrent DMA, would settle these boundaries.

## 16. Cycle-0 `COMBINED` in two-cycle mode & untextured two-cycle `LOD_FRACTION`

- **Decision.**
  1. `CombinerProgramSlice::resolves_the_combined_selector` in
     `crates/fn64-render-wgpu/src/targets/fragment/shading.rs` admits
     `COMBINED` and `COMBINED_ALPHA` in cycle 0 of two-cycle mode. Both CPU
     evaluators (`crates/fn64-render-wgpu/src/combiner.rs`) and the GPU WGSL
     shader (`crates/fn64-render-wgpu/src/shaders/color_combiner.wgsl`)
     zero-initialize the combiner accumulator (`[0.0; 4]`) before cycle 0
     with no carry wrap, matching one-cycle `COMBINED` and MIT RT64
     `src/shared/rt64_color_combiner.h:611-634`.
  2. For an untextured two-cycle triangle whose combiner reads `LOD_FRACTION`,
     `LodStage::select_untextured` in
     `crates/fn64-render-wgpu/src/targets/raw_triangle/lod.rs` evaluates
     `compute_lod` over zero S/T/W coordinates and zero derivatives (the same
     zero-plane rule Entry 2 uses for untextured `TEXEL0`). One-cycle
     `LOD_FRACTION` without `tex_lod_en` remains refused by name.
- **Alternatives.**
  - Carry the previous pixel's cycle-1 combiner output into cycle 0 (a
    cross-pixel pipeline hazard on real hardware that breaks parallel pixel
    evaluation and has no documented reset value on the first pixel of a
    span).
  - Refuse both draws (the previous behavior, which aborted Stage D raw-DPC
    task batches).
- **Sources.** MIT RT64 (`rt64_color_combiner.h:470-471,517-518,611-634`)
  unconditionally reads the zero-initialized `combinerColor` in cycle 0.
  MIT paraLLEl-RDP (`rdp_renderer.cpp` `deduce_static_texture_state`) runs
  the LOD stage in two-cycle mode whenever `LOD_FRACTION` is read; neither
  public SGI docs nor n64brew settle the hardware value of `LOD_FRACTION` on
  an untextured triangle command lacking S/T/W coefficients.
- **Settle.** Raw-DPC silicon vectors drawing (a) a two-cycle triangle whose
  cycle 0 outputs `COMBINED` after a colored triangle, checking whether pixel
  0 and pixel `x > 0` read zero or the prior pixel's cycle-1 output, and
  (b) an untextured two-cycle triangle blending `PRIMITIVE` and `ENVIRONMENT`
  by `LOD_FRACTION` under `max_level = 0` and `max_level = 2`.

## 17. Boot-entry CP0 PageMask

- **Decision.** At the IPL3-to-header-entry handoff, fn64 models CP0 `PageMask`
  (`$5`) as `0` (4 KiB pages): `RecompContext::new()`
  (`crates/fn64-cpu-runtime/src/runtime/mod.rs`), `derive_cic_boot_context`
  (`crates/fn64-session/src/context.rs`), and `BootPrefixEvaluator::new`
  (`crates/fn64-discover-core/src/banks/boot_tlb_alias/mod.rs`) all initialize
  `cop0_page_mask` to `0`. `BootTlbAlias` still requires every TLB entry —
  both parked KSEG0/KSEG1 invalid entries and active entries — to hold a
  concrete supported VR4300 `PageMask` with zero reserved bits, and passes that
  exact recorded `PageMask` to `RecompContext::translate_instruction_address_diagnostic_v1`
  without substituting `0` for any unknown or unsupported mask.
- **Evidence.** The NEC VR4300 User's Manual (§5.3.4, Cold Reset) leaves CP0
  `PageMask` undefined after Cold Reset, PIF IPL1 (`0xbfc0_0000`) writes only
  CP0 `Status` (`$12`) and `Config` (`$16`), and measured retail IPL3 images
  (`0x40..0x1000`) write only `Cause` (`$13`), `Count` (`$9`), `Compare`
  (`$11`), `TagLo` (`$28`), and `TagHi` (`$29`). Standard libultra
  `osUnmapTLBAll` boot stubs park TLB slots `0..=30` (`EntryHi = 0x8000_0000`,
  `EntryLo0 = EntryLo1 = 0`, `tlbwi`) before the first `mtc0 *, PageMask` inside
  `osMapTLB`, relying on the boot handoff's `PageMask` value.
- **Alternatives and capture.** Leaving `cop0_page_mask` symbolic (`Unknown`)
  at boot entry causes every `osUnmapTLBAll`-first ROM to fail closed when
  parked slots are validated against `RecompContext`'s strict 32-slot
  `PageMask` check; skipping `PageMask` validation on parked slots would hide
  explicit unsupported or unknown `PageMask` writes that trap at runtime.
  Settle with a real-N64 hardware capture executing `mfc0 $5` (`PageMask`)
  immediately at cartridge entry across cold and warm resets to verify whether
  console power-on leaves `PageMask` at `0` or a non-canonical bit pattern.

## 18. SI/PIF Joybus DMA latency approximations

- **Decision.** `DeviceFabric` computes hardware SI DMA latency deterministically
  from `(SiDmaKind, pif_ram, PifDmaLatch)` in
  `crates/fn64-runtime/src/device/si_timing.rs`:
  - `WR64B` (`DramToPif`) and unconfigured `RD64B` (`PifToDram` with neither
    a configured Joybus frame nor a CIC challenge) charge `64 us` (`6,000`
    VR4300 master cycles = `4,000` RCP cycles at 62.5 MHz) for the 64-byte
    SI-to-PIF serial bus transfer.
  - A PIF-executing Joybus read (`RD64B`, `ControllerQuery`, `ControllerRead`)
    adds `100 us` PIF-NUS MCU frame-dispatch overhead plus per-channel Joybus
    wire time walked across the 5 hardware channels (`0..=4`) in
    `pif_ram[..63]` (`32 us/byte` + `3 us` console stop + `4 us` device stop +
    `7 us` turnaround/gap = `174 us` for a `tx=1, rx=4` pad read; `1,000 us`
    for `0xFD` or `0x40` channel reset; `0 us` for `0x80`-skipped channels).
  - A CIC-NUS-6105 challenge (`pif_ram[63] & 0x02 != 0`) on `RD64B` adds
    `240 us` (`304 us` total).
  - `DeviceFabric::set_si_latency` preserves an explicit fixed-cycle override
    for deterministic unit and shared-deadline tests; `DeviceEvidenceSnapshot`
    binds hardware mode as `Cycles::ZERO` vs nonzero override cycles.
- **Evidence.** Public `n64brew.dev` (`Serial_Interface`, `PIF-NUS`,
  `Joybus_Protocol`) documents deferred `RD64B` execution, the 5-channel PIF
  frame layout, `0x80` skip / `0x40` reset flags, `4 us/bit` wire timing, stop
  bits, and `1 ms` channel resets; ISC `ares` (`n64/si`, `n64/pif/hle.cpp`)
  provides the `~4,000`-RCP-cycle (`64 us`) 64-byte SI DMA baseline;
  `docs/timing-invariants.toml` records the `[150.0, 3000.0] us` steady-state
  `si.read_latency` envelope. Three terms are not fixed by a public silicon
  formula and stay explicit approximations:
  1. `100 us` PIF-NUS MCU frame-dispatch overhead (giving a `164 us` floor for
     an empty configured Joybus frame vs ~200–240 us hardware empty-poll
     observations).
  2. `240 us` CIC-NUS-6105 15-byte challenge-response exchange.
  3. **Absent-port RX wire time:** `DeviceFabric` stays self-contained and does
     not query `Executor::pif()` port presence, so an absent controller port in
     a Joybus frame charges full `rx_size` wire time (`174 us` for `0x01`)
     rather than a `~100 us` no-response timeout (making a 4-port `0x01` read
     `860 us`, within the ~620–900 us real-hardware 1-to-4-pad range).
- **Alternatives and capture.** Mirroring `PifModel` port presence into
  `DeviceFabric` would distinguish present vs absent timeouts (~74 us per
  absent port) at the cost of a `DeviceEvidenceSnapshot` wire bump and
  duplicated port state. Settle exact per-frame PIF MCU dispatch, CIC-6105
  challenge duration, and absent-port timeout cycles by measuring CP0 `Count`
  deltas from `SI_PIF_ADDR_RD64B_REG` write to `SI_STATUS` idle on real N64
  hardware across empty, 1-port, 4-port (present and absent), accessory,
  `0xFD`/`0x40` reset, and CIC-6105 frames.

## 19. Receive bytes after a no-response handshake

- **Decision.** A status query (`0x00` or `0xFF`) to an empty controller port
  sets bit 7 of that channel's RX length and leaves its receive bytes as the
  guest wrote them (`execute_pif_commands` in `crates/fn64-abi/src/si/mod.rs`),
  as pad, accessory and EEPROM commands to a missing device already do. Both
  flag bits are cleared before each run, so a repeat read of the same frame
  follows a port that was attached or removed in between. Boot capture runs
  the same walk.
- **Evidence.** n64brew `PIF-NUS` ("RX byte: special flags", revision 5759)
  documents that the PIF firmware resets the top two RX bits at the start of
  execution and sets `0x80` when no device is connected. It does not say what
  the receive bytes hold. ISC `ares` (`n64/pif/hle.cpp`, `PIF::joyRun`, at
  `0d1152de1c65`) writes them only after a valid response.
- **Alternatives.** The PIF could clear or overwrite them. fn64 used to write
  `00 00 80` with bit 7 clear, which told a raw reader that a device had
  answered.
- **Affected ROMs.** Any ROM that runs its own Joybus code and reads the
  receive bytes of an empty port, or bit 7 of its RX length. The inputs
  surveyed for #941 are not listed here.
- **Capture.** On hardware, fill each channel's receive bytes with a distinct
  value, run `0x00` and `0xFF` with one pad attached, and dump PIF RAM.

## 20. PIF error flag for unknown commands and unexpected lengths

- **Decision.** In `crates/fn64-abi/src/si/mod.rs`, a Joybus handshake whose
  command or `(TX, RX)` lengths the connected device does not model sets RX flag
  `0x40`, leaves the receive bytes and device state unchanged, records
  `abi.si.pif-command-XX` as a returned error, and continues with the next
  channel. The same handshake with no device connected sets `0x80`. A handshake
  that does not fit in `pif_ram[..63]` ends the walk with no flag.
- **Evidence.** Public `n64brew.dev` `PIF-NUS` ("RX byte: special flags") gives
  `0x80` as no device and `0x40` as a timeout, including an RX length longer
  than the reply and a command the device does not understand. Its "Joybus
  frame" section says an incomplete handshake is ignored and aborts parsing;
  ISC `ares` (`n64/pif/hle.cpp`, `joyParse`) also drops it unflagged.
- **Alternatives and capture.** The sources disagree or stop short on three
  points:
  1. `ares` `joyRun` sets `0x80`, not `0x40`, when a connected device rejects a
     command.
  2. `ares` accepts some unexpected lengths. A controller read or status with a
     short RX returns a truncated reply without a flag, extra TX bytes are
     ignored, and a controller read with RX above 4 returns data plus `0x40`.
     fn64 flags all of these and returns no data, so a malformed read never
     consumes authoritative input.
  3. Neither source states whether RX length 0 can time out. fn64 flags it.

  Settle by capturing PIF RAM on real N64 hardware for an unknown command,
  RX lengths 0, 1, 3, 5 and TX length 2 on a controller and an EEPROM.

## 21. VI horizontal guard bands

- **Decision.** `visible_columns` in `crates/fn64-render-wgpu/src/vi_scanout.rs`
  shows a display the active line without its first eight and last seven dots.
  The active line starts at dot 108, or 128 when `V_SYNC` exceeds 550. A window
  that starts before or ends after the 640 active dots loses only the dots
  outside. A window with no active dot keeps all its columns, because no
  display mode programs one.
- **Evidence.** paraLLEl-RDP (MIT) `video_interface.cpp`, `analyze_line`,
  gives the 8 and 7, both offsets and the `V_SYNC` test. It waives the band on
  a clamped side and comments that this "doesn't really make sense".
- **Alternatives.** Keep the bands on a clamped side, or blank nothing.
- **Affected ROMs.** Any title that leaves stray pixels in its last source
  column. Raw frame hashes are unaffected.
- **Capture.** Record composite or RGB output of a solid white framebuffer for
  `H_START` windows 108-748, 98-748 and 108-758, and count the lit dots.

## 22. Swapping a controller accessory during play

- **Decision.** `crates/fn64-abi/src/si/accessory_swap.rs` picks three
  durations in emulated time. A Controller Pak comes out after half a second
  without a write; the swap is refused after three seconds without that. The
  slot then stays empty for one second. `PifModel` in
  `crates/fn64-runtime/src/si.rs` reports the swap as status `0x02` while the
  slot is empty and `0x03` for one identify command after the insertion. Until
  that command, accessory reads return zeros, reads and writes return the
  inverted data CRC, and the motor does not run. A `osPfs*` call or
  `osMotorInit` counts as identifying the accessory.
- **Evidence.** ISC `ares` (`n64/controller/gamepad/gamepad.cpp`, at
  `433d07fbdb90`) reports those status values, clears the change on the info
  command and refuses accessory traffic until then. Unlicense libdragon
  (`include/joybus.h`, `JOYBUS_IDENTIFY_STATUS_ACCESSORY_*`) names the same
  values. The libultra programming manual, section 26.1.7, tells games to look
  for the pulled flag, then the inserted flag, and to initialize the device
  again. Its section 26.3.2.3 says every PFS function reads the pak's serial
  number, which an unidentified pak would not answer. No source times a swap.
- **Alternatives.** Any other durations. `ares` also reports `0x02` for a slot
  that was always empty and `0x03` after power-on. fn64 keeps `0x00` and `0x01`
  there, because nothing in a swap needs them to change and every existing
  corpus run was made with them. `osPfs*` calls could leave the change unread.
- **Affected ROMs.** None without a swap, which only a host can start. With
  one, any ROM that checks its accessory less than once a second and ignores
  the pulled flag.
- **Capture.** On hardware, log the status byte of `0x00` and `0xFF` every
  field from power-on through a removal and a reinsertion, with accessory reads
  between the insertion and the first identify command.

## 23. Integer division by zero

- **Decision.** `div_s32` and `div_u32` (`crates/fn64-cpu-runtime/src/runtime/mod.rs`)
  and `div_s64` and `div_u64` (`runtime/fpu_ops.rs`) follow n64-systemtest. With a
  zero divisor `DIV` and `DDIV` leave `LO = -1` for a dividend of zero or more
  and `LO = 1` for a negative one. `DIVU` and `DDIVU` leave `LO = -1`. `HI` is
  the dividend. `DIV` and `DIVU` sign-extend both results. The interpreter and
  native code call these four functions, and nothing folds a division earlier.
- **Conflict.** The two allowed sources that name the VR4300 disagree on `DIV`.
  - The NEC *VR4300 User's Manual* (1995, appendix D.1, pages D-3 and D-4;
    U10504EJ7V0UM00, section B.1.6, page 631) says the MIPS ISA leaves the
    result undefined. It then says this part returns `LO = 0x7FFFFFFF` for a
    dividend of zero or more and `0x80000001` for a negative one, and that the
    VR4000 and VR4400 return `0xFFFFFFFF` and `1`. The instruction pages say
    only "undefined". The table names no instruction and gives 32-bit values.
  - MIT [n64-systemtest](https://github.com/lemmy-64/n64-systemtest/blob/196f5421173220eb2f63a7a99c64795dc0ea0698/src/tests/arithmetic/div.rs)
    expects the values above for all four instructions, and so does its
    successor nemu64-test. Neither says which console produced them.
- **Why the test suite.** ISC `ares` (`n64/cpu/interpreter-ipu.cpp`, at
  `99a40a48`) agrees with it. fn64 already used its values for `DIVU`, `DDIV`
  and `DDIVU`, so only `DIV` followed the manual. `b8b0db1259ca` adds `0x78` to
  a `DIV` quotient with the trapping `ADDI`. The manual's value overflows there
  and kills the game's thread. This is weak evidence, because nothing shows
  that the divisor is zero at that point on a console.
- **Alternatives.** The manual's values, for `DIV` alone or for all four.
- **Affected ROMs.** `b8b0db1259ca`. Any other ROM that divides by zero without
  the compiler's `BREAK 7` guard and uses the quotient.
- **Capture.** On a console, run the four instructions with a zero divisor and
  dividends 0, 1, -1 and the two extremes, and store all 64 bits of `LO` and
  `HI`. Running n64-systemtest's `DIV` test on a console answers the same.

## 24. A cut RDP command and a new START or bus

- **Decision.** Two choices in `crates/fn64-runtime/src/device/fabric_ops.rs`,
  for a command whose first bytes are fetched and whose rest is not:
  1. A CPU START drops it at once when no END has exposed the rest. CURRENT
     moves to END in the START write, and the busy bits clear.
  2. When an END has exposed the rest under FREEZE, CLR_FREEZE fetches it from
     the bus that END was accepted on. An XBUS change since then, even in the
     same STATUS write, applies to the next END.

  A whole list latched under FREEZE has no fetched bytes. fn64 still picks its
  bus when CLR_FREEZE releases it.
- **Sources.** n64brew "Reality Display Processor/Interface" (revision 5765)
  says CURRENT refers to the running or last finished transfer and equals END
  once that finishes. It says STATUS bit 0 selects the source, and that FREEZE
  pauses a transfer. It does not say what happens to a cut command, or when
  the bus bit is sampled.
- **Alternatives.** CURRENT could move only when the new END starts its
  transfer. The bus bit could be read at each fetch, so the rest of the command
  would come from the new bus. It could also be sampled at END for every list,
  which would change the whole-list case.
- **Affected ROMs.** None known. The list that showed the #1026 stall stays in
  RDRAM, and its START comes from the RSP. The corpus was not searched for a
  bus change under FREEZE.
- **Capture.** On hardware, expose half a command and read CURRENT and STATUS
  before a START, after it and after CLR_FREEZE. Then latch the rest under
  FREEZE and change XBUS in the write that clears it, with a different fill
  color at the same offset in RDRAM and DMEM. Repeat with a whole latched list.

## 25. Reserved COP0 encodings that do nothing

- **Decision.** A COP0 word with the CO bit set and a function code other than
  TLBR, TLBWI, TLBWR, TLBP and ERET needs COP0 access and then does nothing.
  Code 0x10, the R3000's `RFE`, raises Reserved Instruction. The decoder
  (`crates/fn64-cpu-runtime/src/decoder/dispatch.rs`) ignores bits 6 to 24, as
  it does for the five real functions. CFC0 (rs 2) and CTC0 (rs 6) need COP0
  access and do nothing either: CFC0 leaves its register alone. The other rs
  values below 0x10 that name no move or branch raise Reserved Instruction.
- **Sources.** MIT nemu64-test 3.0.0
  ([reserved.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/exception_instructions/reserved.rs))
  expects this for all 59 codes and calls it VR4300 behaviour. It expects no
  exception from CFC0 and CTC0 either (`COP0RecognisedSubOpcodesDoNotTrap`). ISC
  `ares` (`n64/cpu/decoder.cpp`, read 2026-12-24) does the same for both. The
  *VR4300 User's Manual* (Figure 16-1, pp. 544 and 545) marks the CO=1 codes as
  invalid without a Reserved Instruction exception, and 0x10 as raising one. Its
  row of rs values marks the reserved ones, but not CF and CT. Yet CFCz is "not
  valid for CP0" (p. 406), and nothing says what it then does.
- **Alternatives.** Raise Reserved Instruction for every code, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. nemu64-test uses
  codes 0x20 and 0x2C at start-up to look for an emulator.
- **Capture.** Run those tests on a console. Nothing here has measured bits 6 to
  24, which the first test always leaves zero, nor a CFC0 or CTC0 with a register
  in it.

## 26. State an ELF program finds at its entry point

- **Decision.** When a ROM's IPL3 is unknown and the ROM holds an ELF
  executable, fn64 loads the ELF itself (`crates/fn64-session/src/elf_boot.rs`)
  and never runs the IPL3. The program finds:
  1. Every loadable segment expanded or copied to RDRAM, and zeros in the rest of RDRAM.
     The words a retail IPL3 leaves at `0x8000_0300` are zero too.
  2. SP DMEM zero except the 16 boot-flag bytes: 8 MiB, a fixed entropy word,
     cartridge, television type, cold reset, retail console and the ELF's place
     in the ROM. SP IMEM is zero.
  3. `$sp` at the top of RDRAM less 16 bytes, and zero in every other register.
     COP0 is as for other boots, with Count 0.
- **Sources.** libdragon's open IPL3 (Unlicense,
  [`boot/`](https://github.com/DragonMinded/libdragon/tree/12b2a0780bdf57899001c7fa2297dae6c5069f0e/boot))
  sets the segments, the clearing, the flags and `$sp`. It leaves the other registers to chance and fills the
  entropy word from hardware noise. fn64 uses one fixed word so that two runs
  match.
- **Compression.** The Unlicense [IPL3 ELF format](https://github.com/DragonMinded/libdragon/blob/e356bf3f56f7afbf7e5246329562f145965cfdfc/boot/README.md#elf-compression),
  [ELF compressor](https://github.com/DragonMinded/libdragon/blob/e356bf3f56f7afbf7e5246329562f145965cfdfc/tools/n64elfcompress/n64elfcompress.c)
  and [level selection](https://github.com/DragonMinded/libdragon/blob/e356bf3f56f7afbf7e5246329562f145965cfdfc/tools/common/assetcomp.c)
  define level 1. After a nonempty `PT_N64_DECOMP`, fn64 reads each
  `PT_LOAD` flagged `0x1000` as a raw [LZ4 block](https://github.com/lz4/lz4/blob/v1.10.0/doc/lz4_Block_format.md)
  of exactly `p_filesz` bytes. The compressed input would stage at `p_vaddr`.
  Decoded bytes start at `p_paddr` and must fit `p_memsz`, which includes
  optional BSS. Only initialized bytes can hold the entry. The bootstrap
  receipt binds the original cartridge range to the decoded RDRAM range
  and its digest. PI still reads the original cartridge. The session caps
  the ROM at 128 MiB and budgets 8 MiB across loadable images.
- **Alternatives.** Run the real IPL3. That needs RDRAM calibration, the PIF
  handshake and execution of the supplied decompressor. The format carries
  no codec identifier. fn64 only accepts level-1 block syntax and never
  calls the supplied code. Other codecs and custom loaders are unsupported.
- **Affected ROMs.** Homebrew with an unknown IPL3 and an embedded ELF.
- **Limits.** A test that checks boot state (nemu64-test's start-up tests)
  checks this loader, not the hardware model.
- **Capture.** Dump SP memory, the registers and low RDRAM at an ELF entry
  point on a console.

## 27. COP0 moves the manual leaves open

- **Decision** (`crates/fn64-cpu-runtime/src/runtime/cop0.rs`, for both lanes).
  1. MTC0 moves the whole 64-bit GPR, as DMTC0 does. So MTC0 also sets the
     upper half of Context, EntryHi, EPC, XContext and ErrorEPC.
  2. DMFC0 from a 32-bit register zero-extends it. DMTC0 to one writes the low
     word.
  3. Registers 7, 21 to 25 and 31 all read the last 64-bit value that MTC0 or
     DMTC0 moved to any COP0 register, even to a read-only one.
  4. TagLo keeps all 32 bits, and PErr keeps its low eight.
  5. Bits of a read-only field ignore a write.
- **Sources.** The *VR4300 User's Manual* (U10504EJ7V0UM00) gives the fields of
  each register (5.4 and 6.3). It calls DMFC0 and DMTC0 of a 32-bit register
  undefined (pp. 419 and 420) and registers 7, 21 to 25 and 31 reserved. Its
  drawing of TagLo has zero fields. MIT nemu64-test 3.0.0
  ([cop0/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/mod.rs))
  expects all of the above. ISC `ares` (`n64/cpu/interpreter-scc.cpp`, read
  2026-12-24) also moves the whole GPR and has the latch.
- **Alternatives.** MTC0 could sign-extend the low word, as the R4000 does.
  An unassigned register could read zero or stop fn64, as it did before.
- **Affected ROMs.** None known; the corpus was not searched. Compiled 32-bit
  code keeps its GPRs sign-extended, so choice 1 changes nothing there.
- **Not modelled.** A move takes effect at once, without the CP0 hazards of the
  manual's chapter 19.
- **Capture.** Run the suite's COP0 tests on a console.

## 28. What TLBWI and TLBWR store

- **Decision** (`RecompContext::staged_tlb_entry` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). An entry differs from the four
  staged registers, and TLBR reads the entry back:
  1. The twelve PageMask bits are six pairs. Both bits of a pair take the value
     of the upper one.
  2. The entry has one Global bit, the AND of the two in EntryLo0 and EntryLo1.
     TLBR puts it in both.
  3. The VPN2 bits under the mask are zero.
  4. EntryLo loses bits 26 to 29, which the PFN of this processor does not have.
- **Sources.** The *VR4300 User's Manual* (5.4.3) gives an entry a single G bit
  and calls the TLB undefined for a mask that is not one of its seven. MIT
  nemu64-test 3.0.0
  ([tlb/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/tlb/mod.rs))
  expects all four. ISC `ares` (`n64/cpu/tlb.cpp`, read 2026-12-24) stores the
  same.
- **Alternatives.** Keep the raw registers, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. A translation
  through a legal entry is the same either way.
- **Not modelled.** A translation while any entry holds a mask with a gap still
  stops fn64.
- **Capture.** Run the suite's TLB tests on a console.

## 29. Work-based RDP cost

- **Decision.** `RdpWorkModel::WORK_V3` (`crates/fn64-render/src/rdp_work_estimate.rs`)
  prices RDP work in RDP clocks. The default policy
  `fn64.rdp-retirement.work.v3` charges it. `FN64_RDP_RETIREMENT_POLICY`
  selects an older one for comparison: `RdpCostModel::COMPATIBILITY_V2` charges
  5,000 clocks for each triangle and is a policy too. `FN64_RDP_COST_SHADOW`
  records the work cost beside the live charge.
- **Scope.** The cost sets the DP completion of an RSP graphics task whose
  commands go to the render worker, between one cycle past the RSP's own time
  and one video field. A task over one field is still cut to one. A later
  graphics task still pulls the completion in. A list the CPU starts, and a
  task drawn during its dispatch, complete as before. Both only move the
  drawing state that sizes later tasks. After a session starts, a primitive
  drawn before the game sets its modes and scissor costs its command words.
- **Documented.** Pro64 Programming Manual chapter 12, Overview, Table 1, gives
  peak rates: 1 or 2 clocks for a one- or two-cycle pixel, 4 pixels a clock in
  copy cycle and 64 bits a clock in fill cycle. "Span Buffer Coherency" in the
  same chapter gives 30 to 40 idle clocks for a primitive in 1PRIMITIVE mode.
- **Assumed.** No allowed source gives these. The range is the sweep to try
  when a game's rate depends on one of them.

  | Work | RDP clocks | Range |
  |---|---|---|
  | Z compare, Z update or color image read, each, per pixel | 1/2 | 0 to 1 |
  | Forced blending without an image read, per pixel | 0 | 0 to 1/2 |
  | Row with at least one pixel | 8 | 0 to 40 |
  | Triangle | 16 | 0 to 64 |
  | 1PRIMITIVE, after a primitive that drew | 35 | 30 to 40 |
  | 64-bit command word | 1 | 0 to 2 |
  | Texture load | 8 | 0 to 32 |
  | Texture source bytes in one clock | 4 | 2 to 8 |
  | Pipe, tile or load sync | 8 | 0 to 40 |
  | Full sync | 32 | 0 to 64 |

  Copy and fill clocks round up on each row, and load clocks on each load. The
  total converts once to CPU cycles at 3:2 and rounds up. A pixel counts even
  if a depth, alpha or coverage test then rejects it. A triangle row is as wide
  as its edges are apart at the middle of the height that the scissor leaves.
- **Alternatives.** The flat triangle charge. Costs fitted to games, which a
  new game can break. Counting only the pixels that pass their tests, which
  needs the renderer's answer and ties guest time to it.
- **Affected ROMs.** Any whose graphics tasks go to the render worker.
  `fc561fce4430` waits for the RDP before each picture. In its two recordings
  it goes from 20 and 15 to 17 new pictures a second to 30 in both. The
  per-triangle charge met the one-field limit in 1,555 of 5,680 and 2,612 of
  6,593 tasks. The work cost meets it once in each. `f2d67829d050` draws only
  rectangles and is charged 56% more, and every field of its 10,800 keeps its
  picture. `b8b0db1259ca` goes from 4,019 to 4,086 new pictures in 10,800
  fields. Whether a console gives `fc561fce4430` 30 is not known.
- **Capture.** `docs/RDP-SILICON-VECTORS.md` describes the method. Vary one
  thing at a time: pixels per cycle type, rows at a fixed area, Z and image
  read on their own, loads by size, and each sync. Time every list from its
  start to its DP interrupt, both CPU-started and RSP-fed.

## 30. Cause.CE after an exception without a coprocessor

- **Decision** (`CpuFault::enter_exception` and `enter_pending_interrupt` in
  `crates/fn64-cpu-runtime/src/execution/mod.rs`). Every exception writes CE:
  the unit of a Coprocessor Unusable exception, and zero for all others,
  interrupts too.
- **Sources.** The *VR4300 User's Manual* (6.3.6, p. 171) calls CE undefined
  unless Coprocessor Unusable occurred. MIT nemu64-test 3.0.0
  ([cop0.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/cop0.rs),
  `preset_cause_to_copindex2`) sets CE to 2 before most of its exception tests
  and expects zero after. ISC `ares` (`n64/cpu/exceptions.cpp`, read 2026-12-24)
  writes zero.
- **Alternatives.** Keep the old number, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. A handler reads CE
  only after Coprocessor Unusable.
- **Not modelled.** The suite finds that after a floating-point exception CE names
  the coprocessor of the instruction behind the faulting one. fn64 gives zero.
  A reserved COP2 instruction has 2 (entry 38).
- **Capture.** Run the suite's exception tests on a console.

## 31. Compare written behind Count, or equal to it

- **Decision** (`write_cop0_64_interior` in
  `crates/fn64-cpu-runtime/src/runtime/cop0.rs`,
  `Executor::write_cp0_compare_within_checkpoint` in
  `crates/fn64-runtime/src/executor/mod.rs`; the issue clock defers the write to
  the end of its slice instead). Only a step of Count onto Compare
  behind the MTC0 sets IP7. A Compare that Count has passed, or is at, waits
  for Count to wrap.
- **Sources.** The *VR4300 User's Manual* (6.3.4, p. 165) sets IP7 when Count
  equals Compare and clears it on a Compare write. It does not say what a write
  of the present Count does. MIT nemu64-test 3.0.0
  ([compare.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/compare.rs),
  "Compare (past)") expects no interrupt from a Compare in the past before the
  overflow. ISC `ares` (`n64/cpu/cpu.cpp`, `stepCount`, read 2026-12-24) has no
  match on a write of the present Count.
- **Alternatives.** Match at once when Compare is between the Count at the start
  of the slice and the Count at the write, as fn64 did. That is an artefact of
  charging a slice after it has run.
- **Reads (#1295).** On the block clock, Cause and Count include earlier
  turns, the retired prefix and booked stalls. An increment onto Compare
  sets IP7 even when masked, until another Compare write. A Count write
  closes the slice so a match through its completion survives the reset.
  The executor alone admits interrupts. Sources are UM 6.3.3–4 and MIT
  [Compare (signalling)](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/cop0/compare.rs#L15-L69).
- **Affected ROMs.** Guests polling Cause across a match within a slice.
- **Not modelled.** The base tests do not establish pipeline hazard timing.
  The boot capture tool still matches at once for any Compare behind Count.
- **Capture.** Write Compare from a Count read, with offsets from -4 to 4, and
  poll Cause for a few hundred instructions.

## 32. Interlaced VI placement on a progressive display

- **Decision.** The window in `fn64-shell/src/present/field.rs` pairs opposite
  fields whose vertical starts differ by two half-lines. In the observed modes
  the later start goes with a picture that starts one source row farther down.
  Account for that row at the selected density and Y step. Clamp the exposed
  top edge of both fields to the first shared row. When the displacement is
  half a native sample, weave the original fields in start order.
- **Evidence.** The public VI register definitions in `fn64-render`
  (`ViActiveWindow`, `ViScaleAxis`, US 6,166,748 figures 35M and 35N) give
  the units. Recorded fields with starts 35 and 37 show a one-row shift at
  unit step and a half-row shift at double step. They establish the relative
  alignment, but leave the analogue edge and motion treatment open.
- **Alternatives.** Crop both fields to their common rows, leave an uncovered
  line black, or interpolate high-resolution lines from a single field.
  Weaving keeps vertical detail and can show combing during motion.
- **Affected ROMs.** Observed interlaced scanouts include `0820db5f76a4`,
  `8160abe7d4b9` and `f2c23cf3bbc4`. The last has starts 67 and 69.
- **Capture.** Send a numbered line pattern and a moving vertical edge through
  these modes on a console. Record both fields before deinterlacing, including
  their first and last visible lines, and compare their positions against sync.

## 33. When the CPU sees an event under the exact issue clock

- **Decision (#1087).** Ten choices, each made once in
  `crates/fn64-abi/src/recompiled/runners/stepper.rs` (functions named below)
  or `SteppedWord::issue` in `crates/fn64-cpu-runtime/src/step.rs`. Only the
  experimental issue clock uses them; play stays on the block clock. The one
  exception is the dropped fault of choice 9, which every lane has on both
  clocks since #1150 (`branch_with_missing_slot` in the same file).
  1. An RCP event can be accepted in the cycle it is due, with no delay
     (`decide`).
  2. A word's base cycle is its first cycle in the DC stage. Its stall cycles
     come before that and accept no interrupt (`step`).
  3. An event due in the cycle of a device access comes first (`step`).
  4. An instruction-cache refill is paid by the word that misses, directly
     before that word, and the word keeps the value it had when the refill
     began (`step`, `SteppedWord::fetch`).
  5. Refill, load-use and multicycle stalls add up (`SteppedWord::issue`).
  6. A store reaches its device in its base cycle (`SteppedWord::execute`).
  7. A write to Status, and an ERET, opens interrupts for the next word
     (`step`).
  8. The slot of a branch-likely that is not taken passes without a decision:
     an interrupt due there is taken at the next word, with BD clear (`annul`).
  9. That slot still pays its cache refill, and a fault of its fetch is
     dropped (`PendingSlot::annulled_refill`).
  10. An interrupt due one word before a word that cannot be fetched wins, and
      the fetch fault comes after the handler (`decide`).
- **Evidence.** NEC VR4300 User's Manual (U10504EJ7V0UM00). Section 4.7.1 lets
  an interrupt in only after a run cycle, and Figures 4-15 and 4-16 show it in
  front of a stall and after one. They leave choice 2's mapping onto fn64's
  cycles as an inference. Section 4.7.3 says some stalls overlap, without
  costs. Section 4.9 describes a store buffer without its latency. Table 19-2
  gives one example for a Status write. Section 6.4.18 gives EPC and BD for a
  slot and does not mention an annulled one. No allowed source times the RCP's
  interrupt line or orders an event against an access in the same cycle.
- **Alternatives.** A fixed delay from the RCP; an access before a coincident
  event; the longest stall instead of the sum; a store that leaves the buffer
  later; a Status write that takes effect a few words later; an interrupt at an
  annulled slot that returns to the branch.
- **Affected ROMs.** None yet. Once play uses this clock, any ROM can see an
  interrupt a few cycles earlier or later.
- **Capture.** The hardware test of #1118: start a PI transfer or arm Compare,
  sweep its due cycle over plain words, a load and its use, a multiply, a cold
  line, a device access and the slots of taken and annulled branches, and
  record EPC, Cause and Count in the handler.

## 34. Context, XContext and EntryHi after an address error

- **Decision** (`CpuFault::enter_exception` in
  `crates/fn64-cpu-runtime/src/execution/mod.rs`). An AdEL or AdES writes the
  virtual page number and region of BadVAddr to Context, XContext and EntryHi,
  as a TLB exception does.
- **Sources.** The *VR4300 User's Manual* (6.4.7, p. 186) calls the VPN fields
  of Context and EntryHi undefined after this exception. MIT nemu64-test 3.0.0
  ([address_error_exception/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/address_error_exception/mod.rs),
  [tlb64/exceptions.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/tlb64/exceptions.rs))
  expects the page number in all three. ISC `ares` (`n64/cpu/memory.cpp`,
  `addressException`, read 2026-12-24) uses one function for both kinds.
- **Alternatives.** Keep the old values, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. An address error
  is fatal to most programs.
- **Exception.** A fault in 32-bit User mode drops bits of the address (entry 48).
- **Capture.** Run the suite's address-error tests on a console.

## 35. Doubles in odd registers under FR=0

- **Decision** (`RecompContext::fs_d_bits`, `d_bits` and `set_d_bits` in
  `crates/fn64-cpu-runtime/src/runtime/fpu_ops.rs`). In arithmetic, MOV,
  conversions and compares, `fs` ignores the low bit of its register number.
  `ft` and `fd` name the physical 64-bit register, an odd one included. Singles
  already did so.
- **Sources.** The *VR4300 User's Manual* (7.5.3, p. 227) allows only even
  numbers when FR is 0 and gives no result for an odd one. MIT nemu64-test 3.0.0
  ([full_vs_half_mode.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop1/full_vs_half_mode.rs),
  `HalfMode64BitOperationsWithOddIndex`, `HalfMode64BitConversionsWithOddIndex`)
  expects this result. ISC `ares` (`n64/cpu/interpreter-fpu.cpp`, `fgr_s`,
  `fgr_t`, `fgr_d`, read 2026-12-24) has it too.
- **Alternatives.** Raise an exception, or stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. A compiler does not
  emit such an instruction.
- **Capture.** Run the suite's half-mode tests on a console.

## 36. CTC1 to a register other than FCSR

- **Decision** (`RecompContext::write_fcr` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). CTC1 to FCR0 to FCR30 writes
  nothing and raises nothing.
- **Sources.** The *VR4300 User's Manual* (Table 7-1, p. 211) makes FCR0
  read-only and FCR1 to FCR30 reserved. MIT nemu64-test 3.0.0
  ([cop1/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop1/mod.rs),
  `CFC1CTC1_0`) expects a write to FCR0 to be ignored, and its notes suppose the
  same of the reserved registers. ISC `ares` (`n64/cpu/interpreter-fpu.cpp`,
  `setControlRegisterFPU`, read 2026-12-24) ignores all of them.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched.
- **Not modelled.** CFC1 from FCR1 to FCR30 still stops fn64. The suite's notes
  call what it reads garbage.
- **Capture.** Run the suite's "CFC1 / CTC1" tests on a console.

## 37. Random with a Wired value above 31

- **Decision** (`random_span` and `RecompContext::tlbwr_record` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). Random counts down from 31 to 0,
  goes on at 63, and starts again at 31 behind Wired. TLBWR ignores bit 5 of it.
- **Sources.** The *VR4300 User's Manual* gives Wired and Random six bits, of
  which TLB operations use the low five (5.4.2, p. 147; 5.4.4, p. 150). It does
  not say how Random counts to a bound above its upper one. MIT nemu64-test 3.0.0
  ([cop0/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/mod.rs),
  `RandomDecrement`) expects this order. ISC `ares`
  (`n64/cpu/interpreter-scc.cpp`, read 2026-12-24) reads any value of six bits,
  and its TLBWR drops a write above 31, against the manual.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** Write Wired 40, then TLBWR after 36 instructions, and see whether
  entry 27 changes.

## 38. What COP2 is on the CPU

- **Decision** (`RecompContext::cop2_latch` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`).
  1. All COP2 register numbers, control ones included, name one 64-bit register.
     MTC2, DMTC2 and CTC2 write the whole GPR to it. DMFC2 reads all of it, MFC2
     and CFC2 the low word, sign-extended. It starts at zero.
  2. Every other encoding of the COP2 opcode raises Reserved Instruction and sets
     Cause.CE to 2. With Status.CU2 clear it raises Coprocessor Unusable.
- **Sources.** The *VR4300 User's Manual* describes the COP2 instructions but no
  unit behind them. MIT nemu64-test 3.0.0
  ([cop_unusable/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop_unusable/mod.rs),
  `COP2MFCBehavior`, `test_cop2_instruction_causes_ri`) expects both, though it
  has no value test of CFC2 and CTC2. ISC `ares`
  (`n64/cpu/interpreter-cop2.cpp`, read 2026-12-24) does all of the above.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched.
- **Not modelled.** LWC2, LDC2, SWC2 and SDC2 still stop fn64. ares raises
  Reserved Instruction for them. The suite has a test in which they move data,
  but calls it poorly understood and does not run it by default.
- **Capture.** Run the suite's COP2 tests on a console.

## 39. Doublewords, the PIF ROM and the end of the PI on the CPU's bus

- **Decision** (`Rdram::write_mmio_dword` and `translated_backing_address` in
  `crates/fn64-cpu-runtime/src/runtime/host.rs`, `write_raw_mmio_word_at` in
  `crates/fn64-abi/src/pi/timing.rs`).
  1. An uncached SD to a device writes its upper word and drops the lower one.
     The RDRAM registers take both words, and answer LD, LWL, LWR, LDL and LDR.
  2. A write to the PIF boot ROM does nothing. It does not reach the cartridge's
     write latch either.
  3. PI Domain 1 Address 3 goes on above KSEG1, to physical 0x7FFF_FFFF. With no
     device there, reads give the PI's open bus and writes are dropped.
- **Sources.** MIT nemu64-test 3.0.0 expects 1 of SP memory and the cartridge
  (`spmem: SD`, `cart-writing: Write64, Read32`) and of an RDRAM register's LD
  and LWL (`rdram-regs: Read 0x00`), and 2 (`cart-writing: Write32 (outside of
  ROM), Read32`), all at
  [`747bf57c`](https://github.com/thelemmy/nemu64-test/tree/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests).
  For 3 it has only LL and LW at 0x9000_0000_7FFF_FFF8, which must end; it does
  not look at the value. ISC `ares` (`n64/memory/bus.hpp`, `n64/pi/bus.hpp`,
  `n64/pif/io.cpp`, read 2026-12-24) does all three.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched.
- **Not modelled.** These still stop fn64: an LD from a device, which hangs the
  console in ares; a cached SD to one; LWL, LWR, LDL and LDR of a device; and SWL,
  SWR, SDL and SDR of part of a word. So does an access above 0x7FFF_FFFF.
- **Capture.** SD to SP memory and to an RDRAM register, then LW of both words.

## 40. RSP encodings that the Programmer's Guide leaves out

- **Decision** (`crates/fn64-audio/src/rsp/recomp/decode.rs`, `vzero` in
  `crates/fn64-audio/src/rsp/vu_ops/addsub.rs`).
  1. The vector functions 0x12, 0x16-0x1C, 0x1E, 0x1F, 0x2E, 0x2F and
     0x38-0x3E write the wrapped sum of VS and VT to the accumulator's low
     lanes and zero to VD. They change no flag. Function 0x3F does nothing.
  2. LWU loads as LW does. LWC2 function 0x0A (LWV) does nothing.
  3. CFC2 and CTC2 look at the lower two bits of the register number. Numbers 2
     and 3 both name VCE.
  4. Under primary opcode `0x10` (COP0), every `rs` sub-opcode other than MFC0
     (`0x00`) and MTC0 (`0x04`) -- including DMFC0/CFC0/DMTC0/CTC0/BC0 and all
     CO=1 words (`rs` in `0x10..=0x1F`, `0x4200_0000..=0x43FF_FFFF`) -- decodes
     as a no-op (`Instr::Nop`). MFC0 and MTC0 above register 15 remain unknown.
- **Sources.** MIT nemu64-test 3.0.0 tests 1 to 3, CTC2 to number 3 included
  ([op_vector_arithmetic.rs, op_lwu.rs, op_vector_loads.rs and
  op_cfc2_ctc2.rs](https://github.com/thelemmy/nemu64-test/tree/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rsp)).
  ISC `ares` (`n64/rsp/decoder.cpp`, `interpreter.cpp` `interpreterSCC` /
  `INVALID`, `interpreter-vpu.cpp`, read 2026-12-24 and 2026-12-30) treats
  every non-MFC0/MTC0 COP0 `rs` sub-opcode as a no-op (and aliases `rd & 0xF`
  for `MFC0`/`MTC0`, whereas fn64 conservatively leaves `rd > 15` as
  `Instr::Unknown`). The *RSP Programmer's Guide* calls 1 reserved, defines
  only MFC0/MTC0 under COP0, and gives the RSP no exceptions or traps.
  Unlicense `libdragon` (`include/emux.h` and `src/GL/rsp_gl_pipeline.S`)
  places emulator-only hooks in COP0 CO=1 because hardware executes them as
  no-ops; live RDRAM/IMEM dumps of `2f72edb19ae6` cross-checked with
  `rsp_gl_pipeline.S` show its 44-byte vertex-loader DMA rounding up to
  48 bytes and placing the trailing `0x4200_0CC2` command word in the
  alignment pad slot directly in the instruction path.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** `2f72edb19ae6` (item 4); items 1 to 3 had no corpus hits
  searched when added.
- **Not modelled.** Every other word that the guide leaves out still stops fn64:
  MULT, the 64-bit operations, and MFC0/MTC0 above register 15 (ares ignores
  MULT/64-bit ops and masks MFC0/MTC0 register numbers with `rd & 0xF`). How
  long LWV and reserved COP0 words take is not known; fn64 times them as a
  scalar NOP.
- **Capture.** Run the suite's RSP tests on a console.

## 41. A jump in the delay slot of a jump

- **Decision** (`branch` in `crates/fn64-cpu-runtime/src/step.rs`, for every lane;
  on the block clock through `Interp::jump_chain` in
  `crates/fn64-cpu-runtime/src/semantic/mod.rs`). A jump replaces the address
  behind its delay slot, wherever that slot is. So, for jump A with jump B in its
  slot:
  1. If A is taken, the instruction at A's target is B's delay slot. It runs, and
     control goes on at B's target.
  2. B counts from that instruction, not from its own address: a branch adds its
     offset to A's target, and a link register gets A's target plus 4. A fault in
     that instruction sets Cause.BD, and EPC is B's address.
  3. If A is a branch that is not taken, the instruction behind B is B's delay
     slot as usual. If A is a likely branch, B does not run.
  4. If B is a likely branch that is not taken, the instruction at A's target
     does not run. Control goes on behind it.
  5. ERET in the slot of A goes to EPC, unless 3 keeps it from running.
- **Sources.** The *VR4300 User's Manual* leaves a branch in a delay slot
  undefined (16.3, p. 369). Its descriptions of single jumps already count offset
  and link from the delay slot. MIT nemu64-test 3.0.0 tests 1 to 5
  ([jumps/, exception_instructions/mod.rs and
  tlb/cross_page_exec.rs](https://github.com/thelemmy/nemu64-test/tree/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests)).
  ISC `ares` (`Pipeline` in `n64/cpu/cpu.hpp`, `interpreter-ipu.cpp`, read
  2026-12-24) does the same.
- **Alternatives.** Stop, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. CFG discovery
  (`cfg::validate_delay_slot`) rejects prohibited control transfers in delay
  slots as `BlockTerminator::ProhibitedDelaySlot` across both authoritative and
  candidate descent, because dead-path data often decodes as back-to-back
  branches/jumps (e.g. `f354489d79d6`, `a1d5d816db7f`); live execution via
  `step.rs` / `run_jump_chain` retains the VR4300 chain rules above.
- **Time.** On the exact issue clock each of these instructions is a word of its
  own. An interrupt in a slot returns to the last jump, B, as a fault does, and B
  then runs with the word behind it as its slot. On the block clock the pair
  retires two instructions. What runs past them is charged as one stalled cycle
  each, with the fetch of A's target. That keeps the pair inside the budget that
  every branch has. The sources do not say what it costs.
- **Not modelled.** On the block clock no interrupt comes between the
  instructions of a chain, more than eight jumps in each other's slots stop fn64,
  and a load at A's target does not delay the instruction at B's target. A build
  without the interpreter stops at any chain.
- **Capture.** Run the suite's jump tests on a console, and read Count around one.

## 42. Code at an address that is not a sign-extended 32-bit one

- **Decision** (`translate_instruction_address` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`; the code runs through `step.rs`
  and `run_wide_unit` in `semantic/mod.rs`). JR, JALR and ERET go to all 64 bits
  of the register. Links, EPC and BadVAddr have all 64 bits as well.
  1. With 64-bit addresses on (Status.KX, SX or UX for the mode), a fetch uses
     the same segments as a load.
  2. With 32-bit addresses, a fetch does not check that the address is
     sign-extended. Bits 31:0 pick the segment. In a mapped segment a TLB entry
     has to match the region and VPN2 of the whole address. If none does, the
     fetch raises the ordinary TLB refill. In User mode a fetch, like a load, uses
     the low word alone (entry 48).
- **Sources.** The *VR4300 User's Manual* gives the segments of 1 (5.2) and calls
  such an address invalid in 32-bit mode without saying what a fetch does. MIT
  nemu64-test 3.0.0 runs code in 64-bit segments and, for 2, at a mapped
  0x1_0000_1000 with KX clear
  ([exceptions.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/tlb/exceptions.rs),
  `ExecuteTLBMappedNonCanonical32`). ISC `ares` (`CPU::vaddrAlignedError` in
  `n64/cpu/memory.cpp`, read 2026-12-24) raises an address error for 2 instead.
- **Not sourced.** The suite has only the hit in a mapped segment. That KSEG0 and
  KSEG1 ignore the upper bits too, that a miss is a refill and what it writes to
  BadVAddr follow from the same rule.
- **Alternatives.** Stop, as fn64 did at such a fetch, or go to the low word, as
  it did for JR, JALR and ERET. Loads and stores have entry 48.
- **Affected ROMs.** None known; the corpus was not searched. A jump through a
  zero-extended KSEG0 address goes to the same word as before.
- **Time.** On the exact issue clock each word costs what it does elsewhere. The
  block clock runs one instruction, or a jump and its slot, at a time and charges
  their fetches and stalls, but no load delay across two of them.
- **Not modelled.** Code that runs past the end of KUSEG goes on in KSEG0, as in
  fn64's other lanes. fn64 stops where such code reaches a guest function that the
  host replaces, because host functions answer to 32-bit addresses. The fetch takes its cacheability from the segment,
  not from the TLB entry. A build without the interpreter stops at such a jump,
  and the whole-function lane still goes to the low word.
- **Capture.** Run the suite's TLB tests on a console, then jump to
  0x1_8000_0000 plus a KSEG0 offset, and to an unmapped 0x1_0000_1000, with KX
  clear.

## 43. The implementation number in FCR0

- **Decision** (`RecompContext::read_fcr` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). CFC1 from FCR0 reads 0xA00:
  implementation 0x0A, revision 0.
- **Sources.** They disagree. The *VR4300 User's Manual* (7.2.5, p. 216) prints
  implementation 0x0B, and N64brew ("VR4300", read 2026-12-24) says that every
  VR4300 reports 0x0B, with revision 0 on retail units. MIT nemu64-test 3.0.0
  ([cop1/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop1/mod.rs),
  `CFC1CTC1_0`) reads the register before and after a write and expects 0xA00
  both times. ISC `ares` (`n64/cpu/cpu.hpp`, read 2026-12-24) has 0x0A too. The
  test is the only one of these that executes the instruction, so fn64 follows it.
- **Alternatives.** 0xB00, as fn64 had.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** Run that test on a console.

## 44. What SC and SCD look at

- **Decision** (`RecompContext::ll_bit` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). SC and SCD store if LLbit is
  set, whatever the address and the width of the LL or LLD. They leave LLbit as
  it is, so a second SC stores too. ERET clears it.
- **Sources.** The *VR4300 User's Manual* has LL and LLD set LLbit, ERET clear it
  and SC and SCD test it (3.2.1 and chapter 16; "if LLbit then" is the whole
  condition). It calls the result undefined if the address is not that of the
  LL (p. 487). MIT nemu64-test 3.0.0
  ([ll_sc.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/arithmetic/ll_sc.rs),
  `SCIgnoresLLAddr`) expects an SC to another line to store. ISC `ares`
  (`n64/cpu/interpreter-ipu.cpp`, read 2026-12-24) tests LLbit alone and keeps it.
- **Not sourced.** That a mix of widths stores as well follows from the same rule.
  Neither the manual nor the suite has two SCs behind one LL.
- **Alternatives.** Compare the address and the width, and let the SC clear the
  bit, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. An LL and SC pair
  that matches behaves as before.
- **Not modelled.** The manual lets a cache invalidation clear LLbit (3.2.1), and
  says that an SC fails after a device changed the word (p. 487). fn64 does
  neither. Where the host switches threads itself, no ERET runs, so the LLbit of
  a thread outlives the switch, as before.
- **Capture.** On a console, run LL, two SCs and a read of the flags, then an LL
  with an SCD.

## 45. The upper half of a register after LWR

- **Decision** (`Rdram::merge_wr` in `crates/fn64-cpu-runtime/src/runtime/host.rs`).
  LWR of one, two or three bytes leaves the other bytes of the 64-bit register
  alone, bits 63 to 32 included. LWR of all four bytes sign-extends the word. LWL
  always sign-extends.
- **Sources.** They disagree. The *VR4300 User's Manual* (pp. 464 to 466) says in
  words that the rest of the register is not affected. Its 64-bit pseudocode
  sign-extends every result, and so does its table for 64-bit mode, which gives
  "not affected" for 32-bit mode. MIT nemu64-test 3.0.0
  ([rdram/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rdram/mod.rs)
  and `src/tests/tlb64/mod.rs`) expects the upper half unchanged, with 64-bit
  addresses on. ISC `ares` (`n64/cpu/interpreter-ipu.cpp`, `LWR`, read
  2026-12-24) does that in every mode.
- **Alternatives.** Sign-extend every result, as fn64 did.
- **Affected ROMs.** None known; the corpus was not searched. An LWL and LWR pair
  gives the same register as before, because the LWL has already sign-extended it.
- **Capture.** Run those tests on a console, also with Status.KX clear.

## 46. What a PI DMA leaves in its address registers

- **Decision** (`PiBlocks` and `PiRead` in `crates/fn64-runtime/src/pi_blocks.rs`,
  used by `DeviceFabric` at completion and by synchronous boot capture).
  1. After a device-to-RDRAM transfer `PI_CART_ADDR` is past the last halfword
     fetched and `PI_DRAM_ADDR` is on the next eight-byte boundary. Both change
     when the transfer completes, not block by block.
  2. A transfer the guest resets leaves both at the values it started with.
  3. After an RDRAM-to-device transfer `PI_CART_ADDR` is past the last
     halfword sent and `PI_DRAM_ADDR` is past the last aligned eight-byte
     word read. Each block reads enough words for its length alone. It starts
     sending at the source's offset within a word, so its tail can come from
     a previous transfer in either direction.
  4. For device-to-RDRAM, an odd length that ends one byte before a block
     cut by an RDRAM page keeps its odd length. Only the end of the 128-byte
     buffer rounds it up.
  5. Start the 128-byte buffer at zero, keep it across PI reset and replace
     only the part a block fills. Wrap a misaligned send that reaches the end
     of the buffer back to byte zero.
- **Sources.** The final values in 1 are settled: n64brew
  ([Parallel Interface](https://n64brew.dev/wiki/Parallel_Interface), "Followup
  transfers") and MIT nemu64-test 3.0.0
  ([dma.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cart_memory/dma.rs)).
  The newer MIT
  [RDRAM-to-SRAM measurements](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/cart_memory/dma.rs#L487-L508)
  settle 3 and show stale bytes after an aligned cartridge read. They supersede
  the earlier decision to hold both addresses. The tests prime the whole buffer
  after reset and do not send past its end, leaving those details of 5 open.
  n64brew also says that the registers move during the transfer. For 4
  n64brew and ares agree. A formula in the test rounds up there too, but none of
  its values reaches the case. No source covers 2.
- **Alternatives.** Clear the buffer on reset or shorten the first misaligned
  block. Move the registers per block at the times in entry 60.
- **Affected ROMs.** The newer hardware suite checks both registers and the
  contents of SRAM, including transfers started with a length write alone.
- **Capture.** Read both registers in a loop during a long transfer and after a
  reset halfway through one. Read 61 bytes into an address ending in 0x7c2.
  Prime with distinct bytes and inspect a misaligned 128-byte send and a
  short send after reset.

## 47. LFV into element 1

- **Decision** (`RspMachine::vload` in `crates/fn64-audio/src/rsp/recomp/runtime/mod.rs`).
  LFV fills a whole register image from every fourth byte of its 16-byte window
  and writes eight bytes of it, from byte element `e`. The window position moves
  back by `e` for every lane.
- **Sources.** They agree on everything but one byte. MIT nemu64-test 3.0.0
  ([op_vector_loads.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rsp/op_vector_loads.rs),
  `LFV`) moves the position of lane 0 forward by `e` and that of the other lanes
  back. ISC `ares` (`n64/rsp/interpreter-vpu.cpp`, `RSP::LFV`, read 2026-12-25)
  moves all of them back. Lane 0 is written only for `e` 0 and 1, so the two
  differ in the low byte of lane 0 for `e` = 1: bit 0 of the byte loaded. The
  data in the suite's tests gives the same bit both ways.
- **Alternatives.** Move lane 0 forward, as the suite's formula does.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** LFV with element 1 from a window whose bytes 1 and 15 differ in
  bit 0.

## 48. DPC_STATUS commands with both bits of a pair

- **Decision** (`apply_dpc_status_mode_commands` in
  `crates/fn64-runtime/src/device/mod.rs`, `RspMachine::write_dp_status`). For the
  XBUS, FREEZE and FLUSH pairs of `DPC_STATUS` the set bit wins. For every pair of
  `SP_STATUS` the flag stays as it was.
- **Sources.** MIT nemu64-test 3.0.0
  ([registers.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rsp/registers.rs))
  settles `SP_STATUS` and has no such test for `DPC_STATUS`. ISC `ares` (read
  2026-12-25) agrees on the first (`n64/rsp/io.cpp`) and lets the set bit win for
  the second (`n64/rdp/io.cpp`).
- **Alternatives.** Leave a `DPC_STATUS` flag alone as well.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** Write both bits of each `DPC_STATUS` pair with the flag clear, then
  with it set.

## 49. When the RSP stops after it sets its own HALT

- **Decision** (`RspMachine::write_cp0_at_step` in
  `crates/fn64-audio/src/rsp/recomp/runtime/mod.rs`). An MTC0 to `SP_STATUS` that
  sets HALT stops the RSP before the next instruction. In a delay slot the branch
  has been taken. BROKE and the SP interrupt stay as they were, and clearing HALT
  continues from `SP_PC`.
- **Sources.** n64brew
  ([RSP Interface](https://n64brew.dev/wiki/Reality_Signal_Processor/Interface),
  "HALT") says that HALT pauses the pipeline with its PC and delay slots, but not
  how many instructions still run after the MTC0. ISC `ares` (`n64/rsp/rsp.cpp`,
  `RSP::main`, read 2026-12-25) tests HALT before each instruction. MIT nemu64-test 3.0.0 (`src/tests/rsp/registers.rs`, "SP halt itself
  through Status.halt") checks the status only.
- **Alternatives.** Run one or more instructions after the MTC0.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** Follow the MTC0 with a row of stores and count them.

## 50. MULT of operands that are not sign-extended words

- **Decision** (`RecompContext::mult_s32` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). MULT multiplies all 64 bits of
  `rs` by the low 35 bits of `rt`, both signed. LO and HI are the low two words
  of the product, sign-extended. MULTU takes the low word of each operand.
- **Sources.** The *VR4300 User's Manual* (p. 479) defines MULT only for
  sign-extended operands. MIT nemu64-test 3.0.0
  ([mul.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/arithmetic/mul.rs),
  `MULT` and `MULT (randomized)`) and ISC `ares` (`CPU::MULT` in
  `n64/cpu/interpreter-ipu.cpp`, read 2026-12-25) agree on the rule above.
- **Alternatives.** Multiply the low words, as fn64 did. For sign-extended
  operands both give the same.
- **Affected ROMs.** None known; the corpus was not searched.
- **Capture.** Run the suite's MULT tests on a console.

## 51. The upper bits of an address with 32-bit addresses

- **Decision** (`classify_32_bit_address` and `reported_fault_addresses` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). For a load or store with
  Status.KX, SX or UX clear for the mode, bit 31 of the address decides.
  1. Bit 31 clear: no upper bits make the address invalid. In Kernel and
     Supervisor mode a TLB entry has to match bits 63:62 and 39:13. Bits 61:40
     count for nothing. In User mode the address is its low word.
  2. Bit 31 set: the address has to be sign-extended. Any other raises an address
     error.
  3. An exception writes the whole address to BadVAddr, and its page and region
     to Context, XContext and EntryHi. In User mode with bit 31 clear BadVAddr
     loses bits 63:62 and 39:32, and the page is that of the low word.
  4. In Kernel mode with ERL set, an address with bit 31 clear goes to the
     physical address in its low word.
  5. The reserved Status.KSU value 3 is User mode.
- **Sources.** The *VR4300 User's Manual* (5.2) calls an address that is not
  sign-extended invalid in 32-bit mode. MIT nemu64-test 3.0.0 expects 1 to 3 of
  loads and stores
  ([address_error_exception/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/address_error_exception/mod.rs),
  `AddressErrorVsTlbMiss32` and `AddressUpperBitsWithTlbEntry32`;
  [privilege/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/privilege/mod.rs),
  `Privilege32UpperBitsTlbMatch` and `Privilege32UserFaultFields`). ISC `ares`
  (`n64/cpu/memory.cpp` and `n64/cpu/context.cpp`, read 2026-12-25) raises an
  address error for all of 1, against the suite, and does 5.
- **Not sourced.** 4 follows from ERL making KUSEG unmapped (5.2.4). That
  instruction fetches follow 1 and 3 in User mode follows from loads; entry 42
  has the other fetches. No source has KSU 3 with UX, SX or KX set; fn64 looks
  at UX.
- **Alternatives.** Raise an address error for 1, and accept a zero-extended
  address in 2, as fn64 did. Compare bits 31:13 alone in the TLB, as it did.
- **Affected ROMs.** None known; the corpus was not searched. A TLB entry whose
  EntryHi has upper bits that its address lacks no longer matches. MTC0
  sign-extends, so an entry above 0x8000_0000 written that way still does.
- **Capture.** Run those tests on a console. Then load from 0x1_0000_1000 with
  ERL set, and jump there in User mode.

## 52. Which instructions are 64-bit operations

- **Decision** (`Instruction::is_64_bit_operation` in
  `crates/fn64-cpu-runtime/src/decoder/mod.rs`). These raise Reserved Instruction
  in User mode without UX and in Supervisor mode without SX, before any effect
  and after Coprocessor Unusable: the doubleword arithmetic, shifts,
  multiplications and divisions; LD, LDL, LDR, LLD, LWU, SD, SDL, SDR and SCD;
  DMFC0, DMTC0, DMFC1 and DMTC1; and the COP1 conversions to L. Cause.CE is zero.
  LDC1, SDC1, DMFC2 and DMTC2 are not among them.
- **Sources.** The *VR4300 User's Manual* (6.4.13) reserves "64-bit operations"
  and lists the exception in the description of most of these instructions
  (chapters 16 and 17). MIT nemu64-test 3.0.0
  ([privilege/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/privilege/mod.rs),
  `WidePrivilegeReservedInstructions`) confirms the CPU's own and those of COP0,
  without LWU. ISC `ares` (`n64/cpu/interpreter-ipu.cpp` and
  `interpreter-scc.cpp`, read 2026-12-25) has the same set as the suite.
- **Not settled.** LWU, DMFC1, DMTC1 and the conversions rest on the manual
  alone; ares runs them. The manual has no word on DMFC2 and DMTC2. That CE is
  zero after a COP1 instruction follows from entry 30.
- **Alternatives.** Run them, as fn64 did for all but DMFC0 and DMTC0.
- **Affected ROMs.** None known; the corpus was not searched. Kernel mode has all
  of them, whatever KX is.
- **Not modelled.** The whole-function lane runs them in every mode.
- **Capture.** Run that test on a console, with LWU, DMFC1, DMTC1, DMFC2, DMTC2
  and CVT.L.S added.

## 53. MI repeat stores

- **Decision.** `MiRegs` stores the length minus one in MI_MODE bits 0–6.
  Only an exclusive `SetRepeat` write (bit 8 set, bit 7 clear) arms bit 7 and
  latches bits 0–6; `ClearRepeat` (bit 7 set, bit 8 clear) disarms bit 7 while
  preserving bits 0–6; writes with neither or both set leave bit 7 and bits
  0–6 unchanged. Bit 7 arms the next eligible bus write. For SB, SH, SW, SD, SWL,
  SWR, SDL and SDR the byte limit starts at the containing doubleword, while
  the first changed byte is the addressed byte (word-aligned for SWR, and
  split into two SysAD word transactions for SDL offsets 1–3 and SDR offsets
  4–6 so the first transaction consumes MI Repeat and the second writes
  normally; SWL shifts the full 64-bit source register `(rt >> (misalign * 8)) as u32`).
  Even an empty write consumes the latch. Unaligned merge stores targeting the
  RDRAM configuration register window (`0x03F0_0000..=0x03FF_FFFF`) route
  through the same SysAD bus words instead of faulting. The CPU store path
  repeats the shifted bus word (the full doubleword for SD) within one 2 KiB
  row, including at the end of installed RAM.
- **Sources.** MIT nemu64-test 3.0.0
  [repeat.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/mi/repeat.rs)
  and commit `2084333b` (PR #33: `MI Repeat: mode register and auto-clear`,
  `Set+Clear while disarmed`, `SWL`, `SWR`, `SDL`, `SDR`, and `RDRAM register
  store widths`) check lengths 1–128, interior row boundaries, `MI_MODE`
  set/clear latching, and merge-store SysAD transactions. ISC ares
  [MI bus](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/mi/bus.hpp)
  and [MI registers](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/mi/io.cpp)
  give the uncached restriction and latch readback.
- **Dirty data writeback (#1296).** A dirty victim in the exact cache (58)
  consumes the same latch on eviction or explicit writeback. Its last
  doubleword repeats in guest byte order from the victim's aligned physical
  address for 1–128 bytes, wrapping inside the 2 KiB row. This replaces the
  ordinary 16-byte transfer. A clean replacement, failed conditional store,
  tag edit or discarded line leaves the latch armed. MIT nemu64-test
  [writebacks](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/mi/repeat.rs#L589-L855),
  [eviction and wrap](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/mi/repeat.rs#L1389-L1720)
  and [failed SC](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/mi/repeat.rs#L2207-L2318)
  establish these bytes and MI_MODE readback. Instruction writeback still
  transfers its full line. The tests leave its interaction with Repeat open.
- **Alternatives.** Clip at the end of installed RAM as ares does.
- **Affected ROMs.** None known. The corpus was not searched.
- **Capture.** Arm a 16-byte burst at the last doubleword of RAM. Dump the
  first doubleword of that row and read MI_MODE after cached, uncached,
  partial and empty writes.

## 54. RDRAM configuration after boot

- **Decision.** `RdramChipRegisterFile` starts each chip with DELAY readback
  0x2b3b1a0b and RAS_INTERVAL 0x101c0a04. On an uncached read, MI returns zero
  for the second word of each pair unless MI_MODE bit 9 is set. This leaves
  the chip's MODE and manufacturer values available through register select.
- **Sources.** MIT nemu64-test 3.0.0
  [rdram_regs.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rdram/rdram_regs.rs)
  reads eight mirrors on chip 0. ISC ares (MI bus in entry 47) gates the
  second word on uncached reads.
- **Alternatives.** Calibrate each chip separately during IPL3 or vary the
  defaults by board revision.
- **Affected ROMs.** None known. The corpus was not searched.
- **Capture.** Read each chip at handoff on several boards, with register
  select both clear and set, through both CPU aliases.

## 55. DPC status between END and FullSync

- **Decision.** `DeviceFabric` reports command buffer ready on reads. It
  models no capacity stall. An unfrozen END equal to CURRENT starts the
  graphics clock and pipeline even with no commands. Committed batches leave
  both flags set until FullSync completes with no later retirement queued.
  The RSP refreshes these flags from the fabric after a renderer join and
  when a suspended poll resumes. DMA and command busy keep their existing lifetimes.
- **Sources.** MIT nemu64-test 3.0.0
  [RDP STATUS](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/rdp/mod.rs)
  observes 0xa8 after an empty END and after PipeSync, 0x80 after FullSync
  and 0x81 after FullSync on XBUS. ISC ares
  [RDP I/O](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/rdp/io.cpp)
  gives the bit layout but skips an empty range.
- **Alternatives.** Track command buffer capacity and the individual clock
  edges for fetch, pipeline drain and a subsequent submission.
- **Affected ROMs.** None known. The corpus was not searched.
- **Capture.** Poll STATUS and CURRENT across two queued lists, varying
  FullSync placement, FREEZE and END timing. Record the DP interrupt edge.

## 56. Status.RE (Reverse Endian) in User mode

- **Decision** (`RecompContext::reverse_endian_active` and `re_xor` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`, `runtime/host.rs`, `fetch.rs`,
  `semantic/mod.rs`). When `Status.RE` (bit 25) is set and the CPU is in User
  mode (`EXL=0`, `ERL=0`, `KSU >= 2`, including reserved `KSU=3` as in entry
  51), fn64 XORs the post-translation physical/backing address by 7 for byte
  and partial word/doubleword accesses (`LB`/`LBU`/`SB`/`LWL`/`LWR`/`SWL`/`SWR`/
  `LDL`/`LDR`/`SDL`/`SDR`), 6 for halfwords (`LH`/`LHU`/`SH`), 4 for words
  (`LW`/`LWU`/`SW`/`LL`/`SC`/`LWC1`/`SWC1`), mapped `Lw`/`Sw` MMIO addresses,
  and instruction fetches, and 0 for doublewords (`LD`/`SD`/`LLD`/`SCD`/
  `LDC1`/`SDC1`). Alignment, TLB lookup, and `BadVAddr`/`Context`/`XContext`/
  `EntryHi` always use the raw virtual address before the XOR.
- **Sources.** The *VR4300 User's Manual* (sections 2.4 and 6.3.1) defines
  `Status.RE` as reversing endianness in User mode only. MIT nemu64-test 3.0.0
  ([endian_re/mod.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/endian_re/mod.rs))
  confirms User-mode instruction fetch (`^ 4`), all loads/stores including COP1
  and `LL`/`LLD`/`SC`/`SCD`, all partial load/store offsets, and raw `BadVAddr`
  on unmapped faults. ISC `ares` (`n64/cpu/context.cpp`, `memory.cpp`,
  `interpreter-ipu.cpp`, read 2026-12-25) agrees on all of those, treats
  `KSU=3` as User mode, and applies `^ 4` to physical word bus accesses.
- **Alternatives.** Ignore `Status.RE`, as fn64 did. Leave `Lw`/`Sw` MMIO
  addresses un-XORed in User `RE=1` mode.
- **Affected ROMs.** None known; the corpus was not searched. Commercial N64
  games run in Kernel mode with `RE=0`, where the fast path is unchanged.
- **Capture.** Run nemu64-test's `RE` suite on a console, plus an `RE=1` User
  mode `LW` to a mapped device word.

## 57. Tags and operands of CACHE

- **Decision** (`cache_instruction` in `crates/fn64-cpu-runtime/src/cpi.rs`).
  The instruction cache keeps a page frame number and a valid bit per line.
  Index Invalidate leaves the page of its own operand there, invalid. Hit
  Invalidate keeps the page. Index Store Tag takes the page from TagLo and the
  valid bit from the upper bit of PState, so state 1 is invalid and state 3
  valid. Index Load Tag returns that page with PState 2 or 0. MTC0 and MFC0 keep
  all 32 bits of TagLo. The operand of every operation has to be word-aligned and
  mapped, or raises what a load word raises, before any effect.
- **Sources.** The *VR4300 User's Manual* (CACHE, p.405) gives the operations and
  lists TLB Refill, TLB Invalid and Address Error for all of them. MIT
  nemu64-test 3.0.0
  ([icache.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cache/icache.rs),
  [icache_cache.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/icache_cache.rs))
  checks the tags after each operation. ISC ares
  ([interpreter-ipu.cpp](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/cpu/interpreter-ipu.cpp))
  does the same with the tags and translates every operand as a word read.
- **Not settled.** Operations 3 and 7 on the instruction cache have no name in the
  manual; here they check the operand and do nothing else.
- **Not modelled in play.** The bytes of a line, so stale instructions never run.
  Entry 58 covers the data tags and the mode that keeps the bytes of both
  caches. Instruction Fill and instruction writeback have no bus charge.
  In the whole-function lanes `CACHE` does nothing.
- **Affected ROMs.** None known. The corpus was not searched for operands that
  are misaligned or unmapped.
- **Capture.** Run operations 3 and 7 on a line with a known tag and load the tag
  afterwards. Time a Fill with Count.

## 58. Contents of the caches

- **Decision** (`crates/fn64-cpu-runtime/src/primary_cache.rs`). In play RDRAM
  holds what every line would. A session with `CacheModel::Exact`
  (`fn64-k10-probe --exact-cache`) keeps the bytes of both. The data cache has 512
  lines of 16 bytes, found by VA[12:4] and tagged with PA[31:12]. A miss first
  writes the old line back if it is valid and dirty, to the page in its tag, then
  reads the new one from RDRAM. A store makes the line dirty. DMA, the RSP, the
  RDP and uncached accesses see RDRAM only. With MI Repeat armed (53),
  complete the burst before sampling the refill. The writeback still costs
  one transfer. The tests do not establish a length-dependent cost.
- **Instructions.** The instruction cache has 512 lines of 32 bytes with the tags
  of entry 57. A miss, also that of an annulled slot, reads the whole line from
  RDRAM, whatever a dirty data line holds, in the cycle the fetch starts. Fill does
  the same. A hit runs the word in the line, so code that was changed in RDRAM runs
  as it was until the line is invalidated or replaced. Hit Write Back writes the 32
  bytes to RDRAM if the line holds the operand, and the line stays valid. Index
  Store Tag and the invalidates leave the bytes, so a tag can bring old ones back.
- **What the operations leave in a data line.** Whether a line is dirty is separate from its tag
  and does not show in TagLo.

  | Operation | Writes back | Valid | Dirty | Page |
  |---|---|---|---|---|
  | Index Write Back Invalidate | valid and dirty | cleared | kept | the operand's, if the line was valid |
  | Index Load Tag | no | kept, reads as PState 3 | kept | kept |
  | Index Store Tag | no | upper bit of PState | kept | from TagLo |
  | Create Dirty Exclusive, hit | no | kept | kept | kept |
  | Create Dirty Exclusive, miss | valid and dirty | set | cleared | the operand's |
  | Hit Invalidate | no | cleared | kept | kept |
  | Hit Write Back Invalidate | dirty | cleared | kept | kept |
  | Hit Write Back | dirty | kept | cleared | kept |

  A hit operation does nothing on a miss. Create Dirty Exclusive does not read
  RDRAM, so the bytes of the old line stay.
- **Sources.** The *VR4300 User's Manual* gives the organisation (p.274), the
  operations (CACHE, p.405) and what is cached (5.2.4 and Table 5-3: KSEG0 by
  Config.K0, a mapped page by EntryLo.C, XKPHYS by VA[61:59]; only 2 means
  uncached). MIT nemu64-test 3.0.0
  ([dcache.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cache/dcache.rs),
  [dcache_cache.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/dcache_cache.rs))
  checks every row of the table, and
  [icache.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cache/icache.rs)
  and
  [icache_functional.rs](https://github.com/thelemmy/nemu64-test/blob/747bf57cd015a78e08d7e28f6f01dc7808f1fa56/src/tests/cop0/icache_functional.rs)
  the instructions.
- **Alternatives.** ISC ares
  ([dcache.cpp](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/cpu/dcache.cpp),
  [interpreter-ipu.cpp](https://github.com/ares-emulator/ares/blob/620acad1fa87ad7e04abc1994621e21932693064/ares/n64/cpu/interpreter-ipu.cpp))
  makes the line of a Create Dirty Exclusive dirty, as its name says, shows a
  dirty line in TagLo and clears dirty as it invalidates. The table follows the
  tests.
- **Not settled.** Cached accesses outside RDRAM go to the device, as in play; on
  hardware they would transfer a line. A write back to a page outside RDRAM, which
  needs Index Store Tag, stops the run, and so does an instruction Fill from there.
- **Timing (#1121).** Play keeps the data tags and dirty bits without the
  bytes. The exact model uses the same transitions with bytes. Both charge
  45 PCycles per refill or dirty writeback, including explicit writebacks.
  This estimate uses the existing `cpi.rs` single-read fixed cost of 9 PCycles
  (UM Table 11-1), its 30-PCycle RDRAM wait and four SysAD words at 1.5
  PCycles each. No measurement establishes a symmetric write cost or how
  much of it the store buffer hides. The old zero charge and overlapped
  writes are alternatives.
- **Affected ROMs.** The timing audit identifies a 64 µs SI window in
  `e323fa5e4822` and a boot VI window in `4721c09d2f5e`. The checks here
  are synthetic. Neither input was replayed.
- **Capture.** Time a data miss with and without a dirty victim. Read a device
  register through KSEG0. Write a line back to a device page.

## 59. State the deterministic boot capture cannot establish

- **Decision** (`require_fill_independence` / `RunFills` / `Unestablished` in
  `crates/fn64-discover-core/src/boot_capture.rs`, `SpRegisterFile` in
  `crates/fn64-discover-core/src/boot_capture/rsp_task_model.rs`, and
  `crates/fn64-discover-core/src/boot_capture/contrast.rs`).
  1. SP memory is seeded with the measured IPL3 exit banks of entries 10 and
     14. A build with no measured exit leaves every word unmeasured. A read of
     such a word is answered with `0x00000000`, and the capture is rerun with
     `0xa5a55a5a`.
  2. The cartridge save starts erased to `0xff`. A result that depends on its
     contents makes the capture rerun erased to `0x5a`.
  3. Under `CompleteModeledTasks`, `DPC_STATUS` reports `DPC_STATUS_CBUF_READY`
     (`0x80`, across both policies, matching live `fn64-runtime`), and
     `DPC_START`/`DPC_END`/`DPC_CURRENT` read hardware reset `0x00000000`
     before the first modeled graphics task. Once a modeled graphics task has
     run, unmodeled RSP microcode would have written them, so reads are answered
     with `0x00000000` and rerun with hardware-masked `0x005a5a58`.
  4. Under `CompleteModeledTasks`, `SP_MEM_ADDR`/`SP_DRAM_ADDR` readback resets
     to `0x00000000`, advances to `readback_at_end` on each CPU SP DMA commit
     (matching live `SpDmaReadback`), and becomes unestablished after every
     modeled task until the next CPU SP DMA commits. Post-task reads before the
     next CPU SP DMA are answered with `0x00000000` and rerun with distinct
     hardware-masked fills (`0x15a8` for `SP_MEM_ADDR`, `0x00a53c98` for
     `SP_DRAM_ADDR`).
  5. When a run reads multiple unestablished axes, capture tests every non-empty
     subset of the observed axes (up to 15 subsets), ordered by subset size
     (singles first for exact attribution, then pairs, triples, and all four)
     so multi-input cancellations cannot hide dependence. None of the fill
     values is a claim about hardware.
  6. Raw byte-identical banks across contrast reruns keep the fast path
     unchanged. When a bank's raw bytes differ across contrast runs, capture
     still refuses (emitting a single-line `boot-capture-contrast-diff.v1` JSON
     diagnostic on stderr) unless `superseded_banks`, bank set, geometry,
     generations, `seed_roots`, `executed_vas`, and value-set-closed CFGs plus
     indirect/jump-table resolutions (`reconcile::analyze_captured_bank`) are
     100% identical across runs and every differing aligned word is strictly
     non-protected and guest-written in both runs; all accumulated
     fill-dependent non-code `.bss`/data words are then trimmed or split out
     before computing `bytes_sha256` and sealing the receipt.
- **Sources.** No allowed source settles SP memory after an unmeasured IPL3,
  what a player's cartridge holds, or post-task `DPC_START`/`DPC_END`/`DPC_CURRENT`
  and `SP_MEM_ADDR`/`SP_DRAM_ADDR` values without executing RSP microcode.
  Pre-task reset `0`, `DPC_STATUS_CBUF_READY` (`0x80`), and CPU SP DMA
  `readback_at_end` match `fn64-runtime` (`fabric_ops.rs` / `SpDmaReadback`).
- **Alternatives.** Fault on the first read, as capture did before. Assume one
  fill. Compare whole-span raw bytes including mutable `.bss` telemetry/save
  buffers (which spuriously refuses fills that never reach code or CFGs).
- **Limit.** Two values per axis cannot prove full value-domain independence.
  A branch on any third value takes the same arm in both runs, so a loader
  keyed to a particular save signature is captured as an empty save sends it.
- **Affected ROMs.** `59875835b9a5` and `f9ad43f64c3a` faulted on an SP read
  before the measured banks were seeded (previously reported, no rerun
  here). `ddb39ce144e3` stores post-task `SP_DRAM_ADDR` into a `.bss`
  telemetry ring buffer inside `boot_capture_00100400`, which contrast-trims
  cleanly to `[0x00100400, 0x0015bc88)` and passes Stage A (`u=0`).
- **Capture.** Dump both SP banks at the entry point for each unmeasured IPL3
  build.

## 60. When the blocks of a PI DMA reach RDRAM

- **Decision** (`DeviceFabric::next_pi_block` in
  `crates/fn64-runtime/src/device/fabric.rs`, block ends from
  `PiBlocks::block_end`).
  1. A cartridge-to-RDRAM transfer that the guest starts with `PI_WR_LEN` lands
     block by block. A block lands when a transfer that ends with it would
     complete, by the same `PiTimingModel` equation and the bus timing at the
     start. With the retail header's timing the first 128 bytes of a transfer
     inside one cartridge page land after 2,369 CPU cycles.
  2. A block never lands after the transfer completes. One that the equation puts
     before its predecessor lands with it, since a partial cartridge page costs
     more there than a full one.
  3. `PI_STATUS` stays busy and the interrupt stays low until the last block.
     A reset keeps the blocks that landed and drops the rest.
  4. Transfers from Domain 2 Address 2 (SRAM, FlashRAM) still land whole, at
     completion. So do all RDRAM-to-device transfers. The libultra shims still
     copy at the call.
- **Sources.** n64brew
  ([Parallel Interface](https://n64brew.dev/wiki/Parallel_Interface), "Internal
  process") says that the PI fetches a block of at most 128 bytes and then writes
  it to RDRAM. It gives no time for one. The equation is that of ISC ares
  (`n64/pi/dma.cpp`), which has only the end of a whole transfer and copies
  everything then. No source covers what a reset leaves of the block in flight.
- **Alternatives.** Land everything at completion, as before: a guest that looks
  at the start of a buffer early finds old bytes. Land everything at the length
  write: a reset could then stop nothing. Spread the completion time evenly over
  the bytes, which puts the first block of a 400-byte transfer at 2,438 cycles.
- **Not modelled.** The time from the last fetch of a block to its RDRAM write,
  and other RDRAM traffic. The CPU sees device state between slices, so on the
  block clock a transfer that starts inside a slice shows nothing before that
  slice ends, up to 4,096 instructions later. A slice that begins with the
  transfer in flight ends at the next block.
- **Affected ROMs.** `f6070df42b54` takes a stale reply for a 400-byte read and
  looks at its first word more than 4,096 cycles after the start. It found zeroes, read
  again 121 times in a second and then followed a damaged free list.
- **Capture.** Start a long transfer into a cleared buffer, poll the last word of
  each block uncached, and record Count for each. Repeat for unaligned cartridge
  pages, for SRAM, and with a reset after the first block.

## 61. VI control type zero and the beam

- **Decision (#1134).** With a TV standard configured, `DeviceFabric` holds
  `VI_CURRENT` at zero and cancels the scheduled VI interrupt while
  `VI_CTRL[1:0]` is zero. The next nonzero type with valid sync starts a
  fresh field. Rewriting a running mode preserves phase. Only a write to
  `VI_CURRENT` acknowledges an interrupt already raised.
- **Sources and alternative.** The VI register definitions and N64 Timing
  Reference section 5.1.1 cited in DESIGN describe sync and blank output.
  They leave open whether a blank VI continues counting. Running from the
  sync writes alone permits an edge before scanout is enabled.
- **Affected ROMs.** The boot window in `4721c09d2f5e` motivated the test.
  No corpus outcome was measured.
- **Capture.** On hardware program sync and a low interrupt target with
  type zero. Sample the current line and MI pending bits over two fields,
  then enable scanout partway through a field and time the first edge.

## 62. Active RGBA16 VI scanout with an odd origin

- **Decision.** When a live retrace presents an unblanked, in-bounds active
  RGBA16 (`VI_CTRL[1:0] == 2`) window whose `VI_ORIGIN` has bit 0 set,
  `fn64-abi` (`advance_device_time_step_inner` in
  `crates/fn64-abi/src/pi/timing.rs`) counts
  `read.vi_unaligned_origin_mask:00000002` and floors `VI_ORIGIN` bit 0 (`origin & !1`)
  in the `ViScanoutRegisters` snapshot handed to the renderer. `DeviceFabric`
  retains all 24 written bits for guest MMIO readback, inactive/blank fields
  are left untouched, and renderer-direct callers still receive the typed
  `InvalidViSourceAlignment` error.
- **Sources and alternatives.** [N64brew VI_ORIGIN](https://n64brew.dev/wiki/Video_Interface)
  documents that `VI_ORIGIN` stores 24 bits and that non-8-byte-aligned
  values produce noisy, shifted, or interleaved video rather than halting the
  device. ISC ares (`ares/n64/vi/io.cpp`, `ares/n64/vi/vi.cpp`,
  `ares/n64/memory/lsb/writable.hpp`, software VI scanout) preserves 24-bit
  readback and masks bit 0 on 16-bit RDRAM fetches (`address & maskHalf`).
  MIT paraLLEl-RDP (`parallel-rdp/video_interface.cpp`, `scanout_memory_range`
  and `vram_fetch_stage`) preserves 24-bit readback and floors `vi_offset` to
  the 2-byte pixel boundary (`vi_offset >> 1`). Alternatives are flooring to 4
  or 8 bytes, reading consecutive unaligned bytes, blanking the field, or
  trapping on the host (which aborts valid guests).
- **Affected ROMs.** `3f46508afd36` writes `VI_ORIGIN = 0x27f` in its boot
  VI setup (`osVirtualToPhysical(0) + 0x280`). With data-cache transfer stalls
  (#1121), the first `VI_INTR = 2` retrace fires ~5,970 cycles after VI enable
  before the main thread reaches `osViBlack(TRUE)`, opening an active RGBA16
  window with `VI_ORIGIN = 0x27f` for field 1 before aligned `0x200280` takes
  over.
- **Capture.** Hold a known interior RGBA16 pattern (`f801 ffff 07c1 003f
  f83f ffc1` from `0x1000`) steady across fields on hardware, vary low origin
  bits 0–7, verify 24-bit register readback separately from captured pixels,
  and distinguish 8-, 4-, and 2-byte floors from unaligned byte reads.

## 63. SI `DramToPif` source snapshot at admission

- **Decision.** When a live `SiDmaKind::DramToPif` (`SI_PIF_ADDR_WR64B_REG`
  or `start_live_si_dma`) transfer is admitted, `fn64-abi`
  (`crates/fn64-abi/src/pi/mmio.rs`) snapshots the 64-byte source block from
  process RDRAM across cache models (both Play and `--exact-cache`) and stages
  it in `PendingSi::Dma.staged_write` via
  `DeviceFabric::stage_pending_si_write`
  (`crates/fn64-runtime/src/device/fabric.rs`). At `DeviceEvent::Si`
  completion (`now + 6,000` master cycles,
  `crates/fn64-runtime/src/device/fabric_ops.rs`), the fabric commits those
  staged bytes into `pif_ram` via `pif_latch.store`, keeping SI busy/error
  status, 6,000-cycle latency, and `MI_INTR_SI` timing unchanged. Earlier
  deadline device-to-RDRAM DMA commits (SP `RspToRdram` and PI `ToRdram`
  deadline commits) that overlap the pending SI source range refresh the
  overlapping staged bytes (`refresh_staged_si_write_range`) so same-cycle DMA
  ordering remains coherent. Save-state format rises to 19, simulation digest
  to `v6`, and simulation protocol to 26.
- **Sources and alternatives.** On physical N64 hardware (VR4300 User's Manual
  ch. 5, write-back data cache) and in `fn64 --exact-cache` (entry 58),
  `__osSiRawStartDma(OS_WRITE)` flushes the 64-byte source lines with
  `osWritebackDCache`, leaving them valid and clean in D-cache; subsequent
  cached CPU writes to the same KSEG0 lines hit the write-back cache without
  mutating RDRAM while SI transfers the flushed RDRAM block. Play mode keeps
  only D-cache tags without data bytes, so cached stores mutate RDRAM
  immediately. ISC ares (`ares/n64/si/io.cpp`, `ares/n64/si/dma.cpp`) queues
  `SI_DMA_Write` and reads RDRAM at queued completion (`SI::dmaWrite` ->
  `PIF::dmaWrite`), surviving this race because ares models a data-holding
  D-cache (`ares/n64/cpu/dcache.cpp`). Admission staging is fn64's
  approximation of that guest-visible result. Alternatives are keeping
  completion-time reads in Play mode (which allows cached post-admission writes
  to overwrite the in-flight SI payload) or running full data-holding D-cache
  emulation in Play mode.
- **Affected ROMs.** `3f46508afd36` overwrites `__osContPifRam` (`0x137ca0`)
  with its 17-word `[00, 00, 00, ff] x 15` pre-read clear inside the
  6,000-cycle `DramToPif` window whenever `osRecvMesg` returns immediately on a
  queued message (`WR #14` in second 1 and, with `#1121` D-cache stalls,
  `WR #21` in second 41), permanently latching an all-skip PIF frame and zero
  controller reads under completion-time RDRAM reads.
- **Capture.** On hardware, flush a known 64-byte Joybus command frame to
  RDRAM, start `SI_PIF_ADDR_WR64B_REG`, and immediately overwrite the source
  buffer through both KSEG0 (cached) and KSEG1 (uncached) before SI busy
  clears; read back PIF RAM to measure exact bus-fetch timing for uncached
  mid-transfer writes versus cached write-back hits.

## 64. Per-target-run publication of async RDP batches

- **Decision (#1132).** Under `RdpWorkModel::WORK_V3`, when an async raw-DPC
  task batch writes to two or more uninterrupted color-target runs (partitioned
  across submission boundaries by physical `SetColorImage` layout `(format,
  size, width, address)` and closed on target change, `FullSync`, or batch
  end), every earlier run `r` whose cumulative `WORK_V3` prefix through its
  last draw finishes strictly before the batch's retirement latency schedules a
  `DeviceEvent::DpcPublish` at `handoff + prefix_cycles(r)` in `DeviceFabric`
  (coalescing runs that round to the same cycle). Early publications do not
  wait for the SP-completion floor that `DpcRetire` uses. At that deadline the
  runtime writes only that run's validated guest bytes to RDRAM while keeping
  `DPC_STATUS_CMD_BUSY` set, `MI_INTR_DP` low, and save-state capture `Busy`
  until `DpcRetire`. The final run (and every single-run batch) still publishes
  at `DpcRetire`. On exact same-cycle ties between `DpcPublish`/`DpcRetire` and
  other device events (`PI`, `SI`, `SP`), `DeviceFabric` executes earlier-queued
  events strictly before the unjoined DPC event so last-writer order matches
  queue order. If a later DMA or CPU store mutates an already-published early
  run before `DpcRetire`, the backend invalidates its stale resident target
  after publishing the batch.
- **Sources.** The public N64 Programming Manual chapter 12 and `gDPFullSync`
  manual describe stream-order RDP command processing with `FullSync` signaling
  end-of-list completion; they do not specify per-primitive RDRAM
  write-retirement guarantees or visibility cycles. No allowed source gives
  per-primitive visibility cycles, so the prefix timestamps reuse the assumed
  `WORK_V3` coefficients from §29.
- **Alternatives.** Publish every write of a graphics task atomically at
  `DpcRetire` (the prior rule), which lets an early clear clobber a PI DMA
  block that landed after the clear finished and before `FullSync`. Publish
  every draw individually, which multiplies scheduler events without hardware
  justification.
- **Affected ROMs.** `86db95f334c5` (pump 4169, batch `0xd41a`): an early
  fill to `[0x480, 0x25c80)` precedes a streaming PI DMA into `[0x480, 0x17f0)`
  whose first 128-byte block lands 2,305 cycles before `DpcRetire`; whole-task
  copyback overwrote 127 bytes of that first block (including 3 bytes of the
  live instruction at `0x80000480`) and caused an `AdES` exception.
- **Capture.** Issue an early fill to buffer A followed by long unrelated work
  on buffer B and `FullSync`, race it against uncached CPU reads and streaming
  PI blocks into A, and sweep the fill position relative to PI block landings.

## 65. Protocol 28 device responses and command termination

- **Decision.** A direct PIF word store posts an SI transaction, including
  a final word with command zero. A direct CPU PIF RAM read drains a posted
  data word before sampling RAM. It removes that word's scheduled completion,
  releases SI and raises or coalesces MI-SI at the read instant. Reads leave
  SI DMA and terminate-boot alone. Without a read, the 3,225-cycle hardware
  deadline (`2,150` RCP clocks at 62.5 MHz, matching ISC `ares/n64/si/io.cpp`
  `Queue::SI_BUS_Write = 2150 * 3`, updated in Protocol 42 from the earlier
  4,616-cycle Mupen64Plus trace figure) still applies, raises `MI_INTR_SI` on
  completion (per `n64brew` `Serial_Interface`, ISC `ares` #1326, and LibDragon
  commit `0d210b2101`), and a second store during busy sets DMA_ERROR and drops
  the second word.
  A raw EEPROM read
  during programming sets the RX timeout flag. The pending write and the
  EEPROM Manager's 15 ms wait are unchanged. SI DMA 64-byte writes also admit
  PIF control bit `0x08` (`TerminateBoot`, clearing bit `0x08` idempotently
  alongside `0x01`/`0x02`), and `MmioSpace::read_w` returns zero for reads of
  write-only/reserved SI register offsets `0xA480_0004..=0xA480_001C` (except
  `SI_STATUS` at `0x18`). Both PI length registers read
  0x7f, including during short transfers. `PI_STATUS` writes ignore unused
  upper bits `[31:2]`, and writes to read-only DPC registers (`DPC_CURRENT`,
  `DPC_CLOCK`, `DPC_BUFBUSY`, `DPC_PIPEBUSY`, `DPC_TMEM`) are hardware no-ops.
  FLUSH discards unconsumed bytes
  through END, including a frozen or parked tail. Clearing FLUSH cannot
  replay them, even when the renderer reports an incomplete command after
  FLUSH clears. The renderer keeps ownership of already handed
  off work.
- **Sources.** N64brew Serial Interface (rev 5663), Joybus Protocol (5942,
  commands 02 and 04), Parallel Interface (5761, LEN), RDP Interface (5765,
  STATUS), RSP Interface (5376, INTBREAK) and MIPS Interface (5753, mask
  pairs). These also ground the connected bad-address response, 24-bit
  length, conditional BREAK interrupt and conflicting MI pair no-op.
  The MIT n64-systemtest 3.0.0 PIF RAM SB cases at offsets 0 and 3 require
  the new bus word after a preceding write and read. Holding busy through
  that read returned the previous SH or SB value. ISC ares
  (`n64/si/io.cpp`, `readWord` and `writeForceFinish`) ends a pending bus
  write on read. We retain our normal completion interrupt on that path.
- **Alternatives.** The data checks do not settle the read stall duration,
  MI-SI timing or disposition of two stores without a read. A CPU stall
  until completion could also satisfy the readback checks. Other open
  questions include data during programming, short unaligned PI residue or CURRENT
  after FLUSH. Returning old EEPROM bytes, retaining PI residue and holding
  CURRENT at the abandoned command would be distinguishable.
- **Affected ROMs.** No specific exposure established. These are synthetic
  register and packet cases.
- **Capture.** Sample Count, SI status and MI around each direct word. Read
  a programmed block at 1, 8 and 16 ms. Probe both LEN registers after odd
  lengths and offsets. Flush a frozen two-target list, clear and extend END
  without another START, then inspect CURRENT and both targets.

## 66. Protocol 28 SP DMA clocks and experimental RDP release timing

- **Sources.** RSP Programmer's Guide, DMA p. 96 and command FIFO p. 100,
  Programming Manual §25.2 and the Sync Full vectors in
  [RDP-SILICON-VECTORS.md](RDP-SILICON-VECTORS.md). Peak transfer is
  eight bytes per RCP clock with six to twelve setup clocks. Buffered
  commands can overlap production and rendering.
- **Decision.** Keep eight setup clocks per CPU-issued descriptor and
  convert setup and aligned beats to master cycles at 3/2. A 512-byte
  transfer takes 108 cycles, previously 72. Microcode-issued transfers
  still copy synchronously. Pricing every such transfer serially would
  discard overlap with independent instructions.
- **Experiment.** ReleasedV4 retains §29 work prices. Each command waits
  for the later of previous completion and the resolved RSP issue end
  releasing its last bytes. The planner keeps quarter master cycles until
  rounding a publication or retirement. It preserves the SP+1 floor and
  predecessor deadline, removes the field cap and keeps FullSync at its
  scheduled time on a dependency join. Such joins still publish remaining
  bytes synchronously. CPU lists keep their existing timing.
- **Alternatives.** WorkV3 remains the default. It can finish a 320×240
  RGBA16 clear at SP+1 (100,001) even when the clear first arrives at
  90,000 and peak fill alone needs 28,800 more cycles. ReleasedV4 closes
  this synthetic gap. Exact DMA contention, FIFO backpressure and work
  coefficients still need measurement.
- **Affected ROMs.** The reported fault in 5778c9ef72ef did not occur on
  the reconstructed baseline input. The 8,142-field source recording was
  unavailable. The synthetic gap does not establish the fault's cause.
- **Capture.** Sweep lengths, banks, stride and direction with a queued
  transfer and sample BUSY, FULL and the first visible byte. Vary the
  issuing END position of a fixed clear, split the final command across
  writes and time target visibility and MI-DP against Count and VI.

## 67. Protocol 29 raw probes, AI clock gates and VI comparison

- **Sources.** N64brew [Joybus Protocol](https://n64brew.dev/wiki/Joybus_Protocol?oldid=5942)
  commands 02 and 03, [Rumble Pak](https://n64brew.dev/wiki/Rumble_Pak?oldid=5769)
  memory map, [PIF-NUS](https://n64brew.dev/wiki/PIF-NUS?oldid=5759)
  command processing, [MIPS Interface](https://n64brew.dev/wiki/MIPS_Interface)
  MI_VERSION, [RDRAM Interface](https://n64brew.dev/wiki/RDRAM_Interface)
  register map, [Parallel Interface](https://n64brew.dev/wiki/Parallel_Interface)
  length, status and first block, [Audio Interface](https://n64brew.dev/wiki/Audio_Interface?oldid=5924)
  clocks and read access, [Video Interface](https://n64brew.dev/wiki/Video_Interface?oldid=5791)
  VI_V_INTR and VI_V_TOTAL, and [Signal Processor Interface](https://n64brew.dev/wiki/Signal_Processor_Interface)
  SP_STATUS. These specify register behavior more completely than power-on
  values, undocumented packet combinations or sub-sample timing.
- **Decision.** The runtime MMIO profile reports MI_VERSION 0x02020102,
  RI_MODE 0x0e, RI_REFRESH 0x63634 and idle RI_BANK_STATUS zero. Raw PI
  triggers outside the installed memory, chip or bus window, writes to
  cartridge ROM and overlapping starts set ERROR without a new completion.
  The ABI checks the actual allocation too. These values model one board
  and a bounded DMA engine. They do not simulate refresh or bus contention.
- **Decision.** SI gives the challenge priority for control 03. A bad Pak
  write address returns the complemented payload CRC without a device write.
  Bad Voice address checksums report timeout. Single-bank upper writes
  acknowledge even mixed data and leave storage alone. Unsupported bank
  selections on larger Paks return a complemented CRC. Transfer Pak ignores
  the 80 identification write. Rumble identification starts locked, samples
  the final write byte across 8000–BFFF and returns 00 or 80. Motor access
  across C000–FFFF is independent and reads replicated 00 or 01. Machine
  states preserve both latches because the guest can read them.
- **Decision.** DeviceFabric starts with BITRATE 15 for callers that submit
  audio before programming precision. Zero stops sample ticks. CONTROL zero
  gates nonempty slots. A pause saves the eight-byte-rounded LEN and cancels
  the event. Resume prices the remaining bytes at the current divider without
  a second PCM start. A zero-length slot still needs a running sample clock
  to retire. The VI uses the existing rounded field interval and spaces the
  lines of each parity evenly within it. The explicit test clock with no
  programmed vertical total retains one edge per interval. Raw SP single
  step uses the existing self-halt deadline and preserves a pending branch
  target across the halt before its delay slot.
- **Alternatives.** Hardware may wrap an oversized PI request, retain a
  different RI bank history, sample a different accessory byte, combine PIF
  operations in another order or resume AI partway through a sample. The
  model does not resolve half-line phase within a field or pause host audio
  already handed to the backend.
- **Affected ROMs.** Synthetic probes only. No corpus reach established.
- **Capture.** Log the board revision and MI/RI values after IPL. Compare PI
  status, IRQ and guard bytes on range crossings. Capture mixed Pak writes,
  corrupted CRCs and combined PIF replies on the wire. Sample Count, LEN and
  IRQ through both AI gates, CURRENT at VI targets 0, 14, 15 and 1023 for
  totals 524 and 525, and SP PC and HALT on either side of a delay slot.

## 68. Protocol 30 device boundary probes

- **Sources.** The register and PIF references in §67, the SI staging
  contract in §63, the raw DPC transaction rules in DESIGN, the FlashRAM
  command decoder in fn64-abi and the cartridge windows and battery metadata
  checks in fn64-runtime define the supported operations. The responses
  below are deterministic choices for synthetic probes beyond those cases.
- **SI and PIF.** Intersect each 64-byte transfer with installed memory
  (at most 8 MiB), including staged writes and device refreshes. Read zeros
  and discard writes beyond it without wrapping, changing timing or losing
  the SI interrupt. Read either PIF trigger as zero. Direct stores recognize
  control bit 3, DMA recognizes bits 0 and 1, with challenge priority as in
  §67. Other bits clear without suppressing the rest of the payload.
- **Registers.** Ignore further SP triggers while both slots are owned,
  writes to the two SP DMA flags, four DPC counters and the fixed RI
  profile. Remaining RI registers read zero. MI mask and PI status decode
  only the low twelve and two bits respectively.
- **DPC.** Cancel the raw transaction and count a diagnostic if any of
  its RDRAM fetch lies outside the installed span. A headless process with
  no renderer registration or raw session also cancels before capture.
  Rollback preserves pre-admission registers and issues no FullSync.
  Headless cancellation is a host limitation and supplies no rendering
  evidence. A partially installed renderer remains a setup error.
- **Accessories and save.** Unknown live FlashRAM CIR opcodes leave the
  settled sequencer unchanged. Unmapped or disconnected Transfer Pak block
  reads return zero. Disconnected data writes, unknown power probes and
  invalid bank, mode or MBC3 clock values leave the affected state alone.
- **Alternatives and capture.** Hardware could alias absent RAM, fetch a
  command prefix, retain open-bus values, mask Pak selectors or latch more
  control bits. Trace guard bytes and SI interrupts at the memory edge,
  DPC CURRENT and DP IRQ after crossing it, FIFO contents after three
  starts, register readback, PIF replies, Pak bus traffic and Flash status
  around each probe on a known board revision.
- **Affected ROMs.** Synthetic counterexamples only. No corpus run.

## 69. How many instructions the boot capture retires per VI field

- **Decision** (`BootCaptureViCadenceV2` in
  `crates/fn64-discover-core/src/boot_capture.rs`). The deterministic boot
  capture has no cycle clock. It counts retired instructions and raises
  `MI_INTR_VI` every fixed number of them. `VI_CURRENT` sweeps its 525
  half-lines once per field, and the AI FIFO drains at 60 fields' worth of
  instructions per second against the NTSC `AI_DACRATE` clock. Two closed
  cadences exist:
  1. `Legacy33600`, the default: 33,600 instructions per field (2,016,000 per
     second), the only rate V1 receipts have ever used.
  2. `Realistic250k`: 250,000 instructions per field (15,000,000 per second).
     It needs a V2 receipt, which names it, and the selector reaches it only after
     every legacy rung. The menu schedules use this same rate.
  Neither number is a measurement, and neither is used outside capture.
- **Sources.** `TvType::nominal_field_cycles` gives 1,562,500 CPU cycles per
  NTSC field at 93.75 MHz. A field of 33,600 instructions therefore assumes
  about 46 cycles per instruction and one of 250,000 about 6. No allowed source
  gives an average cost per retired instruction for a boot, which mixes cache
  misses, device stalls and idle loops, so neither figure can be derived.
- **Alternatives.** Run capture on the runtime's cycle model, which would make
  every receipt depend on timing coefficients that are themselves assumptions
  (entries 29 and 60). Replace the legacy rate, which would change every
  existing V1 receipt. Make the rate a free parameter, which a receipt could
  then tune per ROM.
- **Limit.** A capture is the code one deterministic run loaded, not a claim
  about when hardware would have loaded it. A boot whose per-field or
  per-buffer interrupt work costs more instructions than a field or buffer
  lasts never returns to its main thread at that cadence, and the capture ends
  with nothing or with less code. That is a refusal or a smaller receipt, never
  a wrong one: admission replays the run at the receipt's cadence, and a
  receipt replayed at the other one fails with `RederivationMismatch`.
- **Affected ROMs.** Of 12 inputs run through the eight-rung selector with this
  change, `49c4494ce6ac` and `062d9d741a32` reach zero unsupported destinations
  only on the neutral `Realistic250k` rung, and `e1bc1ce2fe40` goes from 26 to
  1 there. `ddafa01182ae` captures no bank at either cadence, and
  `12cd9cde3c40` captures only words inside resident `boot`, which admission
  refuses at both. Three other inputs keep a legacy-rung receipt, their
  realistic rungs scoring no better or never being reached, and four controls
  that passed on legacy rungs keep byte-identical receipts.
- **Capture.** Count retired instructions between consecutive VI interrupts on
  hardware across a boot and its title screen, with and without a software
  audio mixer running, and report the distribution, not one mean.

## 70. When modeled graphics tasks complete during boot capture

- **Decision.** The opt-in `AsyncGraphicsV1` policy in
  `crates/fn64-discover-core/src/boot_capture/rsp_task_model.rs` gives SP and
  DP one stage each. A stage lasts one 256th of a capture VI field rounded
  up to whole instructions (132 or 977). SP starts on the launch store and
  DP starts at the first execution boundary that retires SP. Only graphics
  uses this timing. It leaves room for a short guest launch sequence to
  publish its bookkeeping before the completion receiver can preempt it.
- **Alternatives.** The original policy completes both stages on the store.
  Delaying just the interrupts still exposes completion to status polling.
  A single joint deadline cannot expose a finished SP with DP still pending.
- **Sources and limits.** The libultra manual sections `osSpTaskLoad`,
  `osSpTaskStartGo` and `osSetEventMesg` describe the launch and distinct
  events. The capture clock in entry 69 supplies no microcode cost. Equal
  stages and their duration are search parameters, with no hardware timing
  claim. The synthetic preempting-receiver test and private capture traces
  demonstrate the ordering difference.
- **Affected boots.** A DP receiver may run before the launcher publishes
  its busy flag under immediate completion. Only explicit asynchronous
  captures change. Replay binds this choice and guards live executable bytes.
- **Capture.** Record SP status and independently timestamp SP and DP
  interrupts relative to launch and VI on hardware across display-list
  sizes, including back-to-back submissions.

## 71. Register diagnostics and short transfers

- **PI.** The [register decoder](https://github.com/ares-emulator/ares/blob/e4500a5579214f1236e09016e2267b181cdbb859/ares/n64/pi/io.cpp)
  and [bus operations](https://github.com/ares-emulator/ares/blob/e4500a5579214f1236e09016e2267b181cdbb859/ares/n64/pi/bus.hpp)
  of the ISC reference expose one word at offsets 0x34 and 0x38.
  `PiDma` starts at zero and clears the sample on PI reset. PIO reads and
  accepted writes latch the word. DMA data blocks leave the last halfword
  replicated. The two ports ignore stores. Sampling never consumes the
  posted write or changes IO_BUSY, and expiry preserves the sample. Offset
  0x3c remains unassigned.
- **SI.** The [short packet description](https://n64brew.dev/wiki/Serial_Interface)
  describes selecting a PIF address by reading the mapped word. Both
  short ports read the current data. WR4B posts the supplied data using
  the same owner, boot control mask, busy bits, deadline and interrupt as
  a direct word store. RD4B samples the selected word synchronously without
  an interrupt. Overlap with another owner sets DMA_ERROR. Before the
  first selection the address is in the locked boot ROM. A completed
  full transfer leaves the last PIF RAM word selected.
- **Diagnostics.** [DPS span ports](https://n64brew.dev/wiki/Reality_Display_Processor/Interface)
  and [VI test ports](https://n64brew.dev/wiki/Video_Interface) address
  independent 128-word test arrays. Test mode gates data access. Disabled
  reads return zero and stores have no effect. Each four span words expose
  32, 32, 8 and 0 bits. No scanout or draw updates these arrays or the
  undocumented counters. For [SP IBIST](https://github.com/ares-emulator/ares/blob/e4500a5579214f1236e09016e2267b181cdbb859/ares/n64/rsp/io.cpp)
  and DPS TBIST we model a fault-free synchronous test. GO returns DONE,
  otherwise only CHECK is retained. The [MI map](https://n64brew.dev/wiki/MIPS_Interface)
  and DPC map above specify 16-byte and 32-byte register periods respectively.
  MI version is read-only. Save format 24 and simulation protocol 37 include
  the additional registers and test memories.
- **RDP.** The [raw command table](https://n64brew.dev/wiki/Reality_Display_Processor/Commands)
  and the [marker emitter](https://github.com/DragonMinded/libdragon/blob/e356bf3f56f7afbf7e5246329562f145965cfdfc/src/rdpq/rdpq_debug.c)
  identify masked 0x31 as a one-word no-op. Its payload is opaque.
  [Image setters](https://github.com/DragonMinded/libdragon/blob/e356bf3f56f7afbf7e5246329562f145965cfdfc/src/rdpq/rdpq.c)
  detach by binding 0x00800000. The raw decoder retains the 24-bit
  color and depth registers. Draws still check installed memory. Rejecting
  out-of-range draws remains a limitation compared with the reference
  renderer's handling of unbacked color writes.
- **Affected ROMs.** `84eec81df44d` samples PI during initialization.
  `d8c7b1fe252d` initializes detached targets. Diagnostic port and marker
  coverage comes from synthetic commands.
- **Alternatives and capture.** Reset could preserve PI data, short reads
  could complete asynchronously, and test memory could reflect active
  video traffic. On hardware, sample both PI ports across reset, PIO and
  each DMA direction. Record SI status, data and IRQ around short packets.
  Compare self-test flags and test buffers before and after a known draw
  and scanout. Record color, depth and DP events across detach and rebind.

## 72. DIV with a divisor that is not a sign-extended word

- **Decision** (`RecompContext::div_s32` in
  `crates/fn64-cpu-runtime/src/runtime/mod.rs`). When `rt` is a sign-extended
  32-bit word (`rt == (rt as i32) as i64 as u64`), `DIV` executes standard
  32-bit signed division (with the zero-divisor rule recorded under "Integer
  division by zero"). Otherwise, the divider takes `abs(rs as i32)`,
  conditionally negates the full 64-bit `rt` when bit 31 of `rt` is set,
  sign-extends that 64-bit value to 67 bits, and runs the 32-step
  non-restoring binary carry recurrence before applying the low-word operand
  signs and sign-extending both 32-bit results into `LO` and `HI`. Both the
  interpreter (`fn64-cpu-runtime`) and AOT codegen (`fn64-cpu-runtime-codegen`)
  share `RecompContext::div_s32`.
- **Sources.** The *VR4300 User's Manual* defines `DIV` only for sign-extended
  32-bit operands. MIT `nemu64-test` 3.0.0
  ([div.rs](https://github.com/thelemmy/nemu64-test/blob/c7fcb553/src/tests/arithmetic/div.rs),
  `DIVVR4300R22Quirk`) specifies the 67-bit conditionally negated divisor carry
  recurrence and 33 hardware vectors for VR4300 revision 2.2.
- **Alternatives.** Truncate `rt` to `i32` before dividing (fn64's prior
  behavior), which agrees for all sign-extended operands and fails all 26
  anomalous-divisor checks in `nemu64-test` `c7fcb553`.
- **Affected ROMs.** None known in retail; exercised by `nemu64-test` `c7fcb553`.
- **Capture.** Run `DIVVR4300R22Quirk` on VR4300 r2.2 silicon.

## 73. C-Up and C-Down on the Switch Online N64 pad

- **Decision** (`N64PadModel::layout` in
  `crates/fn64-shell/src/gamepad/n64_pads.rs`). On `057e:2019`, zero-based
  HID button 2 is C-Up and button 7 is C-Down on both Windows and macOS. This
  is host controller input, not N64 hardware behavior.
- **Sources.** The SDL_GameControllerDB rows shipped with gilrs 0.11.2
  disagree. SDL's `+righty` points down. The macOS row
  (`+righty:b7,-righty:b2`) and the Linux Bluetooth row with the same
  numbering (`050000007e0500001920000001000000`) make button 2 C-Up. The
  Windows row (`+righty:b2,-righty:b7`) makes it C-Down. Both systems number
  the buttons of the same HID report, so one order should hold on both.
- **Alternative.** Follow each system's own row, which swaps the two buttons
  on Windows.
- **Affected ROMs.** Any that read C-Up or C-Down.
- **Status.** Open. No physical Windows check has been made.
- **Capture.** On Windows, over Bluetooth and USB, press C-Up alone and then
  C-Down alone with the input overlay on. If the wrong one lights, swap the
  two indices for Windows only.
