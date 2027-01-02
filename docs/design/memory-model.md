# Memory model and RDRAM accessors

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§3).

## 3. Memory model

### rdram buffer ownership

Physical RDRAM is one stable 8 MiB allocation for the canonical typed-Rust
lane. A validated bootstrap/import transaction owns it before boot, admits
only typed ROM publications, binds the executable baseline to the exact ROM,
resolver, generation catalog, and watched-byte digest, then moves the sealed
allocation into `fn64-abi`'s `HostState` for the complete guest lifetime. The
initial publications become sequence zero of the executable-mutation journal;
there is no mutable slice or raw-pointer escape between validation and
installation. Bootstrap commit validates every initially resident,
unreserved direct-RDRAM static bank and every unreserved physical-code bank,
not only the entry bank. Generation shard banks are excluded from that
word-for-word pass because they are mutually exclusive alternatives; their
initial physical images instead pass a whole-catalog validator. Zero bytes are
an unloaded image; every nonzero image byte must be covered by at least one
complete exact catalog digest. The receipt binds the canonically ordered
matching generation IDs, and install revalidates them before taking ownership.
The ABI has a validator-owned move-only completion constructor for this exact
bootstrap evidence, and the boot harness now adds the selected-build exact-ten
outer prerequisite described above. The production row remains open until a
private series is actually run and the denominator consumes the intended
move-only outer authority; copied report data is never a substitute.

The generated-C compatibility lane still uses
`fn64-boot-harness::new_rdram(TvType)`, whose same stable allocation extends to
the legacy `0x2900_0000` sparse MMIO mirror because generated pointer macros
cannot be intercepted. That roughly 656 MiB compatibility extent is not N64
RDRAM and is not carried into the canonical block lane: typed-Rust loads and
stores route RCP MMIO through the registered hooks. `fn64-runtime::Rdram` owns
the corresponding layout in isolated core tests and runtime-only
configurations. Every consumer — `fn64-abi` shims, the executor, and render
task marshalling — borrows the one installed allocation; no consumer makes a
translated framebuffer/DMA copy and later treats it as RDRAM. Raw compatibility
boot rejects a canonical executable backing whose physical end exceeds the
supplied allocation before installing any live owner.

Local test runs use `scripts/guarded-cargo-test.zsh`; nextest runs use
`scripts/guarded-nextest.zsh`. Both combine single-job Cargo compilation with
serialized test execution, a sampled 4 GiB process-group ceiling, and a
sampled 40% system-free floor. `nextest -j1` serializes test processes but does
not serialize Cargo compilation, so the wrapper also fixes
`CARGO_BUILD_JOBS=1`. The guard owns one dedicated
macOS session until its exact PGID is empty, including surviving reparented
descendants, and signals only that group. These one-second observations are a
safety guard rather than an OS hard memory limit; transient overshoot remains
possible between samples. `cargo test -j1` alone does not serialize tests and
therefore is not the safe feedback loop for tests that own process RDRAM.

### The `MEM_*` accessor contract

`ABI-SURFACE.md` section (c) gives the exact, byte-cited semantics
(`refs/N64RecompSource` codegen, MIT, cited there) that any Rust-side
helper touching rdram from outside generated C (diagnostics, watch hooks,
save-state code) must reproduce exactly:

| Accessor | Width | Byte-lane XOR | Sign |
|---|---|---|---|
| `MEM_W` | i32 | none (word-aligned) | sign-extended |
| `MEM_H` | i16 | `offset ^ 2` | sign-extended |
| `MEM_B` | i8 | `offset ^ 3` | sign-extended |
| `MEM_HU` | u16 | `offset ^ 2` | zero-extended |
| `MEM_BU` | u8 | `offset ^ 3` | zero-extended |

The byte-lane XOR is real, load-bearing big-endian behavior (N64 MIPS is
big-endian; host RDRAM storage is native-endian by 32-bit word, so sub-word
access corrects the lane) — not a bug to "simplify away." The N64Recomp ABI
shape requires a little-endian host; `rdram.rs` rejects other targets at
compile time instead of pretending the native-endian dereferences plus XORs
are portable there.

`fn64-runtime` is the sole owner of the mapping:

- `RdramView` / `RdramViewMut` borrow a sized storage slice and accept only
  logical `RdramAddr`s. Host adapters, framebuffer conversion, diagnostics,
  and device bulk copies use these safe views.
