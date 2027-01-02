# Toolchain boundary and two-lane execution

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§1.0 and §1.1).

### 1.0 The outer boundary: fn64 owns its toolchain

The rules above govern crate-to-crate concerns. They say nothing about the
boundary between fn64 and everything outside it, and that omission has a
scar: a legacy sibling checkout (`aki-recomp`) became load-bearing without
violating a single written rule — it is not a crate, so dependency direction
never caught it; it is not C++, so the quarantine never caught it. It was
found 2026-07-17 and is being cut (ROADMAP Phase H). The rule that would have
prevented it:

**Everything needed to build and run fn64 lives in fn64, except a user's own
game content.** Exactly one class of input is legitimately out-of-tree — ROMs
and anything ROM-derived, which the no-game-content rule bars from git
forever. Everything else — recompiler configs, upstream MIT headers, tooling,
metadata — is either owned here, vendored here, or generated here.

Corollaries, each earned the hard way:

- **A path to another project is not a dependency mechanism.** If fn64 needs
  an artifact, vendor it, submodule it, or generate it. Reaching into a
  sibling working directory couples fn64 to one machine's layout and, worse,
  to another project's lifetime.
- **Out-of-tree inputs are named and declared, never defaulted to someone's
  home directory.** A default path that only resolves on the author's machine
  is a silent shrug: it works for exactly one person and fails or — worse —
  silently reads something stale for everyone else. (`native-emit.sh` did
  exactly this: it hashed a stale driver into a cache key when the repo-local
  and `CARGO_TARGET_DIR` copies diverged.)
- **Test/gate fixtures obey this too.** A gate whose inputs are compile-time
  `const` paths into a personal directory (`fn64-discover`'s `gate_*.rs`,
  ROADMAP H3) produces numbers exactly one person can reproduce. Unreproducible
  evidence is not evidence — see AGENTS.md's validation bars.

#### Private release execution is a typed authority boundary

Private admission and private execution are deliberately separate. Current
admission schema `fn64.private-input-admission.v7` validates local
ownership/provenance policy and content-addresses the
ROM, recompiled output, microcode pair, native host entry image, typed
program-build receipt, arguments, environment, fixed cycle, and expected
execution source. It also binds a retail-cartridge or public-homebrew class to
class-specific ROM provenance; the header cannot prove that class. Retained v6
manifests remain strictly read-only verifiable and cannot select v7's
F3DZEX2-characterization purpose or raw-window roles. The emitted
`fn64.private-release-run-contract.v3` is an
integrity wire, not a signature:
any caller can recompute a self-hash. Production runner APIs therefore accept
only an opaque `VerifiedPrivateReleaseRunContract`. Its loader runs the typed
in-process Rust policy over stable-captured bytes and replays the complete
v7/v6 manifest/readiness/receipt/contract mapping. Files are measured through
one no-follow descriptor or Windows handle, with object identity and metadata
checked before and after hashing and the path chain checked afterward. Python
remains a producer and differential oracle, not production loader authority. A
separate constructor
is confined by exact byte identities and typed fields to fn64's fixed non-game
`synthetic_mechanism` fixture and current test executable; arbitrary relabelled
input cannot authorize a capability.

The capability owns one exact-ten process series. It clears ambient
environment state, copies the verified native ELF/Mach-O/PE bytes to a
create-new executable beside the original, launches only that isolated stage,
sets the ROM and release tuple itself, derives ten event identities from an
OS-random nonce plus contract/child/ordinal/output context, validates each
durable report/journal pair before continuing, and persists a canonical
receipt only after all ten agree semantically. Script launchers and known
loader/interpreter/plugin injection variables are rejected. Input paths and
output directories remain private, non-symlink, and outside git (or explicitly
ignored).

The exact-stage boundary is local and single-owner: staged files are random,
create-new, read-only, and rehashed, but a malicious same-UID process capable
of chmod plus pathname replacement between verification and OS open/spawn is
outside scope. Renaming an external ancestor and restoring it with the same
identity remains outside the admission boundary as well.

Rehashing an admitted microcode or recompiled file proves only that it did not
change, not that the child consumed it. Admission schema v7 therefore requires
`fn64.release-program-build-receipt.v1` for `full_rom` and `combined`. The
receipt binds the exact child entry image and recomputes the declared execution
source from one typed lane: canonically labeled exact linked archives for a
native program, the generated typed-observed-function identity wire, or the
typed-block pack plus its expected live program identity. The private v3
contract binds the receipt itself, requires exactly one receipt lane input to
equal the admitted `recompiled` artifact, and requires both the declared and
recomputed source to equal the report source. The runner revalidates these
files before the series, before each child, after the final child, and during
retained-series verification. This is exact identity co-binding, not proof that
the child was compiled or linked from the lane inputs; that stronger claim
requires a trusted build/link record or external attestation.

Runtime task-start identity is separate from program-input identity. At the authoritative
graphics-task start, the ABI hashes the exact logical RDRAM bytes named by the
original task's microcode-data address and length and records that identity in
the same recognition event as the live 4 KiB IMEM digest and recognized
family. That family comes only from the selected backend's exact text/data-pair
catalog; text-only HLE recognition cannot populate release evidence. Overlay
recognition pairs each replacement IMEM generation with that
same original data identity; a yielded resume never promotes the rewritten
yield-buffer pointer to admitted microcode data. One typed lifecycle permits
`Running -> ResumeAuthorized -> ResumeLoaded -> Running`; ordinary completion
retires `Running`, and each authorization is load-consumed exactly once. Every production report in
the exact-ten series must contain at least one individual recognized event whose text SHA,
data length, and data SHA equal the admitted pair. Current report schema
`fn64.release-gate.v37` also freezes the install-once audio-task execution
policy and admits only execution of the live RSP image through `LleAccuracy`;
the
`fn64.rsp-rdp-observations.v2` wire bind those fields.

This mechanism makes a correctly formed production contract launchable; it is
not representative-ROM evidence by itself. Representative private NTSC
full-ROM exact-ten series for reference and RT64 LLE/post-VI completed under
schema v22 and were independently reverified locally on 2026-07-22. Both
series are historical under schema v37 and require regeneration. They bind
their then-current boundary-owned observations and the compiled unsupported-
instrumentation identity. A retained public synthetic identified-native XBUS
series binds the same denominator without acquiring private-ROM authority.
That series and its target-named fingerprint are schema-v28 historical
evidence and require v29 regeneration. Its
specialized runner operation exposes only a self-hashed receipt; repository
acceptance is instead anchored solely by the exact target-named macOS arm64
semantic fingerprint, including both build-produced archive hashes. Compiler,
SDK, or target drift fails closed until a separately reviewed golden exists.
Their combined incomplete matrix accepted all 30 reports, satisfied 12 of 162
requirements, and retained 150 explicit gaps. Self-hashed receipts are
retained integrity evidence, not transferable process attestation, and the
synthetic result cannot be promoted into private-ROM evidence.

Representative matrix verification preserves the same capability boundary.
Report-only matrix v5 verification never awards a ROM-class requirement from
the report's host-supplied label. Its private-series path accepts only an
opaque capability produced by jointly revalidating the policy-admitted v3
contract, exact-ten receipt, retained reports/journals, raw ROM, runner image,
and bound inputs. It exact-matches the v29 semantic report and ordered run-event
identities, and retains a canonical `fn64.verified-rom-class-authority.v1`
inside verified-matrix v18. The retained
self-hash proves canonical integrity, not signer identity or transferable
process provenance.

The current local 2026-07-22 v5 assessment jointly revalidated both private
representative series plus the public synthetic XBUS series as 30 reports and
retained the full 162-requirement denominator. It satisfied 12 assignments and
left 150 explicit; incomplete matrix verification did not discard or relabel
the missing requirements.

#### Save states exist on the GuestKernel catalog lane only

`fn64_abi::save_state` saves and restores a whole session, and
`fn64_session::save_states` stores it in four slots per ROM, at
`<data-dir>/fn64/states/<rom-digest>/slot-<1..4>.fn64state`, plus the Undo Load
history under `<data-dir>/fn64/states/<rom-digest>/undo/`. The desktop
app binds **F5** (save), **F9** (load) and the Couch Drawer's **Saves** tab.

It works because a GuestKernel session is one coroutine that parks in a catalog
runner between dispatch slices. The runner lends its CPU context and pending
exit to the host while it is parked (`save_state::park`), and every other input
to the next slice is in an owner the host can already reach. A load therefore
overwrites the state in place. It never saves or rebuilds a coroutine stack.

- **Refused, with a message:** host-kernel sessions, linked-C and whole-function
  builds, netplay, an attached Transfer Pak or Voice unit, and a crashed guest.
  Those keep guest progress in native stacks or in a peer. Lanes without
  save-state support display the reason in the drawer's Saves tab. The next
  section still applies to them.
- **Waits:** a save or load first steps the session, for at most two fields,
  until no RDP batch, interrupt delivery or private DMA is in flight. A
  suspended RSP phase is saved as it is, also one that stands still in a counted
  wait (format 13).
- **Determinism:** a save encodes the session and then continues from the
  encoded state, so both timelines start from the same machine. The
  `fn64-session` test `a_loaded_session_replays_120_fields_bit_for_bit` compares
  RDRAM, guest time and presented pixels at each of 120 fields, then the encoded
  state. It does so for the loaded session, a new session that loads the state,
  and a session that never saved. Host audio samples are not compared.
- **Files:** `fn64sta2` stores magic, format version, ROM digest, SHA-256 and
  length of the card metadata (timestamp, guest play time, and zlib-compressed
  160×120 RGBA thumbnail), then SHA-256 and zlib payload of the session state,
  replaced atomically by rename so metadata scans never inflate RDRAM. Legacy
  `fn64stat` files without metadata can also carry the current state format.
  Format 3 adds RDP texture image and tile format tags 5–7. It retains
  format 2's FR=0 pairs in the two halves of each even physical FPR
  (see `FprFile` in `fn64-cpu-runtime`). Both envelopes reject formats 1
  and 2 without rewriting the file. The version applies only to session
  states. Cartridge saves and Controller Pak files are unchanged. Another ROM,
  another format or any damage is a typed error raised before the session
  changes. States do not cross format versions; raise
  `fn64_abi::save_state::FORMAT_VERSION` with any ABI encoding change.
  Each saved type can write its encoding out as text (`StateCodec::shape`). A
  test pins the whole text, renderer included, to the version number, so a new
  field, variant or tag fails until the version goes up.
  Format 4 records the accessory in each controller port. A Controller Pak that
  is not in its controller is not in the state. Format 6 stores COP0 Context,
  EPC and ErrorEPC in 64 bits, and adds LLAddr, PErr and the last value moved to
  COP0. Format 9 adds the COP2 latch. Format 10 has the whole 64-bit address where
  that is no sign-extended 32-bit one. Format 16 adds a pending RSP task's answer to a
  yield request and its FullSync. Format 17 adds how far a pending PI read has
  got: its start, its end, its bus timing and the bytes landed. Format 23
  records the 128-byte PI buffer because a later misaligned DMA can send its
  remaining bytes to SRAM. Simulation digest v10 includes the buffer. The
  pinned DeviceState v19 and v23 release formats omit it.
- **A state belongs to one cache model.** Formats 14 and 15 have the lines of the
  exact data and instruction caches, and play saves without them. Each kind of
  session refuses the other's states.
- **A state records an accessory swap at any point.** Format 5 adds, per port,
  whether the slot is empty for a swap (since when, and what goes in next),
  whether the game has yet to see the new accessory, and whether its motor is
  ready. Saving reads the port without identifying it, so the game still gets
  its one "changed" reply. While the slot is empty, the port counts as holding
  what goes in next: that decides which sessions can load the state and whether
  it carries the Controller Pak. A pak the player has swapped out stays the
  host's, with its newer bytes. After a load the host asks
  `AccessorySwap::unfinished` for a swap to continue; one that the load
  overtook reports `SwapStep::Superseded` and changes nothing.
- **A state carries the RDP drawing state.** Format 7 adds the last modes,
  scissor and image commands, which decide what a later draw costs
  (`docs/HARDWARE-AMBIGUITY.md` section 29), and the policy that charged for
  them. A state loads only under that policy.
- **A state belongs to one CPU clock.** Format 8 names the clock that made it
  (`TimingRevision::name`) and keeps the last executed word, on which the next
  word can stall under the issue clock. Saving alone used to drop that stall
  (#1087). Another clock's state is refused before the session changes. Older
  formats are refused as before; in-game saves are untouched. Online peers
  compare the cache tags and that word as well, on the issue clock only, so
  digests recorded on the block clock keep their value.
- **A state that can never fit is refused first.** `LoadableState::check` reads
  the clock, cache size, CPU registers and clock, RDRAM size, accessories, save
  chip and the format of the renderer's part (`renderer_state_format`; the
  reference renderer has none and takes no state). Load, Undo and Redo ask it
  before the guest runs on, a hook runs or a history entry gets another number,
  and again once the session has settled. The renderer reads the contents of its
  part only when the state is applied, because it may still be drawing. A
  rollback restore first decodes that part without the renderer
  (`renderer_state_check`), because it replaces a crashed CPU before it applies.
- **Another accessory is refused.** A state made with a Controller Pak in a port
  loads only where that port has one now, and the other way round; Rumble Pak,
  Transfer Pak and empty slots must match too. A controller that is unplugged on
  one side is the host's business unless the other side holds a Controller Pak.
  `LoadableState::check` covers this too. Format 22 includes the Rumble
  identification and motor latches and paused AI progress. These enter
  simulation digest v8. The pinned release evidence layouts retain their
  previous fields.
- **Player saves are never lost to Undo and Load.** A loaded state's in-game
  save (cartridge save and Controller Pak) becomes the active one and stays
  active after a restart. The in-game save it displaces stays in the history and
  can be reached with the Undo and Redo buttons, across any mix of Load, Undo,
  Redo, slot saves and restarts. Only the game itself, by saving in-game, can
  overwrite an in-game save.
- **What is a history entry:** a regular file (not a link) under
  `undo/{undo,redo}-<seq>.fn64state`, with a name the app writes, that decodes as
  a session of this ROM. That one definition decides what counts toward the
  newest 8, what proves a duplicate, what a `Load` moves, which buttons are
  offered and which number comes next. Anything else (another format version,
  damage, links, leading zeros, numbers above `u64::MAX / 2`) stays untouched
  under its name. Opening the history proves the newest entry of each stack and
  checks only the SHA-256 of the others, so launch does not inflate a long
  history. Until an older entry is first read, the step count can include one
  whose bytes are intact but do not decode.
- **Undo / Redo Load:** before any load applies, `UndoRing` captures the settled
  session (inside `restore_session`'s `before_apply` hook, after pending EEPROM
  writes commit), publishes it as an entry, then makes the `.pre-load.bak`
  backups of the port 1 Controller Pak and the cartridge save, and last reads the
  entry back. Both backups are written out before either replaces an older one,
  a file whose name differs from a backup's only in upper and lower case stops the
  load, as does a file that appeared or changed under a backup's name meanwhile, the
  pak file is checked once more after both, and the older ones come back if
  anything later stops the load. Until the load is settled an older backup is named
  `<backup>.kept-<n>`. It keeps that name if it cannot come back, which the log
  says, or if fn64 crashes, and nothing in fn64 removes it later. A state without
  a pak leaves the pak file out of it. If safety capture, publishing, backup, that
  check or the restore fails, the new entry is removed and the backups and
  history are as they were; an entry that no longer holds what this load
  published is another program's file, and stays. A state for another accessory
  and a pak file that cannot be used are refused before the session settles, and
  looked at again before the backups. A load refused later than that may already
  have let the game run on for the few steps settling takes, and what it saved in
  them, or just before, is in the save files. `Undo` moves the
  replaced live state onto the redo stack; `Redo` steps forward symmetrically. A
  `Load` after an `Undo` deletes no redo entry: it renames them onto the undo
  stack just below the state it replaced, the one played last on top. The next
  `Undo` therefore returns to before the `Load`, and the one after it to the
  newest undone play.
- **When a restored entry is deleted:** only after the player's `.sav` and
  Controller Pak files, read back, hold exactly what it restored. If a file
  cannot be written after the restore, the state is still restored, the window
  warns until the save files hold the game's save, and the entry stays on disk
  and returns at the next start.
- **Entries that cannot load now:** `Undo` and `Redo` pass over an entry that is
  damaged or that this session cannot take (another save chip, renderer or controller accessory)
  to the next good one, with a player-visible notice. Passed-over entries leave
  the step count for this run and stay on disk. If none is left, the button goes
  away. Entries another fn64 version made are never offered; the Saves tab says
  how many are kept. In a match no save-state owner exists, and the ABI refuses
  to replace a session with netplay input installed.
- **History size:** each stack always keeps its newest 8 usable entries. An older
  entry is deleted only when another entry holds the same in-game save, both
  files are hashed again right before that one deletion, and this run stored the
  other one; an
  entry from an earlier run may come from a setup this session cannot restore.
  There is no limit: the history grows by one state file for each distinct
  displaced in-game save, plus duplicates from earlier runs until this run stores
  the same save. Each step reads at most two such older entries.
- **Files are never replaced:** entries are written to a staging file created
  exclusively, synced, then published with a hard link (`link` on Unix,
  `CreateHardLinkW` on Windows), which fails if the name is taken; a filesystem
  without hard links gets a synced copy into a file created with `O_EXCL` /
  `CREATE_NEW`. A rename links the new name, syncs the directory, hashes both
  names and then removes the old one, so a stop in between leaves both names and
  never none. After such a stop the next start offers those steps twice: a
  stopped renumbering of 3, 4, 5 can read 3, 4, 3, 4, 5. A `Load` that finds a
  name taken leaves that undone state on the redo stack. Directories are synced
  where the host can; Windows has no such call here.
- **One writer per game within a profile:** the app locks
  `states/<rom-digest>.lock` (`std::fs::File::try_lock`: `flock` on Unix,
  `LockFileEx` on Windows, following any symlinks on `states/` or
  `states/<rom-digest>` in non-confined profiles) before it opens slots or
  history, and holds it until it exits. The operating system releases it
  however the process ends. Two copies of different games on the same profile
  acquire independent locks and both save in-game saves and save states
  normally. A second copy of the same game opens and plays with Load, Undo,
  Redo and slot saves disabled; the Saves tab and each refused hotkey say why.
  If the first copy also holds that game's Controller Pak file, the second one
  plays without a Pak and says so. If the folder cannot be locked, save states
  are disabled too. A match takes no lock.
- **Other programs:** every deletion of a history file hashes the file, and the
  one that replaces it, right before; if either changed, nothing is deleted. The
  instant between that check and the deletion of the name stays open to a program
  that does not take the lock. That is accepted: closing it needs deletion by
  open handle, which Unix does not have.
- **Drawer:** the drawer offers Undo and/or Redo whenever the matching stack has
  entries, including at startup and after a slot save. Duplicate Load, Undo, and
  Redo requests are ignored while one transition is pending.
- **Drawer cards and live preview:** the Saves tab displays a live `"NOW"`
  preview above the four slot cards (empty, filled, loading, unavailable with
  reason). The preview downscales staged frames on the main thread with a box
  filter at most 2 Hz and only while the drawer is open on the Saves tab; with
  the drawer closed, zero thumbnail work runs.

#### Instruction-exact savestate transplant is NOT REPRESENTABLE on the function lanes (negative result, 2026-07-14)

This section covers the whole-function, host-kernel and linked-C lanes, and
importing another emulator's savestate. fn64's own save states, on the lane that
can represent them, are described above.

This is an architecture fact about those lanes' shape, kept here because the
code that discovered it has been deleted (see below) and a future session must
not re-derive it the expensive way — or, worse, re-add a mupen64plus savestate
parser believing it closes a gap. It does not. There is no gap; there is a
representability wall.

fn64 (like N64Recomp itself) compiles each MIPS function to one native
function. `SectionRegistry::resolve` (`fn64-runtime/src/overlay.rs`) matches
only a vram address that is an EXACT function-entry offset, **by design**:
`LOOKUP_FUNC`'s only real call shape is a whole-function indirect call.
A savestate's saved PC lands wherever an instruction happened to be
executing — essentially never exactly at a function's first instruction.

Therefore true instruction-exact transplant ("resume at PC") is **not merely
unimplemented — it is not representable by a recompiler-shaped runtime at
all**, without either:

- (a) sub-function-granularity call targets, which N64Recomp's own codegen
  does not produce; or
- (b) a bytecode/threaded-interpreter fallback for the remainder of the
  interrupted function.

The deleted code was honest about this rather than faking it: its
`resolve_entry_point` reported the ENCLOSING function (nearest registered
function whose vram range contains the resume PC) plus the offset into it,
rather than silently pretending an exact resume had happened. Starting the
enclosing function from its own top is a materially different — and for that
invocation, near-certainly incorrect — execution.

Consequence for the comparator lane (`docs/DESIGN.md` §4): the unit of comparison against a
reference runtime can only be a **checkpoint PC reached by whole-function
execution**, never a single MIPS instruction. `fn64-diff` is scoped to exactly
that comparison and nothing more.

This is a statement about the current function-granularity lane, not a permanent
limit on fn64. `UNIVERSAL-RUNTIME-PLAN.md` defines the bank-qualified
arbitrary-PC block lane that removes the representability wall. Until its U1
gate passes, resuming a foreign savestate remains unrepresentable and no tool
may claim otherwise. The working-tree sparse emitter now compiles a real digest-verified
N64 bank without decoding holes. `BlockProgram` atomically registers the owned
`CodeBank` with the generated callable and rechecks a sparse entry before
invocation; emitted code supplies the bank-bound registration helper. The live
executor now has an explicit `boot_thread0_block_program` lane that owns the
registered program for thread 0 and spawned OSThreads. Generated instruction
checkpoints suspend to the executor, which charges their instruction count to
virtual time and services device deadlines before another block can run. The
reset context may arrive with Status.FR set, but a libultra-created OSThread
enters from N64Recomp-generated `osCreateThread`'s fixed saved SR
`0x0000ff03`. The typed creation seam models the context-restore ERET as active
`0x0000ff01`, preserves only the admitted CU fields from its caller, and does
not leak bootstrap mode, vector, endian, FR, or interrupt-control fields. This
keeps paired-double construction and interrupt admission architectural. The
thread-0 boundary requires a canonical `fn64.boot-context.v1` value instead of
inventing a zeroed IPL3 handoff. That value binds the normalized ROM, complete
IPL3 digest, header-derived TV standard, and entry PC; restores all GPRs,
HI/LO, and modeled CP0 state; and seeds the executor's Count, Compare, and
captured IP7 latch before the coroutine exists. ROM, TV, and entry mismatches
fail loudly. `tools/mupen-trace/mupen_trace.c` creates the out-of-tree value
through the public black-box debugger boundary at the pause immediately before
the ROM-header entry executes. Its wire retains every raw CP0 slot, including
slots the runtime cannot yet execute. The producer is implemented and
syntax-checked. A timeout recovery race initially queued a second debugger step
between retirement and callback publication, losing a pre-window pause and
moving captured Count by 66 ticks. The producer now owns exactly one
outstanding step and traps on callback stall. Twenty consecutive CART-ID
black-box captures reached the same 5,079,153-instruction pre-window horizon
and were byte-identical. The private capture report retains both content
digests out of tree; this document does not freeze ungated digest literals. A
real fn64 first-entry comparison is
now wired at the generated-runner boundary: the captured CART-ID context matched
all GPRs, HI/LO, and every modeled CP0 field before instruction one. The sparse
resident pack's checked word access now routes aligned translated MMIO through
the same live device hook as the whole-function lane before testing RDRAM
backing, closing the SI-status fault at `0x80038268` / `0xffffffffa4800018`.
The CART-ID pack also proves `__osSiDeviceBusy` by its exact six-word semantic
body, records the unique matched address in the generated artifact, and gives
that address static host-call precedence through the typed adapter. An unknown
or ambiguous signature fails the build instead of becoming an address-only
override. A first differential target snapshot disproved the apparent TLB
frontier: three independent black-box runs reached `0x80036f10` after exactly
261,748 retired window instructions with `$t8 = 0xffffffff80048860`, while
fn64 had loaded `0x60880480`, its exact byte reversal. The block example had
copied flat big-endian ROM bytes directly into native-word RDRAM storage; it now
uses the same logical IPL3 DMA materialization as every other boot harness.
After that correction, ten consecutive fn64 runs first stopped identically at
the honest sparse-pack miss for newly created thread entry `0x800004d0`.
Scenario AOT admission now consumes at least three byte-identical,
normalized-ROM-bound black-box traces and unions their exact bank-generation
PCs with the statically proven sparse bank. This does not promote those PCs to
function-owner roots and does not claim scenario exhaustiveness. The public
debugger exposes a branch and its delay slot as one step, so the producer no
longer emits its former executed-PC exhaustiveness claim; pack admission reads
and adds each observed control word's architecturally inseparable delay slot
from the same normalized ROM mapping. Three regenerated traces were
byte-identical. For the bounded CART-ID trace, 1,929 distinct pause PCs plus 289
required delay-slot words produce a 90-span, 2,517-word bank, including
`0x800004d0`. The first ten consecutive fn64 runs passed that entry and stopped
at a separate runtime-behavior fault: a guest load at `0x8002a8d8` addressed
the cartridge window `0xffffffffb0000000`. The typed raw-word seam now maps
canonical KSEG0/KSEG1 PI-domain-1 address-2 reads to the same installed,
read-only ROM source used by PI DMA; noncanonical aliases remain rejected.
Ten consecutive corrected runs pass that access and stop identically at the
next runtime frontier, where VI scanout construction sees a partially
programmed register image (`H_START` decodes to `0..0`) at retrace. An
env-gated fn64 register trace proves these are raw guest writes rather than a
queued host `OSViMode`: the guest fills V timing and scales, leaves H_START
zero, then enables VI status. An independent public-debugger MMIO observation
records the same values and no H_START transition. Its status transition can
fall on either side of one adjacent debugger pause, so that diagnostic is not
an instruction-exact timing oracle. A zero H or V interval now remains an
inactive retained VI image; nonzero malformed intervals still trap. Ten
consecutive corrected runs pass the former VI assertion and stop identically
at the separate `present_render_backend: no render backend registered`
frontier, with no earlier `AotMiss`. The live dispatcher includes current
Status, Cause, EPC, and BadVAddr in a loud non-architectural gap; those fields
are diagnostic context, not a claim that the gap committed an exception.
The block example now registers the reference renderer and recompiles the
complete one-MiB IPL3-resident image: all 262,144 aligned words are present,
including words which decode to architectural RI behavior. A monolithic unit
produced roughly 267 MiB of Rust and exceeded the two-minute compile gate. The
pack therefore owns sixteen content-addressed 64 KiB bank crates. Each bank is
still one immutable generation, but its callable is statically partitioned
into sixteen 4 KiB subrunners; cross-subrunner control leaves through the
ordinary typed resolver and never decodes at runtime. This changed the full
`cargo check -j4` measurement to 62.67 seconds and the native debug build to
107.56 seconds; an unchanged rebuild took 0.06 seconds. The debug binary was
295 MiB. Three 400,000-step black-box traces, boot contexts, and completed
general-exception-vector captures were byte-identical. The CPU-produced
`0x80000180` preamble is a separate digest-checked generation rather than
being folded into the resident bank. Its four admitted words are compared
directly on each matching entry; only a mismatch hashes the live bytes to
produce the same expected/actual `AotMiss` digest evidence. This keeps image
identity fail-closed without paying SHA-256 setup on every exception.
The production pack no longer assumes that this is the only capturable vector
image. Each reproducible capture group is validated into a deterministic
external-AOT catalog: it must cover at least one of the six modeled exception
entries, its first observed fetch must be one of those entries, its range must
not overlap another capture or any immutable ROM-backed shard, and its
content-derived 64-bit bank ID must be collision-free. Generated lookup,
digest gates, runners, and `CodeBank` registration iterate that catalog. The
current evidence still owns only `0x80000180`; multi-image support is capacity
for future allowed captures, not a claim that the other five vectors closed.