- `RdramPtr` is the deliberately unsafe form for `_recomp` shims whose C ABI
  supplies a raw pointer but no length. It centralizes the same mapping while
  making the missing bounds proof explicit at construction/access.
- Owning `Rdram` methods delegate to the views; DMA, controller structs,
  audio PCM, both framebuffer capture paths, and the ReferenceBackend writer
  therefore exercise one implementation.

`fn64-abi`'s `rdram_view::ProcessRdram` closes the gap between the two: the
recompiled-code ABI hands each shim a raw base pointer and a separately-carried
length, and turning that pair into an `RdramView` was open-coded as
`RdramView::from_storage(unsafe { from_raw_parts(rdram, rdram_len) })` at 31
sites, each restating the same proof in prose. `ProcessRdram::new` is the one
`unsafe` constructor — it rejects a null base and a zero length — and its
`storage()` / `view()` / `storage_range()` accessors are safe, with
`storage_range` panicking rather than truncating when a range runs past the
registered length. It is deliberately read-only: 13 of the sites want a
`&mut [u8]`, whose exclusivity claim rests on the single-runnable-coroutine
property rather than on anything the type can check, so a `storage_mut` would
have had to stay `unsafe` while looking safe (task 4.7).

Historical guest reads copy the aligned storage span for the requested
epoch. The view over that copy starts at the aligned base, so the logical
read uses the offset within its first word and the original byte count.

`scripts/lint-rdram-layout.py` follows production modules from the configured
crate roots across feature choices, excluding test-only items. It checks
for manual address mapping and raw indexed or pointer writes outside
`rdram.rs`. Its fixtures include the flat framebuffer write and a production
write following an inline test module.

### `RdramAddr` newtype

```rust
/// An N64 vram/kseg0 address as MIPS code computes it -- i.e. a 32-bit
/// value that may arrive already sign-extended to 64 bits in a `gpr`
/// (recomp_context's register fields are uint64_t, per ABI-SURFACE.md
/// section (b): "gpr is uint64_t; MIPS registers r0..r31 are all 64-bit
/// even though most recompiled ops operate via ADD32/SUB32/S32 32-bit-
/// truncating wrappers"). Constructing one performs the SAME translation
/// math the generated MEM_* macros perform (section (c): subtract the
/// full 64-bit sign-extended KSEG0 base 0xFFFFFFFF80000000, not the naive
/// 32-bit 0x80000000) so a value arriving as either a plain 32-bit vram
/// or its 64-bit sign-extended gpr form lands on the identical rdram-
/// relative byte offset -- this ambiguity is exactly what a hand-rolled
/// `addr - 0x80000000` at a second call site would get wrong for half of
/// its inputs.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct RdramAddr(u32); // stored as the resolved rdram-relative byte offset

impl RdramAddr {
    pub fn from_gpr(reg: u64) -> Self { /* replicates MEM_* base math, tested against
                                            both a plain-32-bit and sign-extended-64-bit
                                            input per ABI-SURFACE.md (c) */ }
}
```

Every layout-aware RDRAM API in `fn64-runtime` takes `RdramAddr`, never a bare
`u32`/`u64`; only allocation sizing and raw-storage construction operate on
host integers/slices. This is the "types before audits" rule from `AGENTS.md`
applied directly: an invariant (correct KSEG0 translation) that could be
silently gotten wrong at any of dozens of call sites is instead computed once,
in one constructor, and every other call site's type signature makes bypassing it
impossible.

### First-class watch/diagnostic hooks

Rung 18/18b is the direct design brief here: the reference runtime's
`WCW_WATCH_ADDR` env-var hook was shown to be **misleading** on the exact
question fn64 needs diagnostics to answer reliably — "who wrote this rdram
address" — for two independently-confirmed reasons in that writeup:

1. **Attribution via `dladdr`/return-address unslide is unreliable under
   compiler inlining/tail-merging.** The rung's own cross-check found a
   watch hit reported as belonging to `func_800E6178` (an unrelated
   trig/waveform routine) that was "very likely an artifact of clang
   tail-merging many near-identical slow-path stubs into a shared block" —
   i.e. the reported call site was a real address, just not a meaningful
   one for "which logical function did this." The rung's own conclusion:
   "do not trust WCW_WATCH_ADDR's fn= naming at face value... without
   cross-checking against a real hw watchpoint."