Dense execution passed the former sparse-PC and renderer frontiers without an
`AotMiss`. It exposed two runtime-only harness defects: missing typed SRAM
registration, then eager RSP executable-write publication reborrowing the
live `BlockProgram` from inside its own AOT MMIO instruction. CART-ID now receives
an in-memory `SramBanked` device. RSP writes only mark the generated runner's
typed executable-write boundary; the outer live owner publishes after the
runner returns and releases its program borrow, before another guest
instruction executes. The apparent next destination at `0x800e1b90` was not
indirect: typed `jr`/`jalr` provenance identified the direct `jal` at
`0x80000884`. The active resident page made that target a preceding return's
delay-slot NOP under the first page-wide identity scheme. That scheme was the
bug: the capture's first `0x790` bytes are mutable data while the fetched
suffix beginning at `0x800e1b90` is byte-identical to resident ROM
`0xe2790..0xe3000`. Its `first_executed_pc` was caller-supplied, not observed.
The trace-derived page generation has been removed, and ordinary build
coverage now comes only from the complete resident image plus four
mechanically recovered overlay recipes. Dense generated runners, and the sparse
ones of a generated block program (#1148), verify the exact instruction word
immediately before execution. A non-likely control
transfer also verifies its delay word before any branch effect; a likely
branch verifies that word only on the taken path. Thus a neighboring data
write cannot retire valid code, while a changed fetched instruction returns
typed `ImageChanged` with zero retired instructions. The closed catalog then
matches complete ROM-recovered overlay candidates and retries the same PC
under the selected immutable bank. Unknown content remains a loud `AotMiss`,
with no runtime translation or interpreter fallback. Focused compile-and-run
gates cover mutable neighbors, changed instructions, annulled and taken likely
delays, shard-end lookahead, and cross-shard fallthrough. Corrected two-million-
and ten-million-step idle-boot runs execute resident AOT without an earlier
`AotMiss` or false image change, but neither requests a recovered gameplay
overlay. A deterministic controller scenario with an independent black-box
trace, followed by ten-run validation, remains outstanding. The block
harness's opt-in
`FN64_BLOCK_PC_TRACE` diagnostic requires that minimum budget and writes the
bank-qualified retired-PC stream reconstructed from typed runner-entry counts;
it does not instrument or alter generated instruction semantics. The companion
`FN64_BLOCK_HOST_TRACE` stream records typed host-call enter/exit anchors with
thread, target, resume, GPR, HI/LO, and modeled CP0 state so differential
normalization never guesses a substituted guest-function extent.
Both histories remain complete by default. The long-running exploratory
harness suppresses a history only when its corresponding trace environment
variable is absent, preventing tens of millions of diagnostic entries from
turning a bounded probe into unbounded memory growth. A digest-bound
controller schedule advances by successful per-port controller-read ordinal,
not instruction count. The current resident scenario reaches zero such reads,
so controller replay is implemented but cannot yet steer this timeline.

Later typed host discovery and timing work supersedes that resident-only
frontier. Public-manual structural recognizers now bind `osSetTimer` and the
four SP-task operations, controller initialization completes one operation,
and repeated VI H/V timing writes no longer reset the running beam epoch.
Ten consecutive current non-exploratory runs enter mechanically recovered
overlay generation `0x5DEA0D1723E94993` at step 19,523 and
`sim_time=13990253`, with a guarded peak of 134 MiB. The retained schedule is
still unused because no standard-controller read occurs. A 100,000-step
continuation completes overlay0 and services 130 audio tasks but submits no
graphics task and enters no later overlay generation; that post-overlay
application/graphics progression was the next runtime frontier at that point.
Created OSThreads now enter with the generated `osCreateThread` FR=0 contract,
which lets the current 65,000-step scenario submit fourteen graphics tasks.
Recognized graphics LLE is included in phase timing separately from its HLE
preflight. Native profiling showed its raw-DPC framebuffer commit dominated the
old run: the reference renderer therefore stores the fixed 8 MiB RDRAM hidden
coverage domain as a lazy 16 MiB packed dense sidecar rather than a hash map.
The standalone diagnostic harness applies `opt-level=2` only to that handwritten
renderer; generated shards retain their bounded low-memory profiles. The
measured executor window fell from 49.584 s to 16.592 s without changing the
step, simulation-time, device/task, or render-error observations.

The arbitrary-PC interpreter and generated banks check Status.CU2 before
any COP2 move, operation, branch or memory transfer. When clear, ExcCode 11
and Cause.CE = 2 identify Coprocessor Unusable. A fault in a delay slot keeps
the branch EPC and sets Cause.BD (NEC VR4300 User's Manual, p. 193).
Usable COP2 is one 64-bit register that the six COP2 moves share. Its loads and
stores remain unsupported.

A mapped branch at the end of a page can have a slot whose page raises a TLB
exception as the slot is fetched. The branch is the older instruction, so it
runs first: it writes its link, and an exception of its own replaces that of the
slot. A likely branch that is not taken annuls the slot, raises nothing and goes
on after it. The live lanes, mapped compiled units and wide code share
`step::branch_with_missing_slot` for this. Source: VR4300 User's Manual, 3.2.3
and chapter 16, and nemu64-test's `tlb/exceptions.rs`. A slot whose translated
address has no code or memory behind it still stops the turn without running the
branch.

Reserved words in a dense bank now emit the architectural RI
exception (ExcCode 10), including
precise EPC/BD in a delay slot, rather than failing Rust code generation. The
OoT Rust host can now explicitly select an out-of-tree generated pack source,
hash-bind and preflight its entry/runner identities, and install it without a
whole-function guest fallback. Missing pack input fails the build. The current
OoT `recompile_rom` generator still emits only the whole-function crate, so no
real OoT pack artifact exists to exercise that host path yet. Arbitrary-PC
codegen takes an explicit `LinkCallLowering` per image. `RuntimeResolved`,
for images run beside the runtime host catalog, makes every link call exit
`ResolveCall` (an in-bank one included), because the runtime, not the emitter,
owns host bindings. The block program's inner dispatch resolves that call
against the host functions installed with the program, then asks the live
program's `LateHostBindings` (a binding recognized after install, revalidated
exactly as the dynamic-mapped unified lane does), so a late binding wins there
too. When that revalidation moves the running-thread global, the call is
handed back to the unified loop instead, which publishes the handle before any
guest code runs. `Pinned` emits direct `HostCall` boundaries for a fixed host-JAL
set and direct transfers for other in-image calls. JALR always exits
`ResolveCall`. The live resolver types
those as either an installed host function or a bank-qualified guest target;
ordinary dense and sparse arms share one typed post-step boundary decision.
The emitted arm still owns the architectural operation, CP0 Random advance,
retirement count, and transfer. The shared helper only preserves the ordered
choice of a committed executable write before a local budget checkpoint; at
an artifact edge it drains a write but leaves transfer classification to the
generated arm. This removes repeated exit construction from generated HIR
without moving instruction semantics into the runtime. The helper is
deliberately non-inlined so LLVM cannot recreate that body at every generated
site. Its per-ordinary-instruction host call is an explicit runtime tradeoff:
source shrink alone is not a performance result, and retention requires both a
worst-shard compile/RSS comparison and an unchanged execution oracle with an
acceptable runtime measurement.

Only `jr` to an explicit return target finishes a thread. A spawned
OSThread uses the synthetic sentinel installed with its entry context.
Thread 0 uses the nonzero `$ra` in the validated header-handoff
`BootContext` for a return to IPL3/SP memory outside the game AOT pack.
Zero installs no return target. A jump to virtual address zero through any
register executes its delay slot and resolves a guest fetch. A `jalr`
to a return target still resolves a call (VR4300 User’s Manual, JR and JALR).
`BootContext v1` deliberately does not contain the 32-entry TLB, and restoring
it does not invent that state. Boot-TLB analysis therefore retains
`InitialTlbStateUnproven`: it correlates path-invariant indexed writes and
transfer-time EntryHi/ASID, uses the runtime's typed non-panicking diagnostic
translator, and intersects only independently proven physical backing. This
view remains diagnostic; it does not mint a `RomMapping` or alter cold ROM-only
authority. A disposable ares `b80f67d3` candidate capture reached the exact
header entry for the cold-panel reference-title and reference-title inputs, but each
successful-TLBWI/TLBWR-since-power mask was `0x00000000`. All 32
captured values therefore came from ares's zero-reset policy and cannot supply
hardware authority. Production translation still traps loudly on invalid
PageMask encodings and undefined multiple matches; fresh execution contexts on
boot thread 0 and spawned OSThreads call `initialize_invalid_tlb_entries()`,
parking all 32 invalid entries at distinct KSEG0 VPN2s (`0xffff_ffff_8000_0000 | (index << 13)`,
matching libultra `osUnmapTLBAll` / `K0BASE`) so unmapped KUSEG/KSEG2 accesses
raise `TlbFaultKind::Refill` and large `>= 16 KiB` KUSEG `0x0000_0000` mappings
never collide with unmapped slots.
`fn64-cpu-runtime` keeps the interpreter and `dynamic_mips` fallback behind the
`dev-interpreter` feature. The final WM host selects `production-aot`, which
implies `aot-runtime` and is compile-time incompatible with `dev-interpreter`;
its standalone workspace explicitly uses Cargo resolver 2 so build-tool
features remain separate from the linked target graph. Dense-pack manifests
disable default features and select `aot-runtime`. An admitted mapped
generation without a callable returns a named `MissingAotEntry`/`AotMiss`
fault. Before a precompiled generation catalog becomes live, every shard must
name an installed generated bank with exactly one matching contiguous range.
This prevents activation of a catalog-only bank from retrying an `UnknownBank`
without progress. The interpreter API is absent from the production build,
while development/oracle tests keep the default feature for differential
coverage.

The `static-micro-op.v1` format separates immutable instruction data from a
shared executor using one
canonical eight-byte record: expected raw word, an exhaustive stable opcode,
decoder-derived flags, and a zero reserved byte. The raw word remains the
live-image verification and operand authority; the opcode cannot silently
drift because its match covers every decoded `Instruction` variant without a
wildcard, including an explicit reserved-instruction tag. The codegen-side
artifact retains bank-qualified ordered span geometry and validates alignment,
overlap, counts, digest, records, truncation, and trailing bytes. Separate
source receipts bind the packer and the record mapping plus shared decoder;
the runtime owns the sole artifact parser and codegen validation delegates to
it.
Exporting that API still changes the codegen
crate's `lib.rs`, which the existing generated-emitter receipt hashes, so
prepared typed-Rust artifacts correctly invalidate once.

The experimental static-micro-op executor still cannot grant `production-aot`
authority. Every admitted non-control word now enters the lane-neutral
`execute_straight_word` kernel using the exact raw word; the kernel decodes
that word internally, so a caller cannot pair one verified word with another
decoded operation. BEQ/BEQL control pairs and their narrow delay slice remain
local to this executor; other control-shaped words fail loudly.

The dense-runner differential compares the exact `BlockRun`, complete
`RecompContextEvidenceSnapshotV1`, full RDRAM, and ordered MMIO events. Its
fixtures cover straight integer, memory, executable-write, direct-MMIO,
mapped/TLB data-alias, COP0 Random/Count, ERET, COP1, prior-retirement fault,
live-word mismatch, branch-likely annulment, and V2 lookahead behavior. This
proves integration equivalence between the two runners, not an independent ISA
oracle: both intentionally share semantic/runtime helpers. Instruction
live-word verification still uses the direct-RDRAM dense helper, so mapped/TLB
instruction-fetch identity, the remaining control/delay families, and
host-call transfer boundaries remain promotion gates.

V1/V2 executor receipts remain frozen. V3 additionally binds `fpu.rs` and the
complete manifest/lib/decoder/execution/runtime/pack/executor/semantic source
set. Generated-runner runtime receipt V2 likewise adds `fpu.rs`; static
execution receipt V2 distinguishes `dynamic-mapped-runtime` from the broader
development interpreter.

A control-shaped record is not rejected merely because the preceding record
also has a delay slot. The second record remains a valid arbitrary direct entry;
only executing the first pair reaches the architecturally unpredictable nested
control, where the experimental executor returns its loud typed unsupported
boundary. Artifact admission still requires every control to have a delay
record. V2 closes the distinct package-boundary shape while preserving every
V1 API: a span header explicitly tags zero or one appended delay-only record.
The executor can reach it only from the final owned control, live-verifies it
at `end`, and excludes it from direct entry, owned instruction counts, and the
bank identity derived from owned words. This represents
`reference-title-block-overlay-3-shard-03`'s final branch at `0x80121b8c` and affine
lookahead at `0x80121b90` without turning the latter into owned code. The
content-silent V2 WM profile admits all 35 packages: 516,688 owned instructions
in 4,135,951 bytes; the 67-byte V1 delta is 35 one-byte span tags plus four
eight-byte lookahead records. Ten consecutive real-ROM profiles returned the
same package count, owned-instruction count, byte count, and inventory digest.

The authority-capable catalog lane is now separate from that legacy live
builder. `CatalogResolverInstallV1` consumes the canonical block program and
exact host-function inventory; its boot API accepts no resolver callback or
ambient host lookup. `CatalogGenerationInstallV1` additionally consumes a
closed generation inventory whose complete invalidation VA ranges are tiled by
explicit physical-RDRAM spans. The spans support noncontiguous page mappings,
are bounded by the 8 MiB device, and drive both physical-byte digest selection
and the executable-write denominator. Active generation ownership is resolved
before static code. An inactive owned target becomes a typed activation
boundary; generation shard banks are excluded from ordinary static fallback,
and an unclaimed static span may not intersect generation ownership. CPU and
host/DMA writes retire every active segment of each affected image before the
next resolution. The live evidence includes the complete immutable inventory,
backing map, current active segments, pending physical writes, and the
canonical executable-mutation journal. The recompiler boundary assigns every
write event one of the fixed eight writer channels; producer-less notification
is not an API. Device commits retain PI/SI/SP identity through `DmaMemory`.

The physically backed catalog also exposes a thread-local diagnostic observer
after a complete live physical-image digest has matched one admitted generation
and that generation has been published active. Its event records the requested
PC, selected generation and entry, matched image digest, whether publication
was new, and retired generations. Failed and compatibility/unbacked activation
paths emit nothing. The callback runs after publication and must not panic or
recursively activate through ambient host state. This is trace-local runtime
observability, not a durable receipt: it neither binds a catalog definition nor
proves static reachability, catalog completeness, unobserved paths, or writer
closure. Any retained diagnostic must join it to the installed catalog's
canonical-definition identity. Runner entry remains a separate later event.

The compatibility resolver constructor still accepts an arbitrary
`HostFunctionCatalogV1`, but its evidence is explicitly non-authoritative.
The authority-capable constructor instead consumes an opaque ABI-issued host
catalog: callers provide only aligned guest target PCs plus stable named shim
IDs, while fn64-abi privately selects the safe-Rust callable and a conservative
writer-effect declaration. Its receipt hash is bound into both resolver and
writer-program model identity. This semantic addition advances those evidence
domains to `fn64.catalog-resolver-install.v2` and
`fn64.canonical-writer-program-model.v2`; retained V1 names describe the old
target-only model. A caller-supplied function pointer or effect
label cannot manufacture that authority. This is a prerequisite for, not a
claim of, SI or any other non-bootstrap writer-channel completion.

Unified dispatch probes transfer targets for static ownership before entering
or extending a dynamic block. Alignment and generation ownership take precedence.
For unowned targets, the sorted virtual span index rules out addresses below
its first start or at or above its final prefix maximum end. Inside those bounds,
sparse admission, source-bank preference and ambiguity checks still apply.
The probe returns an empty result for an ordinary miss. Strict resolvers retain
the source bank and address in their faults. See
`crates/fn64-cpu-runtime/src/execution/catalog_v1.rs`,
`crates/fn64-cpu-runtime/src/execution/program.rs` and
`crates/fn64-abi/src/recompiled/runners.rs`.

During dynamic dispatch, `DynamicMappedUnitCatalogV1::activate_and_run_basic_block_view`
borrows the decoded instructions from the catalog slab for one turn. The ABI
records each admitted physical word and bank on the first activation of a
slot and checks the same sequence on reuse. The borrow ends before write
reconciliation or suspension. The owned `DynamicMappedBlockRunV1` APIs still
materialize the fixed array for callers that retain the result. Both paths
share live-word checks, delay-slot translation and execution. Sources:
`fn64-cpu-runtime/src/fetch.rs` and `fn64-abi/src/recompiled/{runners,live_program}.rs`.

A block that was verified once runs again without repeating its per-instruction
checks while two things hold. Its static answers (no static entry inside the
block, no reserved bank) hold for one source bank, entry address and
`StaticCatalogRevision`, which moves when the active generations change. Its
words hold for one `CodePageStamp`: the `Rdram` view they were read through, the
page's declared-write epoch, and a count of points where an undeclared writer
could have run. Epochs are per thread, so `Rdram` is not `Send`. The count matters
because `guest_write_token` sees only declarations, and renderer, HLE and
C-shim writers declare only watched ranges. `note_external_rdram_writer` moves
it at every MMIO hook call, new `Rdram` view, mutable backing borrow, renderer
or HLE publication, dispatch-slice entry and static turn.

A release build can reuse the direct-mapped block without fetching its first
word when `maps_kseg_directly` confirms the current kernel mapping and both
proofs match. The block must fit on one page and its end cannot depend on a
missing fetch. Mapped entries translate the first word live. A delay slot on
the next page is translated and compared every time. Debug builds retain the
full checks. On the block clock an ordinary BEQ or BNE with a register-only
slot can use the same register executor as straight instructions. It samples
the predicate before the slot and leaves a self-pause to the Yield path.
Direct word loads still publish read observations. See `fetch.rs`,
`semantic/mod.rs` and `runtime/host.rs` in `fn64-cpu-runtime`.

The catalog holds at most 131,072 units. It grows with every distinct word
sequence and with every address a slice resumes at inside a block, so a long
session fills it even when its code never changes. Admitting a unit to a full
catalog evicts every unit first, together with its proofs. Bank, identity,
decoding and stalls are functions of the live words, so a unit admitted again is
the same unit. A refused admission evicts nothing. Unit ids are reused after an
eviction, so telemetry finds its aggregate by identity and uses the id only as a
hint. A session that never fills the catalog never evicts.

Per-block execution telemetry is off unless the session calls
`set_dynamic_mapped_execution_telemetry_enabled`; reading it while it is off
panics.

#### Post-DMA / post-decompression dynamic host-binding recognition (`dynamic-mapped-runtime`)

Compressed-code titles whose 1 MiB IPL3 boot bank contains only a loader and
core OS primitives (while `osSpTask*` or other libultra routines live in a
post-boot decompressed `"code"` segment) require recognizing libultra host
bindings on newly installed RDRAM generations before those routines execute.
Under `fn64-abi`'s `dynamic-mapped-runtime` feature:

- **Code-channel dirty-line tracking.** When a caller installs a
  `DynamicHostBindingRecognizerV1` via
  `install_dynamic_host_binding_recognizer_v1` (before guest execution starts),
  `fn64-abi` arms a thread-local 64-byte dirty-line bitmap (`[u64; 2048]`, 16
  KiB across 8 MiB RDRAM; disarmed runs pay only a single `Cell<bool>` check).
  Only code-producing writer channels (`CpuInstructionStore`, `PiDma`,
  `HostAbi`, `BootstrapOrImport`) mark lines dirty; `RdpRenderer`,
  `RspExecutionOrHleWriteback`, `SiDma`, and `SpDma` are ignored so
  framebuffer, audio, and controller device DMA does not trigger rescans
  (`CpuInstructionStore` still covers CPU data stores, so a boot-time bulk
  RDRAM clear produces one wide initial scan before settling).
- **Pre-execution generation scan and eviction.** When unified dispatch first
  reaches a dirty line through KSEG0 or a TLB-mapped VA, or reaches an active dynamic binding whose
  primary, auxiliary, or transitive-dependency backing words mutated — it
  expands across contiguous dirty 4 KiB pages into `[physical_start,
  physical_end)`, evicts mutated dynamic bindings (cascading transitively to
  dependent bindings), clears the scanned dirty pages, re-arms the entry line
  of any evicted binding lying outside the scanned span so bindings are never
  permanently dropped, and invokes `DynamicHostBindingRecognizerV1::recognize`
  on a read-only big-endian word snapshot plus all currently active static and
  dynamic `AbiHostShimBindingV1`s before the target instruction executes.
- **TLB-mapped generations.** A game loaded after boot often runs at a
  TLB-mapped VA. The scan is clamped to the pages around the target that the
  TLB maps at the target's own VA-to-PA offset, inside the target's segment,
  so the recognizer sees one linear VA window (`va_start`). The TLB is
  CPU-wide: each coroutine's `RsContext` loads the shared copy before a
  dispatch slice and after every suspend whose resolution translates through
  it, and publishes only the entries its slice changed.
- **Physical identity.** A binding belongs to the routine, so bindings,
  their dependencies and recorded ambiguity candidates are keyed by physical
  entry, whatever VA found them. Before a scan, already-bound routines are
  handed to the recognizer at their VA in the scan's own mapping. A call
  resolves by the physical entry its VA translates to at that moment, and only
  while the bound code is still what that VA reaches: a mapped call must reach
  every page of the primary backing linearly in one segment, and every VA the
  routine itself reaches (an auxiliary callee, a dependency) must still
  translate where it did at binding time. A remapped or unmapped VA therefore
  reaches no stale binding; a TLB alias of a bound routine reaches the same
  shim. A TLB alias of a static boot binding must map the longest bound
  routine's span linearly. If a mapped host call is displaced while its
  thread is parked, the call runs the guest code now at that VA.
- **Earlier generations in the span.** When a scanned span still holds an
  already-bound routine (the boot loader's libultra next to the game's
  copy) and recognition is ambiguous, the adapter recognizes the ambiguous
  roles, and the roles anchored on them, again with bound entries masked
  out. Every other first-pass result stands, and first-pass matches at bound
  entries still report address conflicts. Call-chain `osRecvMesg` evidence
  never settles an ambiguity, since it does not recognize the body.
- **Running-thread global.** When a scan installs new `osGetThreadPri` or
  `osSetThreadPri` bindings, the adapter reports the running-thread global
  their bodies name (the two must agree), and the host mirror moves to it. A
  boot-discovered global at a TLB-mapped VA is installed once the TLB first
  maps it. Either way the running thread's handle is stored there, through
  the slice's own RDRAM borrow, before the next guest block runs. A TLB write
  that moves the global's page, or a scan that evicts the routines that named
  it without binding new ones, traps instead of mirroring into what may now
  be data. HostKernel drivers (`corpus-reel`, `stage-d`) install the in-tree
  adapter at boot. The shared TLB carries entries only; `EntryHi`'s ASID and
  `Wired` stay per context, which is sound for the global (`G`) entries
  libultra's `osMapTLB` writes for ASID -1.
- **In-tree structural adapter.** `fn64-discover-core` (feature
  `dynamic-host-binding-adapter`) provides
  `DiscoverDynamicHostBindingRecognizer` over
  `recognize_dynamic_code_generation_host_bindings`, with exhaustive
  `HostBindingSymbol <-> AbiHostShimV1` mapping (zero silent drops), loud
  conflict escalation, routine-body-trimmed `backing_words`, secondary
  `auxiliary_backing_ranges` (raw EPI callee for `osEPiReadIo`/`osEPiWriteIo`),
  and explicit `depends_on_targets` (`osSpTaskLoad` for
  `osSpTaskStartGo`/`osSpTaskYield`, `osEPiWriteIo`/`osEPiReadIo` for FlashRAM
  command routines, and `osCreateMesgQueue`/`osEPiStartDma` for call-chain
  `osRecvMesg`).
- **Fail-closed invariants and evidence.** Immutable static boot-bank bindings
  in `CatalogResolverInstallV1` cannot be overridden (conflicts trap loudly).
  Ambiguous matches (2+ structural candidates) are never guessed and trap
  loudly if execution ever reaches a recorded candidate address (until that
  span is overwritten and cleanly rescanned). On resume of a checkpoint-parked
  `BlockExit::HostCall`, `fn64-abi` re-validates `vram` and transfers to guest
  code only when `vram` was genuinely evicted. Static writer/release authority
  remains rejected (`DynamicExecutionInstalled`). Bounded, pointer-free,
  SHA-256-receipted evidence is exposed under schema
  `fn64.dynamic-host-binding-evidence.v1`
  (`copy_dynamic_host_binding_evidence_v1`). Scan events record a mapped
  `va_start` and any running-thread global moved to, as `(vaddr, physical)`;
  the receipt hashes each only when present, so KSEG0 receipts that moved no
  global are unchanged.
- **Explicit boundaries.** Recognition covers RDRAM code reached through
  KSEG0 or the TLB; KSEG1 aliases are not scanned, and neither is the last
  page of KSEG3, whose window end does not fit in 32 bits. Matching static host bindings, dynamic host bindings
  intercept calls (`ResolveCall`, `ExecutableWriteResolveCall`, `HostCall`),
  not plain jumps (`ResolveTransfer` / tail-call `j`). Cross-generation
  asymmetry: `osSpTaskStartGo` and `osSpTaskYield` require `osSpTaskLoad` in
  the same scanned generation (helper targets are extracted from the scanned
  `osSpTaskLoad` body), whereas `osRecvMesg` and FlashRAM command routines can
  anchor against already-bound earlier generations.

Generated-runner source identity has a deliberately weaker boundary. The WM
Cargo build now hashes the exact checked-in root manifest/lock/build/adapter
sources, the shared shard build/lib sources and all 35 shard manifests. Each
linked bank binds its complete code words/geometry, generated composite-source
digest, subrunner count, and adapter role. `fn64-cpu-runtime-codegen` issues the
exact emitter-source receipt, while `fn64-cpu-runtime` separately issues the
linked execution/runtime receipt plus its feature receipt. That runtime
receipt includes `generated_support.rs`, the documented typed cold boundary
used by emitted runners for shared synchronous-fault construction and
retirement. The lower
`GeneratedRunnerSourceAttestationV2` binds that pointer-free projection while
explicitly treating the emitter identity as externally measured.
It is not callable semantics authority: safe Rust cannot prove that an opaque
function pointer from a separately compiled crate came from those source
bytes, and the public fields can be paired with another callable. Therefore
the generic and source-attested catalog constructors expose no receipt that SI
completion may consume. `fn64-release-harness` now owns the separate frozen Cargo
build and exact compiler-artifact selection. Its selected WM child has one
fixed identity argument which constructs the canonical block program without
installing devices or starting guest execution, emits one deny-unknown
protocol envelope sorted by bank, and exits. The envelope binds the exact
manifest/lock, measured source domains, source-attestation fields, production
feature receipt, and every runner's source/code/geometry/composition/role.
Only the parent verifier combines that child report with its selected binary
and source measurements to mint the move-only build capability; invoking the
child mode directly remains non-authoritative. The selected WM child now also
has a fixed Bootstrap/Import audit argument which branches immediately after
canonical boot has produced the ABI's move-only bootstrap completion receipt,
before controller, history, watchdog, or guest scheduling setup. It consumes
that receipt once and emits one nonce-bound, deny-unknown line containing a
pointer-free projection of sequence-zero bootstrap publication. The parent
uses the same bounded, environment-cleared launcher as the device audits,
revalidates the retained binary and private inputs around every launch, and
requires exactly ten distinct nonces with identical nonce-excluded semantics.
The resulting move-only outer series binds the selected build to the ABI
bootstrap receipt, ROM, resolver, generation catalog, journal root, and final
watched bytes. A direct ABI receipt has no denominator completion API; only a
verifier-owned writer-audit bundle can project this selected-build series.
Neither the child report nor copied series evidence is
authority, and no private exact-ten Bootstrap series has yet been run.

Generated arbitrary-PC runners also have an explicitly non-production
diagnostic seam for exact state capture. The
`diagnostic-targeted-checkpoint` feature inserts a check after each ordinary
straight instruction retires; its target and hit receipt are both an
`ExecutionKey`, so overlapping overlays cannot be confused by a bare virtual
PC. A committed executable write remains the earlier, stronger boundary. The
target persists across hits so a repeated event can be sampled, but every hit
must be consumed at the host boundary before the guest runs again. Control
transfers, delay slots, and cross-artifact edges are deliberately outside this
narrow mechanism.
Ordinary builds compile out the check, and an instrumented build reports
`production_aot = false` even if Cargo also enabled `production-aot`.

Captured CPU-produced executable images are immutable precompiled generations,
not initially resident static banks. The WM catalog registers every such image
and its direct-RDRAM physical backing before bootstrap validation. Zero bytes in
that reserved range therefore mean the future image has not yet been produced;
an ordinary unreserved static bank must still match its admitted words at
bootstrap. This keeps bootstrap validation, executable-write invalidation, and
later digest-selected activation on one generation mechanism.

To avoid rebuilding the very large generated runner once per channel, the
boot harness also exposes a move-only writer-audit session. It retains one
`VerifiedGeneratedRunnerBuildV1`, can independently run Bootstrap, SI, and SP
exact-ten series at most once each, preserves already-established evidence if
a later channel fails, and seals any nonempty subset into a non-cloneable
bundle. The bundle bitmap, common build/binary/private-input identities, each
nested series authority, cross-channel build/program identity, and canonical
writer-program model are hash-bound and revalidated. It exposes evidence but
never the selected path or staged private inputs. This is a runtime-audit and
profiling optimization; the bundle itself grants no denominator credit until
an explicit denominator API consumes the relevant move-only authority.
Existing consume-one-build SI/SP entry points remain compatibility wrappers
over the same borrowed-build implementations.

The private writer-audit CLI may publish fixed path-free progress at the
verified-build and channel-series boundaries. These wall-clock observations
are flushed for operator feedback and may be retained beside private
diagnostics, but they are neither serialized into nor hashed by any build,
series, bundle, denominator, or scorecard receipt. Losing the diagnostic
consumer cannot create, suppress, or alter authority; the exact-ten session
and its move-only bundle remain the only completion path.

Writer children may emit ordinary runtime diagnostics before their authority
envelope. Transport is source-bound by the v5 selected build, capped at 16 MiB
per stdout/stderr stream, and accepts exactly one expected protocol-prefixed
report of at most 1 MiB. Other report prefixes, zero reports, and duplicate
reports fail closed. Only the extracted line enters the unchanged strict
nonce/build-bound semantic parser; diagnostic bytes never enter authority.
Watchdog failures remain fixed at 600 seconds and retain only bounded private
tails plus exact byte counts and full-output digests.

The first complete v5 selected build finished in 854,608 ms. Its all-channel
session retained one exact-ten CPU series and a one-of-eight partial bundle.
Bootstrap run zero produced 8,214,477 diagnostic bytes before its report and
hit the former 1 MiB transport cap; Host ABI, PI, RDP renderer, RSP, SI, and SP
each hit the unchanged 600-second watchdog. No complete writer-audit or
scorecard receipt resulted, and those seven transport/liveness failures do not
establish seven semantic channel gaps.

The runtime issuer and selected-build verifier consume the same exported
`GENERATED_RUNNER_SOURCE_BINDING_DOMAIN_V2` constant. The verifier still
reconstructs every ordered field independently, but the protocol version is
not duplicated as a string literal: an earlier cold full build exposed that
the issuer had advanced to V2 while the verifier still hashed the V1 domain.
That drift now fails at compile-time name resolution or at the ordinary
field-level recomputation tests instead of after a private cold build.

SI completion additionally
requires the SI-specific channel constructor described below. The boot harness
now consumes the selected-build capability in a fixed SI child mode and
verifier-owned exact-ten series. Each launch receives a fresh nonce and only
the retained staged ROM, BootContext, and capture paths; the parent revalidates
those inputs and the binary around each watchdog-bounded launch, accepts one
content-silent report line, and requires all ten reports to be semantically
identical except for distinct nonces. The resulting move-only capability binds
the build authority, private-input and binary identities, program
model/resolver/catalog, sealed journal, watched state, and SI transition
receipt. No private series has yet been run, so no production denominator has
received SI credit. The writer denominator still accepts this move-only
capability through `complete_si`: it revalidates the series authority hash,
requires an exact canonical writer-program-model digest match and an open SI
row, and stores a private SI receipt bound to the series authority. The
selected-build writer-audit bundle is the atomic path when it represents SI
alongside Bootstrap and/or SP. Copied public reports or series evidence remain
inadmissible. The ABI supplies the
inner runtime-state prerequisite for that owner: a private validator
requires an ABI-issued host catalog, the production-AOT feature lane, retained
and balanced SI start/byte-commit/busy-clear/interrupt/notification
transitions including at least one PIF-to-RDRAM commit, no pending device or
ABI SI owner, and a sealed quiescent mutation journal whose expected bytes
still equal owned RDRAM. One successful take yields a move-only, non-serde
receipt bound to the exact writer-program model, resolver, host-catalog
receipt, terminal journal root, watched digest, and SI transition digest. It
deliberately carries no generated-build authority and no writer-denominator
API accepts it directly. The fixed verifier-owned child mode disables and
re-enables device-trace retention immediately before its bounded SI audit
window; otherwise an earlier unrelated PIF-to-RDRAM transaction could satisfy
the prerequisite's minimum exercised-path condition. The validator rejects a
non-monotonic `(cycle, sequence)` stream. It also retains the count of journal
declarations attributed to `SiDma`; that count may be zero because declarations
are clipped to executable backing and ordinary PIF controller buffers are not
code. Structural path totality must come from the typed gateway plus the
future selected-build series, never from observing an executable intersection.
That trait is sealed to runtime-owned implementations; the canonical ABI raw
allocation crosses it only through a call-scoped `ProcessDmaMemory` which
bounds the allocation, performs the canonical lane mapping, and invokes its
borrowed attribution callback after commit.
The SP-DMA channel now has the same ABI-local prerequisite boundary without
claiming channel completion. Its begin API first requires the canonical owned
bootstrap, ABI-issued host catalog, production-AOT lane, sealed/unpoisoned
journal, and no pending physical, attributed, host, child, device-SP, or
ABI-RSP work. It then clears and re-enables device-trace retention and returns
a move-only epoch token bound to the exact writer-program model. The take API
accepts only that live epoch, checks exact watched bytes, and validates the
public RSP guide's double-buffered lifecycle: `SpDmaStarted`, optional
`SpDmaQueued`, matching `SpDmaBytesCommitted`, immediate start of the exact
queued request before busy can clear, and terminal `SpDmaBusyCleared`, with at
least one `RspToRdram` commit. Raw SP DMA has no MI interrupt or OS
notification to invent; busy-clear is its terminal publication. The receipt
binds transition counts/digest, journal root, watched digest, resolver, build,
and host-catalog authority, is one-successful-take, and remains inadmissible to
the writer denominator. The selected WM runner now exposes a fixed SP child
mode which arms this typed epoch immediately before the same bounded canonical
guest/device scheduling loop used for the SI audit. Only SP DMA initiated by
the admitted guest can populate that fresh trace; the child retries transient
pending/no-transition/no-RSP-to-RDRAM states, but traps malformed transition
order or any other invariant failure. After the real writeback lifecycle and
all SP device/task/ABI owners drain, it consumes the ABI receipt once and emits
one nonce-bound deny-unknown report. The release-harness parent consumes the
selected-build capability and reuses SI's environment-cleared, staged-input,
bounded-output, watchdog, and pre/post-validation process mechanism. Ten
distinct OS-random nonces with identical nonce-excluded semantics mint a
move-only SP-series prerequisite. No private SP series has been run, and no
production denominator has received SP credit. The writer denominator still
accepts this move-only capability through `complete_sp`: it revalidates the SP
series authority hash, requires an exact canonical writer-program-model digest
match and an open SP row, and stores a private SP receipt bound to the series
authority. The selected-build writer-audit bundle is the atomic path when it
represents SP alongside Bootstrap and/or SI. Copied reports, copied series
evidence, and the ABI-local SP prerequisite remain inadmissible. This
ABI-owned epoch improves on the SI prerequisite's
current outer-verifier freshness obligation; SI is not silently reinterpreted
and still requires its selected child to clear/re-enable retention immediately
before its bounded audit. Provenance: public *RSP Programmer's Guide*, SP DMA
register and double-buffering descriptions, plus fn64's typed device trace.
The PI-DMA channel now has the same bounded ABI-local prerequisite, without an
outer selected-build series or denominator completion claim. Its begin API
requires the validated owned bootstrap, ABI-issued host catalog,
production-AOT lane, sealed quiescent journal, no active device request or
queued ABI completion owner, and a clear PI interrupt line. It then clears and
re-enables retained device history and returns a move-only, process-unique
epoch bound to the exact writer-program model. The take API accepts only that
live epoch, rejects either pending PI owner, rechecks the journal and watched
bytes, and validates each typed lifecycle in order: matching `PiDmaStarted`,
`PiBytesCommitted`, `PiBusyCleared`, PI interrupt publication when the line was
not already asserted, and matching `NotificationReady(PiDmaComplete)`. The
validator also tracks interrupt acknowledgements, so a serialized request may
correctly complete without a second raise event while the first interrupt
remains asserted; no missing transition is invented. At least one
device-to-RDRAM commit is mandatory. The one-successful-take, non-serializable
receipt binds the transition counts/digest, terminal journal root, watched
digest, resolver, production feature receipt, ABI host catalog, and writer
program model. A data-only DMA can exercise the typed producer while its
executable-clipped journal declaration count remains zero. Copied evidence is
not authority, and no selected-child PI exact-ten series or production PI
credit exists yet. Provenance: public libultra PI manager/DMA documentation,
public PI register behavior, and fn64's typed device trace.
The RSP-execution/HLE-writeback channel has a path-total ABI-local prerequisite
over the installed production policies. Interpreter publications append exact
physical half-open ranges and their `RspInterpreterOwner` (task address plus
admission generation, or a generation-bearing raw kick). The translated-audio
HLE callback runs inside the canonical nested writer and classifies its BREAK
result before publishing trace success. A successful callback binds its exact
owner and every resulting executable-journal sequence; a non-BREAK callback
records its sequences as rejected and permanently invalidates that epoch, so a
caught unwind cannot let a later audit absorb speculative executable changes.
Empty successful callbacks remain visible as typed lifecycle boundaries but do
not satisfy the receipt's writeback requirement. Duplicate, missing, wrong-
channel, or rejected sequences fail closed. A process-unique move-only epoch
supersedes all earlier observations. Successful take requires a production-AOT
canonical owner, validated bootstrap and ABI host catalog, sealed journal and
matching watched bytes, no device task, loaded/yielded lineage, interpreter
owner, HLE continuation, host transaction, child writer, or pending executable
write. The one-take receipt binds those authorities, the RSP journal-declaration
count, exact interpreter ranges, and exact translated-HLE publication sequence.
Graphics optimized HLE writes belong to the separately audited RDP-renderer
channel. The verified-audio transactional adapter remains test-only and is not
an installed production policy or a trace source; no receipt claims otherwise.
The selected runner now chooses graphics `LleAccuracy` for its RSP audit,
arms a fresh epoch immediately before guest/device scheduling, and retries
only live device/ABI ownership or the absence of a typed writeback. Its strict
nonce-bound report projects the ABI receipt and recomputes the production
build, program model, catalog, journal, watched image, and trace identities.
Ten distinct nonces with identical nonce-excluded semantics mint a move-only
series and an RSP bit in the one-build audit bundle. A data-only interpreter
writeback may exercise the typed producer while the executable-clipped journal
count remains zero; copied report bytes are not authority. This remains
structural: no private ten-run RSP series has executed, and the selected WM
scenario exercises the interpreter policy rather than independently exercising
the translated-audio callback.
Provenance: public *RSP Programmer's Guide* task/DRAM-DMA protocol and fn64's
typed interpreter-owner and mutation-journal machinery.
The CPU-instruction-store channel now has a corresponding ABI-local fresh
window, but not an outer selected-build series. Its begin API requires the
validated owned bootstrap, ABI-issued host catalog, production-AOT lane, and a
sealed, unpoisoned, quiescent mutation owner. The move-only epoch is
process-unique and bound to the exact writer-program model; arming a new epoch
supersedes the old one. While armed, the existing post-commit typed RDRAM store
observer retains each CPU physical range in order. Successful take requires at
least one valid in-RDRAM store, a second quiescent boundary, unchanged watched
bytes, and a self-consistent canonical journal, then consumes the sole live
epoch and returns a non-serializable receipt binding the trace digest, journal,
resolver, feature receipt, ABI host catalog, and writer-program model. A CPU
store outside executable backing legitimately exercises the typed path while
adding no clipped journal declaration. The exported notification gateway also
serves generated-C adapters, so this inner receipt deliberately does not prove
which separately compiled body caused the store. No selected WM child,
exact-ten build-owned series, writer-audit bundle projection, private run, or
denominator completion exists for this channel yet. Provenance: MIPS III store
semantics, fn64's typed `Rdram` store gateways, and the canonical mutation
journal described above.
The Host-ABI channel now carries its ABI-local fresh transaction prerequisite
through a selected-build series, but has no production completion claim. Its
begin API requires the
validated owned bootstrap, production-AOT lane, ABI-issued stable-shim
catalog, and a sealed, unpoisoned, quiescent mutation owner. A process-unique,
move-only epoch arms tracing inside that exact owner. Each subsequent
catalog-owned host call retains its target, resume key, thread, per-thread
LIFO begin/finish lifecycle, ordering boundaries, and the exact HostAbi
journal sequences committed at those boundaries. Successful take requires a
balanced lifecycle, a second quiescent watched-byte check, and at least one
actual executable-journal commit attributed to `HostAbi`; merely invoking a
shim whose conservative effect set says it *may* write cannot satisfy the
writer prerequisite. The non-serializable receipt binds the fresh lifecycle
digest, initial and terminal journal positions, journal root, watched digest,
resolver, feature receipt, ABI host catalog, and writer program model. A
replacement epoch supersedes the prior token, and one successful take consumes
the sole authority. Compatibility catalogs remain executable but are
deliberately inadmissible because caller-supplied raw function pointers do not
prove stable-shim identity or total writer effects. The selected runner arms
this epoch immediately before guest scheduling and must exercise a real
HostAbi executable write through the enumerated ABI catalog. Its strict
nonce-bound report is recomputed by the parent, and ten distinct, semantically
identical launches become one move-only series that can join the one-build
audit bundle. This remains structural evidence: no private ten-run series has
been executed, and model-total coverage of all mutable host surfaces remains
required for production denominator credit. Provenance: fn64's
canonical host transaction and executable mutation journal described below;
no reference-runtime implementation was consulted.
Canonical renderer task calls and validated raw-DPC shadow publications are
similarly bracketed by an executable-only preimage. Changed logical physical
bytes are coalesced and reported as `RdpRenderer` before the guest can resume;
ordinary framebuffer changes outside the executable union are not retained.
The channel now also has an ABI-local fresh publication prerequisite. A
process-unique move-only epoch is armed only while the canonical production-
AOT owner has no live RSP task, fabric DPC transaction, pending DP completion,
HLE continuation, loaded task, task lineage, interpreter owner, host frame, or
child writer. Successful HLE `Complete`/`Yielded`/`Continue` chunks and
fabric-committed raw-DPC transactions are the only lifecycle marks. A
`NeedsLle` preflight still traverses the mutation bracket, but it cannot count
as a renderer publication and any executable write invalidates the epoch. Take
requires a second
quiescent boundary, at least one marked publication, exact agreement between
the publication windows and every `RdpRenderer` journal sequence since arm,
and unchanged watched bytes. Its non-serializable receipt binds that trace,
the journal root and positions, final watched digest, resolver, ABI-issued host
catalog, feature receipt, and canonical writer model. The selected runner now
arms that epoch immediately before guest/device scheduling. Its child retries
only live task/device/renderer quiescence and `NoRendererPublications`; an
invalid trace remains a loud failure, so a `NeedsLle` preflight cannot be
relabelled as a publication. The strict nonce-bound report additionally
requires at least one actual `RdpRenderer` executable-journal entry and
declaration; a committed framebuffer-only publication is insufficient. The
parent recomputes the ABI receipt, selected build and program identities, then
requires ten distinct nonces with byte-identical nonce-excluded semantics
before minting a move-only series. That series can join the same one-build
audit bundle as the other represented channels. This remains structural
evidence: no private ten-run RDP series has been executed and model-total
renderer coverage remains open.
Catalog-owned host calls form per-guest-thread LIFO parent transactions. The
owner commits the current `HostAbi` prefix before coroutine suspension and
before every synchronous RSP/RDP child enters, commits each child batch
immediately, retains the parent frame across a yield, and commits the residual
`HostAbi` suffix when the host call returns. The hash-chained batches therefore
preserve `HostAbi -> child/device -> HostAbi` execution order even when every
writer changes the same executable byte. Open frames and pending writes are
transient quiescence diagnostics, not part of the committed journal root.
This closes that attribution interleaving only for the enumerated canonical
gateways. Compatibility raw-pointer APIs, other noncanonical callers,
model-total coverage, and the selected-build completion authority remain
structural channel-closure blockers. Provenance is fn64's canonical mutation
journal, fabric-owned DPC transaction, and public `RenderBackend` commit
contract; no reference-runtime implementation was consulted.
Bootstrap/Import's ABI receipt is only an inner prerequisite. A move-only
verifier-owned selected-build bundle may retain Bootstrap, CPU, HostAbi, PI,
RDP-renderer, RSP-execution-writeback, SI, and SP series from one exact build.
All eight fixed writer channels now have a bundle projection. The current
denominator accepts the other seven; RSP denominator admission remains a
separate integration step. Those are structural authorities only: without the
private exact-ten runs, every corresponding production row remains open.

Stage B's ROM-independent build boundary is specified in
[`WM-PREPARED-SHARDS.md`](../WM-PREPARED-SHARDS.md). Its std-only per-shard
materializer and strict v2 synthetic format exist, but remain inactive: all 35
manifests still use the current shared ROM-driven build script. A future
activation uses the new one-shot producer, which shares the exact source
generator with that legacy build and atomically renames a complete synced tree
from outside the repository. Its explicit source identities remain claims.
The root manifest cross-binds all package sidecars and artifacts, while each
materializer watches only its package's stable sidecar and two sources; a
root-claim-only retry with byte-identical package files atomically replaces
only the authority manifest at the same root. This preserves every watched
path, but no zero-shard invalidation claim is made until Cargo compiler-artifact
evidence exists. Stable-root artifact reconciliation is likewise serialized:
an update marker makes materializers fail closed, changed sources commit before
their package sidecar, root authority commits last, and a same-target rerun
recovers an interrupted prefix. Concurrent producer/Cargo execution carries no
authority.
Generated-build v3 now implements that inactive cold authority: it owns the
frozen producer graph and staged binary, independently validates the exact
private projection, remeasures it across Cargo and the identity child, and
retains it in the move-only build capability. Its explicit
`legacy_with_prepared_candidate` mode keeps the selected binary's legacy Cargo
source attestation authoritative and does not claim that prepared sources were
compiled. The future `prepared_consumed` mode is derived only from an exact
all-35 manifest inventory and switches the source domain to
`prepared_build.rs` plus `materializer.rs`. Manifest claims and warm
materialization are not authority, and there is no fallback from the prepared
path to discovery/codegen because that would recreate the invalidation edge.
Real-ROM byte parity and guarded cold/warm activation benchmarks remain gates.

At first dispatch the owner snapshots the union of every generation's physical
backing, not only active code. After an attributed write it verifies that every
changed byte lies within a declared range, invalidates intersecting active
generations, and hash-chains the exact channel/ranges, before/after digest, and
retired identities. It byte-reconciles the expected backing again before every
dispatch, so a remaining raw-pointer escape traps before stale static code can
execute. This runtime reconciliation does not itself close the writer
denominator: raw mutation visibility must still be sealed structurally before
the seven remaining completion receipts can be minted. The older
callback/builder APIs remain executable for compatibility but cannot populate
this canonical evidence.

`ExecutableRegion` now owns one active immutable generation and atomically
retires the previous `CodeBank` plus runner on same-range replacement. The ABI
registers equal-length physical/virtual executable spans and observes typed CPU
stores, generated-C direct RDRAM stores, and device DMA writes through one
post-commit range seam. At the next host boundary it snapshots architectural
byte order, builds and publishes the replacement pair, retires the old pair,
and re-resolves interrupt, checkpoint, host-resume, and spawned-thread entries
through the active mapping before executing. The ordinary post-commit write
observer remains notification-only. A live program owner separately installs
the typed `GuestWriteBoundaryObserver`, which reports `ExecutableChanged` only
for a proven active-region overlap. Generated AOT and interpreted runners
consume that mark after one straight instruction or after the full indivisible
branch/delay pair. `BlockExit::ExecutableWrite` preserves source-bank lineage
and the resume PC; its resolve-call and fault variants carry unresolved targets
out of generation A so the live owner can publish B before resolving a call,
resume, or exception vector. Non-overlapping stores continue normally. The
project-owned contiguous/sparse runner, emitted/interpreted delay-slot,
deferred-continuation, and live stale-sentinel gates define this contract and
prevent A's post-store sentinel from running. Synchronous nested writer commits
triggered from inside translated execution (such as raw `SP_STATUS` RSP
execution under GuestKernel) scope the canonical generation-catalog borrow to
transfer resolution so nested invalidation can retire A without borrow
re-entrancy, and preserve any pending `ExecutableWrite` request while
translated dispatch is active so the runner still exits at its next
instruction boundary; external host-ABI flushes, device DMA drains, and
outermost dispatch exit discard serviced requests so they cannot leak into a
later turn. When dynamic mapped execution is enabled, static `ImageChanged`
exits and total generation misses (`AotMiss`, `NoGenerationMatched`, or
`UnmappedPc`) route through explicit generation activation or dynamic admission
and reject repeated zero-progress retries loudly with
`UnifiedCatalogNoProgress`. This is not a hardware-cache
claim. Cache tags, silicon self-modifying-code rules, page-granular ownership,
automatic executable detection, and a real translator/pack plus boot
registration remain open, so this does not make real-ROM transplant/resume
available by itself.

Dynamic blocks and guarded direct-mapped native turns use the same write
mark (`fn64-cpu-runtime`, `runtime/host.rs` and `turn.rs`). It captures both
declared writes and potential raw writers on the emulation thread. A device
callback can replace code even during a load without touching watched bytes.
After such a callback both lanes compare the entire unretired suffix, including
the delay slot, before continuing. A mismatch resumes at the first unretired
PC with the prefix already charged. Dynamic words keep their individual
physical addresses. Only declared writes alone permit a native page filter.
Registered live RDRAM has a thread owner, checked on view creation and at
DMA and nested publication boundaries. Scratch copies can travel to workers.
This guard does not establish ownership of a subsequent linked turn.

A dynamic cache hit must stop where a fresh decode would (`fetch.rs`).
The slab key describes only included words. Admission records a separate
end reason, refreshed even when the same key returns through L2. Included
pairs, terminating instructions, the 64-word limit and the page boundary
need no extra check. Static stops use the entry and catalog revision.
An excluded pair depends on its branch word on the entry page. A failed
lookahead retries the missing fetch, including live translation of a delay
slot, and checks that its branch still matches. A changed dependency sends
the block back through admission before any work is charged. This keeps
load-use stalls, Count offsets and budget cuts independent of cache history
across aliases, eviction, save load and undo.

The CPU timing revision in `fn64-runtime` selects the clock contract.
Play uses `block-v3`. Its native program, shard and driver hashes include
the timing suffix. App receipts without a timing field imply the original
`block` and require a rebuild. The `issue-v2` revision has separate keys.
Save format 18 records the data tags and dirty bits.

The target clock invariant for #1096 is that an extra slice end with
nothing due changes no guest-visible state. The ABI clock oracle compares
instruction observations under independent schedules. It also pins the
known exceptions under block timing so unrelated failures cannot satisfy
a generic expected failure. A Status or Cause write requests an interrupt
window only if an interrupt or held switch becomes deliverable.

The oracle's synthetic Status write ends a dynamic block. A preceding
load interlock then spends one unit of the remaining allowance before
the next block. A legacy dense turn can reach the same limit one instruction
later, splitting a load from its consumer. The missing stall at that
split explains the single-cycle difference even when no timer is written.
The test fixture crate emits both resident and fixed-turn code at build
time, using only synthetic words. It is a test dependency of the ABI.

Headless field recordings use `{"timing_stamp": {...}, "pads": [...]}`.
The live reader checks all four stamp fields before installing input. They
are the simulation protocol, timing revision, simulation policy digest and
`raw_file_key` (first 12 lowercase hex digits of the raw file SHA-256).
The normalized ROM digest stays separate. A protocol rise requires a new
recording. Headless policy binds the common boot in `fn64-session`, save
device and initial save digest, pak, kernel, entry diagnostics, timing and
native artifact when present. K10 and the linked shell stamp their records.
K10 writes the same identity on the first line of each field trace. A live
dynamic/native experiment compares the common policy before adding the
native artifact. Repeating one arm also checks its full policy.

Bare pad arrays remain diagnostic stimuli for nightly parity and performance.
Their records say `unstamped diagnostic input`. They cannot establish game
acceptance. The cohort keeps p95 and the diagnostic VI rate separately so
the ledger and reel leave full speed unknown. A replay crash still enters
the impact queue as a watch signature. Older records remain readable
for diagnosis and retain historical scores. They cannot match a current
stamp by omission.

With `--field-trace`, the K10 run record's `dynamic_readmissions` array
counts rejected same-physical-entry L1 candidates by their previous end
reason per pump. Cold entries and slot collisions are excluded. These
diagnostics stay outside the guest trace and simulation state.

Each block program allocates successor links on first use. A link caches the
runner and artifact for an admitted PC in one immutable bank. The bank ID
identifies its code generation. Links survive checkpoints, so a short visit
from dynamic code need not initialize a table. Retiring a generated bank or
taking a dispatcher-observed executable write exit clears all links. A live
image mismatch evicts the
entry that encountered it. Live runners still check the instruction words
on entry. With an overlay inventory the resolver always rechecks active
generation ownership. Without one, a link for the source bank proves the
usual same-bank preference. Calls first check installed and late host
bindings.

`BlockProgram::dispatch` therefore has two explicit exception ownership modes.
The ordinary API vectors architectural faults inside the guest program. The
live host-scheduled lane asks dispatch to expose faults to its owner instead.
For an `OSThread` registered through the typed host scheduler, that owner
commits precise CP0 exception state, optionally posts libultra's registered
BREAK/FAULT event, and parks the current coroutine. It must not execute the raw
guest exception dispatcher, because host-bound thread creation and queues make
the typed executor the sole scheduler authority.

The public libultra Functions Reference for `osGetThreadPri` and
`osSetThreadPri` defines a null argument as the current thread.
`discover_guest_thread_globals` requires a unique match for each routine.
It follows the setter's null-path load to the comparison and store at
`OSThread.priority` (+4), then checks the address against the getter.
A nearby run-queue load alone cannot identify the current thread.
Cold shell builds (`--features cold-host-lookup`) run this discovery over the
verified resident image, check four-byte alignment and direct KSEG0/KSEG1
containment within 8 MiB physical RDRAM, and install any verified address via
`set_guest_running_thread_global` on the `fn64-emu` thread right after
`boot_thread0_with_boot_context` succeeds and before the first guest step.
The scheduler then mirrors the selected `OSThread*` before each resume,
including a child thread's first resume. Assisted `RECOMP_RS_HOST_LOOKUP`
builds skip cold discovery and leave installation to the host harness.

In the canonical catalog lane this scheduler-owned publication is
reconciled, attributed to the HostAbi writer channel, invalidated, and committed
before the coroutine resumes. It is not represented as a catalog host-call
frame because no guest target/resume pair exists; the current host-call-only
completion receipt therefore remains open until a later schema admits this
distinct typed scheduler boundary.

RCP interrupt delivery has the same single-owner rule. Each executor retains
one immutable `KernelAuthority`: `HostKernel` keeps libultra event tables,
queues, and scheduling on the executor, while `GuestKernel` exposes MI/IP2 to
the guest exception vector. Block runners sample RCP interrupts only for the
guest-owned variant; CP0 timer/IP7 remains architectural CPU state in either
variant. A runner samples at slice start and again at the first instruction
boundary after an interrupt becomes takeable (VR4300 User's Manual 6.3:
Status.IE set, EXL and ERL clear, and IM unmasking a latched Cause.IP bit or
the live RCP line). ERET and MTC0 Status/Cause that open that gate, and a
modeled register store that raises the live RCP line, record an
interrupt-window request. A block runner checkpoints at the next instruction
when that continuation is proven inside its own code; otherwise it hands the
continuation back, and each dispatcher serves the request at the top of its
loop, before the next block of any kind runs (resolved transfer, guest call,
generation retry or dynamic fallback). The sample discards the request. The
live line is a probe fn64-abi installs beside the MMIO hooks under
`GuestKernel` only (`fn64_cpu_runtime::set_rcp_interrupt_line`): MI pending &
mask. It matters because a context's Cause.IP2 is a copy refreshed only at a
sample. Not covered: a host shim reached by a call runs before the sample (#414), the
whole-function boot has no block boundaries, and interrupt admission for
an IP7 match inside a slice still waits for the next slice start. Under `HostKernel`
the same gate releases a held thread switch. A thread that checkpoints with RCP
and timer interrupts both masked keeps the CPU over a higher priority readied
meanwhile (#411). While such a switch is held, an ERET or MTC0 Status/Cause that
leaves either interrupt admissible records the same interrupt-window request
(`fn64_cpu_runtime::set_held_thread_switch`, probing
`Executor::running_thread_outranked`). The checkpoint that serves it is
interruptible only if Status still admits an interrupt there. Without it, a
loop whose checkpoints all fall between `__osDisableInt` and `__osRestoreInt`
never let the readied thread run. Not covered: the gaps above, Status written
by the `osSetIntMask` and `__osSetSR` shims (they skip the gate), and a block
that reopens and masks again before the dispatcher's boundary, where the
checkpoint is still masked and the switch stays held. The two RCP routes cannot
run together. Hosts may opt into
`GuestKernel` before boot via `fn64_abi::configure_kernel_authority`
(`Executor::set_kernel_authority_before_boot`), which preserves pre-boot
peripheral and trace configuration while trapping loudly if any control state
or VI retrace event registration is already active. Under `GuestKernel`, host
event registrations (`osSetEventMesg` and `osViSetEvent`) trap loudly so no
host waiter can be stranded, raw-hardware PI, VI, AI, SI (`ProcessRdram`), and
SP/DP completions raise their MI interrupt bits without injecting host
`OsEvent` queue messages, and managed host-shim deliveries (`DirectPost`,
`PendingSiCompletionOwner::OsEvent` and `PfsIsPlug`) continue to trap loudly.
`fn64-shell` still defaults to `HostKernel` while the guest event-table and
scheduler migration is incomplete. Report schema `fn64.release-gate.v37` binds
this authority as part of executor control state.

Discovery-driven boots (`crates/fn64-session`, shared by an unlinked
`fn64-shell`, the reel, `k10-probe` and Stage D) boot GuestKernel and drop every boot binding and the
dynamic recognizer. The nightly A/B of 341 ROMs at one sha (#767 HostKernel
default, #768 GuestKernel) moved Stage B 332 to 334, C 285 to 309 and
non-uniform 260 to 302; GuestKernel loses three titles whose `osContInit`
runs before timer init and needs CP0 Count at 0.5 s or more
(docs/HARDWARE-AMBIGUITY.md#3-cp0-count-at-game-entry). The HostKernel stays
as a diagnostic arm (`BootOptions::host_kernel`, `k10-probe --host-kernel`)
until it is fixed or retired, and that arm chooses with
`host_bindings::choose_kernel_authority`. The host kernel replaces routines
that share one state: thread queues, message queues and the event table that
posts onto them. A routine of that set left to the guest runs its compiled
code over queues and threads the host owns (#370, #375: a guest `osSendMesg`
storing into a host-created queue). So `HOST_KERNEL_CORE` (`osCreateThread`,
`osStartThread`, `osCreateMesgQueue`, `osSendMesg`, `osRecvMesg`,
`osSetEventMesg`) is bound whole or not at all: all of it selects HostKernel,
none or part of it selects GuestKernel and drops every boot binding. An
unbound core routine is either one the image does not link or one the
recognizer missed; the rule does not need to tell them apart. Routines of
the same state that discovery does not bind are logged, not counted
(`guest_only_kernel_routines`: an `osJamMesg` front insert, which rewrites
`first` and `validCount` (#338), and an `osDestroyThread` active-list
unlink). Nearly every boot image links `osJamMesg`, so presence alone would
select GuestKernel for almost the whole corpus, which the default boot now
does without this rule. Timers, `osStopThread` and thread priorities are
optional and keep their own admission rules.
Direct-PIF control returns an exact SI occurrence carrying its source,
emulated instant, and device-event sequence on a `0 -> 1` rising edge of
`MI_INTR_SI`; when `MI_INTR_SI` is already asserted at completion, the
completion coalesces onto the pending 1-bit level without minting a second
route. HostKernel retains the rising-edge occurrence while masked. If the guest
writes `SI_STATUS` before CPU acceptance, the ABI captures the asserted
occurrence before the fabric clears SI and retires only the matching route.
The next direct completion can then reach HostKernel. GuestKernel has no host
route to retire. Neither path posts a DMA message for direct control.

Each executor-owned logical thread carries its own six-bit saved
RCP mask: bootstrap captures the physical gate, `osCreateThread` supplies the
generated all-enabled default, a true A-to-B switch latches B's mask before its
first instruction, `osSetIntMask` and generated-C raw MI mask commands update
the same owner, and destruction retires it. Created-thread CPU interrupt controls likewise come from the
generated saved SR's post-ERET form rather than bootstrap inheritance.

At an enabled architectural IP2 sample, HostKernel accepts the exact occurrence
into one versioned `(profile, service class)` work item. Evidence binds the
occurrence, interrupted thread, acceptance instant, and deadline. Acceptance
in the typed-Rust lane is PC-qualified between translated instruction units.
The legacy whole-function C lane retains and re-arms its live `RecompContext`
with the coroutine, then applies the same IE/EXL/ERL/IM2 predicate at its only
exact resumable boundaries: generated-C entry, return from a charged or OS
suspension, and an interrupt-gate write. That lane does not claim an
instruction-interior sample.
Acceptance
parks the still-runnable guest; the outer scheduler advances central monotonic
time through earlier device deadlines, commits due device events, acknowledges
the named occurrence, consumes the work item, and only then may issue another
guest run token. Same-cycle order is device, HostKernel work, then OS timer.
ROM reload retires the work item and its retained route together. Schema v37
and DeviceState v23 bind the exact occurrence, per-thread saved-mask lifecycle,
and active HostKernel work while preserving operational v1's exact historical
DeviceState-v19, executor-control, and ABI-host wires. Raw masked
polling and GuestKernel IP2 remain untouched. Migrating managed PI/SI/AI/VI/SP/DP queue delivery onto
the same acknowledge-and-post service boundary remains open and proceeds one
source at a time; selecting the owner does not fabricate those transitions.

Operational A/B capture may also install one process-wide exact
charged-instruction limit. The canonical owner clamps each subsequent dispatch
slice to the remaining work. A final straight instruction may execute with a
one-instruction budget; a branch and its delay slot still require two together,
and return a typed indivisible-unit error before either instruction mutates
state when only one remains. The operational publication v2 comparison digest
validates but excludes the most recent slice charge, because AOT and dynamic
execution may partition identical cumulative work differently. It also omits
the per-context dispatch-entry mirrors of Count, Compare, and the host-driven
RCP/timer Cause lines: the required executor digest owns Count, odd phase,
Compare, and timer state, while the required device/ABI digests own RCP state.
Pending Count/Compare writes are rejected rather than omitted. The v2 CPU
digest still binds context-owned CPU state, including Random and every other
Cause bit; its equality is meaningful only beside equal executor, device, and
ABI component digests. The continuation digest still binds cumulative charge,
pending exit, and prepared continuation. These controls change checkpoint
scheduling and comparison only; they are not guest state, program identity, or
static execution authority.

The WM operational A/B lane withholds the installed canonical-entry
`ExecutionKey` once, not a generated shard or an arbitrary catalog member.
Both binaries install the same complete static catalog and retain the same
canonical program and resolver-install identities. The dynamic-enabled owner
validates that the selected key equals the installed entry, then applies one
operational-only redirect at the unified dispatch seam. The guard clears only
after that dynamic attempt charges positive work; ordinary static budgets and
executable-mutation reconciliation then resume without changing the outer
interrupt boundary. The v2 telemetry proof belongs to that individual attempt:
it names the entry, requires positive `charged_instructions`, and requires zero
`unsupported_exits`. Aggregate identity totals cannot prove the selected
attempt.
Immediately before the first unified dispatch, the catalog boot seam also
requires the dispatch PC to equal the validated `BootContext` entry and the
restored CPU projection to match that context. The ordinary AOT lane repeats
that check at its first generated-bank call. Exact-entry withholding does not:
its first static call is the post-instruction resume, so the per-attempt dynamic
telemetry is the applicable first-entry evidence.
`FN64_DYNAMIC_WITHHOLD_CANONICAL_ENTRY=1` enables this mode;
`fn64.reference-title.dynamic-withheld-telemetry.v2` records the selected bank/PC,
selection basis, per-attempt result, dynamic identities, and the unchanged
program and resolver-install identities. The identity line and comparator bind
`resolver_install_sha256` alongside the program digest. This replaces
whole-shard withholding, which
could miss an unvisited shard and therefore fail to exercise the mechanism.
One 100,000-instruction real-ROM v3 diagnostic reached 100,001 charged
instructions in both lanes. The exact withheld key
`(0x81bf2e27273b27db, 0x80000400)` executed dynamically once for one instruction
with zero unsupported exits. Logical RDRAM, CPU, device, executor, ABI-host,
continuation, scheduler steps, and simulation time matched. Both publication
diagnostics reported the same pending `ExecutableWrite`, five-instruction last
charge, cumulative charge 100,001, and no prepared continuation. This single
operational diagnostic is not a ten-run parity claim.

Provenance of the removal: `crates/fn64-diff` once carried a subprocess client
for the *faki-tools* `oracle` CLI plus a mupen64plus `.m64p` savestate parser,
to drive this transplant path. Both were removed 2026-07-17 — the oracle client
because a client for another project's command line is precisely what §1.0
above forbids, and the savestate parser because the path it fed cannot work,
for the reason stated here. The historical run they produced is preserved in
`crates/fn64-diff/docs/2026-07-14-first-divergence-report.md`.

#### IPL3 elapsed Count

The shared derived cold boot estimates CP0 Count at cartridge entry in
`crates/fn64-session/src/boot_clock.rs`. It changes the initial register only.
An explicit diagnostic value, including zero, takes precedence. Unrecognized
images and 7102 retain zero. The model has no title key or controller timer
input. For LAT 64, PWD 18, PGS 7 and RLS 3 the frozen estimates are

| IPL3 | Mean SP instructions after reset | Checksum instructions | Entry ticks |
| --- | ---: | ---: | ---: |
| 6101 | 437102 | 5902803 | 22600869 |
| 6102/7101 | 437174 | 5902803 | 22602297 |
| 6103/7103 | 440356 | 5903925 | 22666653 |
| 6105/7105 | 437373 | 7213741 | 28370606 |
| 6106/7106 | 441266 | 5903474 | 22684907 |

These are software estimates. A private interpreter counted cold paths
through each locally observed IPL3 build (measured observations under
`docs/CLEAN-ROOM.md`). Each writes zero to Count before RDRAM setup.
Thus the contribution from everything before that write is exactly zero
regardless of PIF duration. No PIF firmware was used. Divide accumulated
CPU cycles by two once, rounding down, following ISC ares
`99a40a48677075c4b6b120ef69c656fe48fbed98`, `ares/n64/cpu/cpu.cpp`
and `interpreter-scc.cpp` (Count reads and writes).

- SP DMEM executes uncached. Apply fn64's `cpi` KSEG1 fetch cost to
  each instruction, add integer stalls and charge register reads at
  the RCP floor. The simplified four-chip calibration replay uses the
  current ranges in that ares revision's `rdram/rdram.cpp`. Run each
  low 8–11 and high 14–17 pairing uniformly on all four chips, restarting
  Python Random(959) for each pair and sampling enabled bits in ascending
  order. Average each event count over 16 runs and round to nearest.
  Charge the 5232 mean RDRAM reads at the uncached access cost.
- Stage 2 enters KSEG0. Count two direct PI header reads, one register
  read and six stall cycles outside the polling loop. For the transfer
  from offset 4096, use `RcpPiTiming` with the normalized header domain.
  Locally observed 6103 and 6106 program four extra bytes beyond 1 MiB.
  Round the deadline up to a complete warm poll (one register read and
  one interlock per iteration). This includes the concurrent CPU work.
- Replay the checksum loop on 262144 synthetic words from a fresh Python
  Random(959).getrandbits(32) stream, counting delay slots and executed
  branches. Each word incurs one load interlock. Charge 40 cycles per
  16-byte line per ares `cpu/dcache.cpp`. 6105 also reads uncached on
  each iteration. Other builds clear two SP banks in three instructions
  per word (see [SP exit](../HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3)).
- The model omits small exit sequences, cold stage-2 instruction refills,
  bus contention and the 6105 RSP tail. SP latency, analog calibration
  and synthetic branch frequencies remain approximations. No hardware
  handoff or per-image exact timing is claimed.

### 1.1 The two lanes: how the game arrives, and what draws it

Two independent switches select a build configuration. They are orthogonal,
and a symptom is only diagnosable once you know which lane produced it — the
same visual artifact means different things in each.

**Recomp lane — `FN64_RECOMP=c|rs`.** Which *form the game arrives in*:

- `c` (default): N64Recomp's emitted `RecompiledFuncs/*.c`, compiled and
  linked as before.
- `rs`: `fn64-cpu-runtime-codegen` emits the whole ROM as a typed-Rust crate
  (`recompile_rom`), linked directly.

**Cold Rust shell link.** The standalone shell normally takes an assisted
`RECOMP_RS_HOST_LOOKUP` table. To generate the table from an unpatched
discovery config and its symbol file, use a fresh output directory and a
checkout with no existing `rs/recompiled` link. Use absolute paths.

```sh
cargo run -p fn64-cpu-runtime-codegen --bin recompile_rom -- \
  --cold-shell --config "$CONFIG" --rom "$ROM" --out "$EMIT"
ln -s "$EMIT" crates/fn64-shell/rs/recompiled
FN64_RECOMP=rs ROM="$ROM" FN64_BOOT_CONTEXT="$BOOT" \
  cargo build --locked --manifest-path crates/fn64-shell/rs/Cargo.toml \
  --features cold-host-lookup
```

The emitter records the ROM hash, section geometry, entry PC, omitted
targets and generated file digests in a local receipt. It detects drift
between build steps. Use trusted local inputs. The receipt cannot establish
the origin of a symbol file or authenticate a third-party crate.

The first three sections seeded by `fn64-shell/src/main.rs` must form one
contiguous KSEG0 image from the header entry, starting at the boot copy
offset defined in `fn64-discover-core::banks`. Its size must fit the boot
copy and no overlay can alias it. The shell checks the boot context against
the same ROM and TV standard, then runs the resident thread recognizer, the
generation scan, and `discover_guest_thread_globals` in
`fn64-discover-core::host_bindings` over the same verified words. They must
agree on a unique `osCreateThread`, and every omitted function needs a
recognized binding. When both `osGetThreadPri` and `osSetThreadPri` uniquely
match and agree on a four-byte-aligned KSEG0 or KSEG1 word inside 8 MiB
physical RDRAM, `crates/fn64-shell/rs/cold.rs` exports
`Some(VerifiedRunningThreadGlobal)` and `boot_rs_session` installs it on the
emulation thread immediately after `boot_thread0_with_boot_context`. When
neither routine or only one half of the pair is present, cold generation emits
`None` rather than guessing from a single routine. Duplicate candidates,
getter/setter disagreement, an unprovable setter null-path load, unaligned or
out-of-range globals, ambiguous roles, conflicting addresses, transforms,
patches, and assisted tables fail the build. The generated lookup uses the ABI
shim registry and leaves other addresses to the emitted dispatcher.

Run `python3 scripts/test-cold-shell-link.py` to link synthetic shells, check
lookup dispatch and build-time refusals, and drive a synthetic two-thread
(`entry` plus child 7) session through `boot_rs_session` across KSEG0 and
KSEG1 running-thread globals, missing-evidence and assisted non-publication,
session reset, and runtime alias/conflict checks. This exercises synthetic
resident fixtures only; it establishes neither a retail title boot result nor
coverage of code loaded later by DMA.

The intended experiment is the same recompiled semantics in two forms, but
that is a precondition to prove, not an assumption the framebuffer comparison
may make. The current legacy OoT C corpus contains callable empty bodies that
the Rust driver recompiles. `scripts/lane-parity.sh` now compares the generated
body inventories first and rejects semantic authority when they differ; only
its explicit `--observe` mode will compare framebuffers under that admitted
limitation. The executable contract, current counts, and residual blind spots
are in `PARITY-METHOD.md`.

This is a *different axis* from `docs/DESIGN.md` §4's A/B, which swaps which **runtime**
implements the `_recomp` surface under one identical generated-C game; this
swaps the **game's form** under an identical runtime. `docs/DESIGN.md` §4's `nm`-based
completeness gate applies to the `c` lane's archive; the `rs` lane resolves the
same host surface through Rust linkage instead.

The native lane's official build preparation inserts one call to
`fn64_c_recompiled_function_enter` as the first statement of every generated
`RECOMP_FUNC` body. This location is intentional: `get_function` is only a
resolver, and its result can be cached, compared, or discarded without ever
being called, while ordinary generated C-to-C calls bypass it entirely. The
in-body hook therefore records both direct and indirect successful entries.
`fn64-abi` translates the callable pointer through the already-registered
generated section table and retains only `(section index, function offset,
link VRAM, guest cycle)` in exact entry order; probes and resolution misses do
not append. Installing a ROM or the process RDRAM clears the append-only
history. This authority is bounded to generated sources passed through fn64's
preparation function: a third-party native build that bypasses that pass has
no universal ABI call boundary and cannot claim complete entry observation.

The typed-Rust whole-function lane uses the equivalent mechanism at its own
single body template. `emit_function_resolved` writes
`notify_function_entry` before the local PC dispatcher in every emitted
callable, so root, direct sibling/tail, and lookup-resolved guest entries share
one boundary while host overrides and lookup misses remain excluded. A current
generated module exports `FN64_FUNCTION_ENTRY_OBSERVATION_SCHEMA`; the ABI
accepts authoritative installation only when the host passes that marker plus
a stable artifact identity. OoT derives the identity from a canonical,
path-independent wire over the exact emitter manifest contract and every
regular generated file under `src/`. Only the validated machine-local runtime
path is normalized; extra targets, features, dependencies, build scripts, and
symlinks are rejected. A stale or handwritten callable table therefore cannot
silently claim a complete stream. The committed-VI release boundary freezes
the exact `(cycle, artifact, link VRAM, symbol)` order and schema v37 binds its
ordered and canonical unique/count digests as `typed_observed_function`.

The same boundary freezes a separate ABI-owned RSP/RDP observation stream.
Before task mutation the ABI hashes the raw RDRAM prefixes required by pinned
MIT RT64's F3DZEX2 identity rows. For each graphics LLE generation, it also
hashes the complete live 4 KiB IMEM image and asks the registered backend only
for exact catalog recognition. The pinned identity wins agreement or absence;
a contradictory backend label traps. Neither source can choose the digest or
execution policy. With or without task batching, `dispatch_lle_task` orders
recognition and IMEM replacement events before one observation per committed
DRAM or XBUS run, in submission order. For standalone MMIO and sp_dp requests,
`dispatch_dpc_submission` records the observation as soon as the fabric commits.
This history is separate from DeviceState, so ROM installation
clears it and report schema `fn64.release-gate.v37` binds it independently.
Each microcode recognition entry also binds the original task data address,
exact logical byte length, and SHA-256 in the
`fn64.rsp-rdp-observations.v2` wire.

The emitted crate is out-of-tree, game-derived material, and per `AGENTS.md`
it must never enter git or the main workspace graph. That constraint — not
taste — is why the rs lane builds through **standalone manifests carrying
their own `[workspace]`** (`recomps/reference-title/packages/oot-boot/rs/Cargo.toml`,
`crates/fn64-shell/rs/Cargo.toml`) that reuse the sibling `src/main.rs` and
`build.rs` rather than duplicating them. A gitignored `recompiled` symlink is
refreshed from `RECOMP_RS_DIR` before Cargo resolves the graph. A standalone
manifest is the seam that keeps game-derived code out of the workspace; if
you find yourself adding the emitted crate as a normal path dependency, that
is the rule you are about to break.

Both standalone shell manifests compile the **same** `src/*.rs` sources as
`crates/fn64-shell/Cargo.toml`. Required dependencies and shared version pins
must match, including each target-specific table. A standalone manifest can
add dependencies such as the `game-recompiled` bridge or enable additional
dependency features. Optional workspace dependencies may be absent when
the corresponding capability is unavailable. A selectable shared feature
must still supply its dependency edges. For example, only the workspace
exposes `wasm-extensions` and activates `fn64-extension-host`. The shared
build script registers feature names for cfg checking without enabling them.
The CI docs job runs `scripts/lint-rs-lane-manifest.py` because workspace
tests alone cannot catch a missing standalone dependency.

**Render backend — `FN64_RENDER=reference|rt64`** (feature `rt64`):
`ReferenceBackend` is the pure-Rust, headless CI/seam-test backend and A/B
oracle; RT64 (`docs/DESIGN.md` §1's `fn64-render-rt64`) is the faithful lane. **Keep both — the
oracle is not obsolete once RT64 works.** ReferenceBackend is what keeps
`cargo test` GPU-free (RT64 needs Vulkan/D3D12/Metal, so headless CI would
otherwise need a GPU or software Vulkan), and it is the differential oracle the
wgpu port is gated against (ROADMAP P2).

An `OSTask` boundary is an RSP scheduling boundary, not an RDP reset. The
reference backend therefore owns one persistent RDP decode state shared by its
admitted F3DEX2 and raw-DPC entry paths: other mode, combiner/constants,
scissor/fill, texture-image/tile/TLUT registers, and physical TMEM survive.
Only the F3DEX2-owned `G_TEXTURE` enable/tile/scale selection is rebuilt per
task. Keeping this ownership in the backend prevents a new decoder invocation
from manufacturing reset registers or a white texture. `G_SETCIMG` is part of
that persistent RDP state: production F3DEX2/raw color writes require it and
never infer it from the independent VI scanout/`output_addr` state. Persistence
retains the register, not a private copy of memory: the selected image is
re-imported from RDRAM at each task boundary to observe intervening CPU/device
writes.

Operational detail (emit caching, the shared target dir, the `./oot` loop)
lives in `FAST-LOOP.md`; this section is only the shape and the why.