2. **A watch armed at process start can't distinguish reused-address
   history from the event actually being investigated** — the same rdram
   address the rung cared about had been written earlier in boot, for an
   unrelated purpose, by a totally different function; an always-on watch
   conflates both.

fn64's diagnostic model is designed to make both of these non-issues,
in `fn64-runtime` (not bolted on later, and not env-var-gated production
code with debug-only side doors — per `AGENTS.md`'s "no silent shrugs" and
this crate's testability goal):

- **A global monotonic sequence counter**, incremented on every rdram
  mutation that flows through `Rdram::write_*` (i.e. every write any
  `fn64-abi` shim or the executor itself performs — there is exactly one
  write path per §3's "The `MEM_*` accessor contract", so there is exactly
one place to increment). Every
  watch/log record carries this sequence number, which turns "is this
  address's write history from the window I care about, or stale reuse
  from earlier in boot" (problem 2 above) into a trivial range filter on
  the log, not a late-arm-the-watchpoint dance done by hand in lldb each
  time.
- **Reliable attribution by construction, not by unslide-and-guess.** Every
  write that goes through `Rdram::write_*` is called from a specific,
  already-known Rust call site — the `fn64-abi` shim function, or the
  specific executor/scheduler method, that invoked it. A watch hook records
  that call site directly (a `&'static str` function name baked in at the
  call site, or `#[track_caller]`'s `Location`) — this is categorically
  different from the reference runtime's approach of reconstructing "which
  function was this" from a raw return address via `dladdr` after the fact,
  which is exactly the step clang's tail-merging was shown to corrupt.
  There is no unslide-and-bisect step for fn64's hook to get wrong, because
  the caller identity was never lost in the first place.
- **Late-arming as a first-class query, not an lldb incantation.** The
  rung's eventual ground truth came from "a hardware watchpoint... armed
  right after the conditional breakpoint on `osCreateMesgQueue(mq_==...)`
  fires, i.e. genuinely late-armed." fn64 exposes this as an ordinary API —
  `Rdram::watch(addr, from_sequence: Option<u64>)` — so "start watching this
  address, but only care about writes after event N" is a query against the
  sequence-numbered log, not a hand-run debugger recipe that has to be
  redone from scratch for the next investigation.

The renderer consumes one narrower typed event from that same write boundary:
`NonRdpWrite16` carries the canonical physical halfword and the exact value
after a CPU store commits. N64Recomp-generated C reaches it through the
build-wide `MEM_H` lvalue proxy, while typed-Rust output reaches it through
`Rdram::store_h`; KSEG0 and KSEG1 stores update the same visible physical
bytes before that event, and neither path suppresses a same-value assignment.
Word and unaligned-word stores publish one aligned four-byte range; SD/SDL/SDR
publish one eight-byte range only after both native words are coherent. The host
multiplexes Rust executable-region invalidation and renderer notification
without entering the executor. That `WriteObserver` remains notification-only;
the block lane installs a distinct `GuestWriteBoundaryObserver` whose typed
result marks a proven post-commit overlap with the live executable-region map.
The checked arbitrary-PC lane also exposes a thread-local `ReadObserver` for
exact-invocation dependency certificates. It reports successful physical-RDRAM
backing reads after translation, conservatively widening merge loads to their
aligned four- or eight-byte backing range. It excludes MMIO, failed accesses,
instruction fetches, host snapshots, and whole-function generated runners; it
is evidence for a bounded arbitrary-PC execution, not a lane-wide read trace.
Runners consume the mark only after the current straight instruction or full
branch/delay pair, so renderer observation neither chooses nor delays the
execution boundary. Programming Manual 15.5.6 is the behavioral source for
the renderer side only: only the documented 16-bit visible-LSB replication is
modeled here; byte and word stores remain range notifications without inferred
hidden-bit effects. A backend must explicitly return whether it applied a
Rust-owned sidecar, so native RT64's separate ownership cannot become a silent
parity claim. Raw RCP and PIF registers take words, bytes, halfwords and, in
an uncached SD, the upper word of a doubleword. Doubleword loads and partial
unaligned stores trap before any device side effect
(`docs/HARDWARE-AMBIGUITY.md`, 39).
