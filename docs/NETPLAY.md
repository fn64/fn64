# Online play and deterministic input

Up to four players can [join a room](#entering-a-room) from **Multiplayer**.
Everyone needs a local copy of the same ROM revision. The host supplies the
starting saves. [Voice chat](#built-in-room-voice-chat) starts muted.

## Live relay verification

As of 2026-12-29, [fn64.app](https://fn64.app) reports four-player sessions
across **22 games** on `wss://relay.fn64.app`, with **zero desyncs** and
matching rendered frames across all four peers throughout the recorded runs.

The app uses secure WebSockets for [online rooms](#online-rooms). In room
protocol version 3, each peer runs the game locally and exchanges controller
inputs and simulation digests. The [lockstep check](#during-a-match) compares
guest state at committed controller polls. It does not compare screen pixels.
Frame agreement is a separate observation from the verification runs.

The published totals do not specify the machine count, builds, session lengths
or CPU and OS combinations. The [local tests](#room-evidence) below document
different runs with known conditions. [Cross-platform determinism](#remaining-integration-and-explicit-nonclaims)
remains open.

## Scope

`fn64-runtime::multiplayer` provides the game-neutral mechanism needed before
online multiplayer can be trustworthy:

- typed physical controller ports, per-port successful-read ordinals,
  session-wide SI/PIF poll ordinals, input delay, and opaque session identity;
- a complete `InputBundle` for the session's fixed controller-port set at one
  SI/PIF poll;
- a bounded single-producer mailbox and simulation-owned deterministic reorder
  window;
- strict errors for missing, duplicate, conflicting, stale, wrong-session,
  wrong-port-set, outside-window, exhausted-replay, and disconnected input;
- contiguous authoritative recording and exact replay;
- an abstract `ControllerInputSource` poll seam;
- a socket-free coordinator for delayed bundles and per-poll digest reports; and
- a versioned two-peer UDP adapter with explicit compatibility checks and
  bounded retransmission on loopback addresses.

## Ownership and timing

```text
local/remote transport owner                 simulation owner

validated future InputBundle
          |
          v
 bounded InputIngress  ----immutable---->  BrokeredInputSource
                                              |
                                  exact InputPollRequest
                                              |
                                              v
                                   authoritative SI poll
```

The mailbox is bounded and non-blocking at ingress. `InputIngress` is `Send`
but deliberately neither `Clone` nor `Sync`, so exactly one coordinator can
move it to and own a producer thread. Its receiver and reorder window are not
shared with the producer. Arrival order may differ from poll order: an
explicitly reported `QueuedAhead` bundle waits in the bounded window. The
consumer commits only its next exact ordinal. A repeated ordinal
is an error even when its bytes match; different bytes at the same ordinal are
a distinct conflicting-duplicate error. A protocol error poisons the brokered
source so a caller cannot ignore one rejected packet and continue from an
ambiguous stream.

`InputDelay` maps an observed local sample to a declared future poll ordinal.
The session layer must explicitly provide the first delayed polls. The
runtime never fills that prefix, predicts a remote input, or substitutes an
idle controller. Waiting is visible as `InputSourceError::Missing` and does
not advance the source.

The existing `ControllerInputSchedule` uses `ControllerPort` and
`ControllerReadOrdinal`, whose counters are independent per port. Netplay
bundles instead use `ControllerPollOrdinal`, one SI/PIF read transaction for
the session's fixed port set. These clocks are separate types because channel
prefixes and port presence can make the per-port successful-operation counts
diverge. A schedule's neutral value outside a declared phase is part of that
complete local script, not a netplay fallback. Its retained raw-index
compatibility method traps when the caller names a port outside `0..=3`;
neutral input never hides an invalid physical port.

## Authoritative SI integration

The shell updates live `PifModel` controller state between guest steps. That
cadence is host scheduling policy and is not a network clock, so it stays out
of the authoritative path. `fn64_abi::AuthoritativeControllerInput::install`
attaches a `Box<dyn ControllerInputSource>`, the session identity, the fixed
port set, and the first poll ordinal. With nothing installed, behavior is
unchanged. It is mutually exclusive with `ControllerReadOverride`, which stays
for scripted routes. The guard belongs to the installing (simulation) thread;
the source runs inside device-time commit and must not call back into the ABI.

What the gate does, in `crates/fn64-abi/src/{host.rs,si/mod.rs}` with the pure
state machine in `fn64-runtime::multiplayer::AuthoritativeControllerPolls`:

- A *poll* is one SI/PIF transaction that reads at least one standard
  controller (Joybus `0x01`, exact `tx=1 rx=4` shape). It is found by walking
  the 63-byte Joybus command block with the same decoder and command-shape
  rules the executor uses, from either a Controller Manager start
  (`osContStartReadData`) or a raw DRAM-to-PIF transfer. Queries, accessory
  traffic, EEPROM, and VRU commands are not polls and consume nothing. If any
  channel in the packet is malformed or overruns the 63-byte Joybus command
  block (including a malformed `0x01` or any bad channel preceding a valid
  `1/4` read), preflight stops immediately without consulting the source or
  reporting `Missing`, and execution traps loudly on that channel.
- The global `ControllerPollOrdinal` advances once per committed poll. It is a
  separate counter from the per-port `ControllerReadOrdinal`s, which the gate
  also keeps; they diverge when a poll reads fewer ports than the session has.
- Admission happens before the SI event executes, on the exact bytes it will
  execute. One bundle is latched for the ordinal; every port read in that
  transaction answers from that same bundle, and the ordinal advances when the
  transaction commits. A read on a port outside the session set, a read with no
  admitted poll, or a transaction whose read set differs from the admitted one
  traps by name, and a read-set mismatch drops the latch. Live
  `set_controller_state` input is never consulted.
  - When the SI event is the first event of its deadline, admission runs in
    `commit_time_target` before the renderer is settled and before any clock or
    device reaches that deadline.
  - When an earlier event shares the deadline (an SP-to-RDRAM DMA or PI
    completion with a static overlay mirror), that event may rewrite the
    64-byte packet, so it commits (including its PI static-mirror write) before
    admission runs at the SI event's own turn inside `advance_to_with_hooks`.
    When a later unjoined raw-DPC retirement shares the same deadline
    (`SP DMA -> SI -> DPC retirement`), `commit_time_target` advances only up
    to `DpcRetire` first so a `Missing` SI wait leaves the later DPC batch
    unjoined and uncopied.
- `InputSourceError::Missing` becomes a typed `ControllerInputWait`. The wait
  guarantee is per deadline, in `(deadline, event sequence)` order: every timer
  and device event strictly earlier than the poll's deadline has committed;
  at the poll's own deadline, events ordered before the SI event commit and the
  SI event plus every later event of that cycle (including later device
  events, later raw-DPC retirements, host-kernel work, and OS timers) wait
  together, uncommitted. Nothing at or after the SI event is visible, MI
  included. The ordinal does not move and no previous or neutral input is used.
  `controller_input_wait()` and `VirtualTimeAdvance::controller_input_wait()`
  report it.
- Retrying while the input is still missing is a pure query: it does not step
  an HLE render chunk, settle or join a raw-DPC batch, or change any clock,
  RDRAM, SI, or MI state, so no result depends on how often the host retries.
  The successful retry after a wait also skips re-stepping the HLE chunk that
  the first attempt already stepped, keeping waiting runs and ready replays at
  identical HLE chunk counts.
- The host's requested time target survives a wait. A shorter or equal
  `advance_virtual_time` while input is missing cannot shorten or clear it,
  and one that reaches the poll after input arrives keeps the remainder until
  simulated time reaches the target. `run_one_step` retries the held target
  first and returns `false` without running any guest while the input is
  missing, so no guest can observe an instant a replay never shows. If the
  input source is dropped during a wait, the target stays: the next step
  reaches it with live input, and no save is taken before that.
- Any other source error is a loud trap with the exact typed error (wrong
  session, wrong ports, and wrong ordinal are each preserved, not folded into
  one), and the gate refuses every later admission, latched read, and commit
  with the same error (`authoritative_controller_input_failure()`).

Interleavings covered by tests in `crates/fn64-abi/src/si/netplay_tests.rs`
(plus one in `task_dispatch/tests/dispatch_c.rs` and one in
`task_dispatch/tests/raw_dpc_session_integration/netplay_shared_deadline.rs`):

- input absent at the SI deadline, repeated deadline attempts (1 to 3), then
  arrival; clocks, SI busy state, MI, ordinal, and completion queue unchanged
  until arrival;
- a runnable guest thread plus a missing poll: the thread does not run until
  the held target commits, then it does;
- a shorter or equal `advance_virtual_time` while missing never erases the
  held target;
- an SP-to-RDRAM DMA ordered before a raw SI event rewrites its packet in the
  same cycle: admission uses the rewritten read set; retries are pure;
- the SI event first at a shared deadline with a later SP DMA: with input
  missing, neither the MI SI bit nor the later event's effects are visible;
- a raw-DPC retirement at the same deadline as a missing poll: no join, no
  copyback, no DP, however many retries;
- an HLE render continuation: retries while missing do not step it;
- the next ordinal's bundle arriving before the current one (reorder window);
- polls reading 4, 2, and 1 channels, so per-port ordinals end at 6/5/4 while
  the global ordinal ends at 6;
- a raw `__osSiRawStartDma` read block gated before its deadline;
- a malformed `tx=1 rx=3` read traps without consulting the source;
- a guest shim advancing device time into a missing poll traps instead of
  waiting (it cannot be suspended mid-call).

## Committed simulation digest

Call `fn64_abi::simulation_state_digest()` after the host pump returns, at
the same committed poll and virtual-time boundary on both peers. Its
`SimulationStateDigest` wraps a SHA-256 under the
`fn64-sim-state-digest-v11` domain, folding the full 8 MiB physical RDRAM via a
zero-copy XXH3-128 pass alongside the fixed-width encoded CPU/device/fabric
snapshot. Fixed-width encodings, explicit enum tags,
and length-prefixed fields make the digest independent of Rust layout and map
insertion order. Event and queue ordering is preserved. Version 2 binds what the
SP DMA registers read as, instead of the last lengths written (#1150). Version 3 binds
the tags of the instruction cache on the block clock too, where `CACHE` can now read
them (#1160). Version 4 binds a pending RSP task's answer to a yield request, and which
FullSync is its own (#1089). Version 5 binds the data-cache tags and dirty bits
that determine the cost of later accesses (#1121). Version 9 hashes physical RDRAM
with XXH3-128 before folding into SHA-256 so every committed poll still covers
100% of physical memory at ~15× lower per-poll cost. Version 10 binds the
128 bytes of the PI transfer buffer. Version 11 binds the PI bus sample,
SI word selection and data, and the SP, DPS and VI diagnostic state.
With exact caches it also binds `MI_MODE`, which controls dirty writebacks.
A digest never equals one of another version.

The digest covers the eight MiB of physical RDRAM in little-endian host storage order,
the virtual clock and CP0 timer state, the guest-visible `FPC_CSR` register,
scheduled OS timers, and the executor's representable thread, interrupt, and
message-queue state. It binds MI, SI/PIF, PI, VI, AI, SP, and DP registers,
RSP memory and exposed interpreter registers, queued device events and
deadlines, PI/SI manager completion latches, cartridge save bytes, pending
EEPROM writes, and the FlashRAM command sequencer. When a raw-DPC batch has been handed to the renderer worker, the digest binds
the batch's command range and retirement deadline. The worker's RDRAM writes are
published only at deterministic guest-time instants -- when the batch joins at
`DpcPublish`/`DpcRetire`, or when an overlapping guest CPU store triggers early
wire-order prefix publication before the store commits -- so host worker
progress cannot change a digest; any remaining writes are compared at the first
poll after it retires.
Controller identities, rumble, Controller Pak memory, Transfer Pak state, VRU
state, and the last committed bundle and read ordinals also enter the digest.
The poll gate contributes its session, fixed port set, poll counts, and next
poll ordinal.

The digest requires an installed authoritative gate and a registered physical
RDRAM device. An input wait, poisoned source, uncommitted time target, active
guest, HLE render continuation, half-admitted DPC submission, or non-suspended
in-flight RSP transaction returns a typed error; every suspended RSP phase
(paced slice, counted wait, or polling wait) has already committed its memory,
registers, and DPC submissions and is bound into the digest (`SuspendedRspWait`
tags `0 = Paced`, `1 = Counted(at)`, `2 = Poll(kind)`). Digest
capture leaves the source, guest clock, and devices at the same boundary.
See [Real-game evidence](#real-game-evidence) for its measured cost. Choosing
per-poll or periodic cadence belongs to the session layer.

Live `PifModel` pad samples, future input ingress, wait retry counts, host
pointers and file paths, wall-clock timestamps, and renderer, audio, and trace
diagnostics are excluded. Also currently excluded (and therefore outside this
digest's authority): native coroutine stacks, execution state held only by a
recompiler or renderer backend, compatibility `MmioSpace` fallback registers
not owned by `DeviceFabric` (except `MI_MODE` with exact caches),
`GRAPHICS_TASK_EXECUTION_POLICY`, `RspArchitecturalState`'s internal
`rdram_read_epoch` / `rdram_before_images` / `rdram_storage_identity` replay
metadata, and program compatibility policy. The digest compares the exposed
runtime state after commitment, including guest-visible renderer or audio
writes already published to RDRAM.

**Known limit:** a parked program's general registers and PC live in its
coroutine, so two sessions that differ only there have equal digests until the
difference reaches memory or a device. That holds on both clocks (#1087).

## Loopback delayed lockstep

Start one `LoopbackLockstepSession` per peer with a `LockstepSessionConfig`.
It declares the session, port set, delay in polls, and mailbox/reorder capacity.
`start` requires `delay < capacity` so poll `p + delay` can be ingested before
poll `p` drains; when two peers may run skewed up to `delay` polls apart, size
`capacity >= 2 * delay + 2`. Callers supply a contiguous startup sequence for
`0..delay`. A delay of two requires bundles for polls 0 and 1. Startup rejects
gaps, extra bundles, `delay >= capacity`, and a wrong session or port set. Each
peer installs the returned `BrokeredInputSource` in its own
`AuthoritativeControllerInput` gate.

`capture_local_input` labels a complete sample at the opening of poll `p`
for poll `p + delay`. One complete bundle per poll is assembled outside the
session and delivered once per peer through `ingest_bundle` (a second copy for
the same ordinal poisons the broker with `Duplicate`). The ABI reports
`ControllerInputWait` until the broker has the next exact bundle. The host
retries the held time target after delivery.

After a poll commits, the host records its digest with `record_local_digest`
and exchanges the returned `LockstepPollDigest` through
`receive_remote_digest`. Reports may arrive out of order within the bounded
window; if `record_local_digest` returns `DigestOutsideWindow`, the host must
stall the pump until earlier remote digests drain. The coordinator compares the
contiguous prefix and stops accepting work on the first mismatch, returning a
`LockstepDesyncError` with the poll ordinal and both digests. The host owns the
simulation pump and stops it on that error.

The ABI loopback test drives two independent executors with two polls of delay
against the same assembled bundles and compares their per-poll digests. One
peer holds back delivery to force waits and reordered arrivals while the other
runs ready; both produce identical digests at every committed poll and at
session end despite different unused live pad samples. Flipping one RDRAM bit
on one peer produces a desync report at the same diverging poll on both peers.

## Version 1 loopback UDP

Both peers preconfigure loopback addresses, complementary host and guest roles,
and one fresh session identity. `HandshakeConfig` binds the ROM SHA-256, a
build fingerprint (see [Semantic build
fingerprint](#semantic-build-fingerprint)), television standard, active ports and their ownership, input delay, reorder capacity, and
`SimulationPolicyDigest`. The caller supplies the fingerprints. The policy
commitment covers gameplay-affecting configuration such as initial accessory
configuration and compatibility or timing policy. Include renderer settings
in that commitment when they affect guest-visible timing or state.

Fields are compared in order, and the build fingerprint last, because it covers
the ROM, television standard and policy and would otherwise hide which one
differs.

The active port set is nonempty. Host and guest masks are disjoint and their
union equals the active set. Either peer may have an empty assignment. Because
skewed UDP peers can run up to `input_delay` polls apart, the handshake shape
requires `capacity >= 2 * input_delay + 2`. The same checks apply
even when both peers present identical configurations. Each peer sends offers
until it receives a compatible accept. A compatible offer gets an accept even
after establishment, so a lost accept can be recovered. A compatible accept
binds the whole configuration and opposite role before that endpoint admits
data. A reject carries the typed failure for matching-session configuration
mismatches and terminates the handshake; unsupported wire versions and
different session IDs are discarded before handshake parsing and therefore end
in `HandshakeTimeout`. While the handshake is pending, `ConnectionRefused`
(ICMP port-unreachable before the peer binds) is treated as a recoverable miss.

Every datagram starts with `FN64NP01`, the version as `u16` (`1`), a one-byte
message tag, and the 16-byte session ID. Integers are little-endian, controller
masks use the low four bits in physical-port order, and enum tags are explicit.
The largest datagram is 138 bytes. Oversized, truncated, and trailing-byte
encodings fail decoding, as do invalid tags and port masks.

| Tag | Message | Body after the session ID |
| --- | --- | --- |
| 1, 2 | Offer, accept | Role (`u8`), ROM SHA-256, runtime/program fingerprint, policy digest (32 bytes each), TV tag, active/host/guest masks (`u8` each), delay (`u64`), capacity (`u16`) |
| 3 | Reject | Typed mismatch (`u8`) |
| 4 | Input | Poll ordinal (`u64`), sender's port mask (`u8`), then button bits (`u16`) and signed X/Y (`i8` each) in ascending port order |
| 5 | Digest | Poll ordinal (`u64`) and 32-byte simulation-state digest |
| 6 | Acknowledgment | Input or digest tag (`u8`) and poll ordinal (`u64`) |
| 7 | Disconnect | Typed reason (`u8`) |

`LoopbackUdpTransport` owns the socket, handshake, bounded delivery and input
assembly state, and the `InputIngress` producer. The simulation owner installs
the returned `BrokeredInputSource` and controls advancement. Once established,
each peer supplies its owned-port contributions explicitly for `0..delay`, then
samples once at poll `p` for `p + delay`. The adapter assembles and submits one
complete bundle per poll once all assigned ports are present. A peer with zero
assigned ports supplies no contributions. The mailbox and broker still enforce
the exact complete-bundle contract described above.

After consuming the input and committing a simulation poll, the host records
its digest with `LockstepDigestTracker` and passes the returned report to
`queue_digest` before it advances the next poll. This confirms the committed
input frontier to the transport. The host drains `receive` until `Idle` and
forwards each `RemoteDigest` to the same tracker in receive order. The tracker
compares only the contiguous prefix. A mismatch returns `LockstepDesyncError`
and the host stops advancement. A terminal transport error likewise ends the
session. When an outbound window is full, or when `LockstepDigestTracker::record_local_digest`
returns `DigestOutsideWindow` because an earlier remote digest has not yet
arrived, the host stalls advancement and retries once acknowledgments or remote
digests arrive.

The reliable key is the message kind and poll ordinal within the session. The
host drives `tick` once per retry interval, including during input waits. Each
unacknowledged send gets up to 12 attempts. An input acknowledgment confirms
retention in the adapter, and a digest acknowledgment confirms acceptance for
host delivery. The oldest unacknowledged ordinal pins its send window.
A peer can also die after acknowledging everything, which leaves nothing to
retransmit. After a quarter of the data retry budget passes without a datagram,
an established endpoint therefore repeats its offer on each tick. A live peer
always answers with an accept, even when its game is loading and it has nothing
else to send. If the whole budget passes in silence, the endpoint sends a
disconnect and fails with `PeerSilent`; with the shell's defaults that takes
about 5 seconds.
Identical repeats are acknowledged again without reaching the broker or tracker.
The adapter retains the remote pad values and digest needed for exact duplicate
checks after releasing completed assembly slots. As an explicit Stage 4
trade-off, receipt history grows linearly with session length (~48 B per poll)
so conflicts at any prior ordinal remain detectable; bounding receipt history
is deferred to a later stage. Malformed, wrong-session, premature, and
outside-window packets are explicitly discarded. A disconnect datagram is best
effort.

The loopback relay test drops offers, accepts, data, and acknowledgments and
injects duplication, delay, and delivery reordering. Both endpoints assemble
matching input and compare fixture digests across 24 committed polls. The same
socket harness checks retained input conflicts and a one-bit digest divergence
at its exact ordinal. The relay and both endpoints are in one test process.
This evidence covers the runtime transport and broker seam. The independent
ABI loopback test covers guest digest capture.

## Interactive shell

Run two copies of the desktop app with `--rom`, or of a linked executable, with
the same normalized ROM and matching boot settings. Supply complementary roles, each peer's loopback UDP
address, and a fresh 32-hex-digit session ID shared by both peers. For example:

```sh
fn64 --rom game.z64 --netplay-role host --netplay-bind 127.0.0.1:7000 --netplay-peer 127.0.0.1:7001 --netplay-session 0123456789abcdef0123456789abcdef
fn64 --rom game.z64 --netplay-role guest --netplay-bind 127.0.0.1:7001 --netplay-peer 127.0.0.1:7000 --netplay-session 0123456789abcdef0123456789abcdef
```

By default the host owns P1, the guest owns P2, and inputs are delayed two
polls. `--netplay-host-ports` and `--netplay-guest-ports` accept comma-separated
physical ports `1..=4` or `none`. Use the same assignments on both peers.
`--netplay-delay` and `--netplay-capacity` control the delayed-input window.
The capacity defaults to the larger of eight or twice the delay plus two.
`--netplay-retry-ms` defaults to 25 ms and
`--netplay-handshake-timeout-ms` defaults to 10 seconds. The shell configures
the transport's `UdpRetryPolicy` from those intervals (`ceil(timeout / retry)`,
at least 12 offers; and a 5-second post-handshake data retry budget, at least
12 attempts) so default two-command launches have the full 10-second handshake
window and brief shader/prewarm pauses do not exhaust retries. `--print-config`
emits one resolved `[netplay]` table in reusable TOML on stdout and reports
the loaded configuration path on stderr. The table includes the Netplay tab's
relay URL (`relay-url`, default `wss://relay.fn64.app`, overridden by
`--relay-url` or the Home Multiplayer relay switcher). A table with only `relay-url` leaves the loopback session
disabled. Netplay is an interactive gameplay mode and excludes controller
replay, the debug UI, flight recording and replay, demo, settings-only launch,
input probe, scripted capture, and identity export. Each peer maps its owned
physical ports in ascending order onto its local pad slots (0 = keyboard +
first gamepad, 1 = second gamepad, ...), so a guest owning only P2 drives P2
with its primary keyboard/gamepad out of the box. While netplay is active,
simulation-scoped overlay settings (such as widescreen camera) and in-place
restart are locked.

`--netplay-soak-fields N` runs an unattended soak. The owned ports play a fixed
input script that depends only on the port and poll ordinal. After `N` VI fields
the shell stops advancing, waits until every committed digest is compared, and
exits. Every netplay session reports its digest cost and poll rate on exit.

The handshake carries the normalized ROM SHA-256, television standard, semantic
build fingerprint, and simulation-policy digest. The versioned policy digest
covers the applied title settings, active ports, whether P1 has a Controller
Pak, the execution mode (`dynamic`, `native-resident`, `native-overlays`, `linked-c`, or
`linked-rs`), the resolved renderer and its wgpu options, boot handles, resident-section setting,
and the identity-checked IPL3 boot context for linked Rust. Execution modes charge guest time differently, so
players using different modes are refused. `native-resident` compiles the resident code and
`native-overlays` the overlays too. Builds from before 2026-12-24 called both of them `native`, so
that name is retired and those builds are refused by both. Rooms negotiate cold
Static AOT (`--overlays native --profile play-native`, without machine-local
`PlayObserved` pages) when every participating player advertises an identical
cold-AOT build key, and otherwise fall back cleanly to `--no-native` (`dynamic`);
strict `ProgramArtifactIdentity` admission still refuses any mismatched build
before poll 0.
Host-local presentation resolution is excluded from the simulation policy. The committed-state digest covers the installed
save and accessory bytes. Use isolated profiles with matching starting save and
Pak images when running both peers on one machine.

The emulation thread installs the authoritative input gate and fixes PIF port
presence (`StandardControllerNoPak` for active ports, `Absent` otherwise; ports
above the linked manifest's `port_count` are rejected) before the first pump.
The session sends explicit neutral startup contributions, then samples each
owned port once at each poll opening. Boot and paced gameplay service UDP
independently of VI, including during a held SI target or outbound
backpressure. A suspended field retains its current VI or sub-field target and
drain state; a wait raised by the post-step time commit inside `run_one_step`
is completed via `fn64_abi::resume_held_controller_time_target` without running
an extra guest step or stepping an HLE render chunk, so ready and late peers
meet at the exact same committed time target. (A pre-resume host-kernel
deadline commit inside `run_one_step` that also crosses an SI poll is an
unverified edge case that would still diverge loudly if hit.) A completed advance is checked for the next
contiguous committed poll before any further shell advancement. The shell
captures its digest and queues the report before flushing the next local input
contribution. Resuming from a network stall re-anchors an already-established
VI wall clock so elapsed wall time during the stall does not schedule a burst
of fields. A terminal protocol or digest error ends the session with nonzero
status. Desync diagnostics carry the ordinal and both hex digests.

On the desktop app's guest kernel, a field that stops at a missing poll
keeps its drain state and chosen time target, and commits pending HostKernel
work as its own step. A peer that waited therefore captures its digest at the
same instant as one that did not. New inputs and digests are sent when they are
queued; `--netplay-retry-ms` paces only repeats.

### Semantic build fingerprint

`fn64-net` computes fingerprint v3, which replaces a SHA-256 of the running
executable. Separately compiled builds can therefore match. Its 32 bytes are:

| Bytes | Content |
| --- | --- |
| 0 | Fingerprint layout, `3` |
| 1–2 | `SIMULATION_PROTOCOL_VERSION`, little-endian |
| 3 | Save type: none, EEPROM 4k, EEPROM 16k, banked SRAM, FlashRAM (`0`–`4`) |
| 4–11 | Simulation changes tag: first 8 bytes of a SHA-256 over the ids of the build's simulation changes, in byte order |
| 12–31 | First 20 bytes of a SHA-256 over bytes 0–11, the wire protocol version, simulation-policy digest, television standard, and ROM SHA-256 |

The fingerprint no longer detects that two builds contain different code. A
change that moves guest-visible state or timing must add a file
`crates/fn64-runtime/sim-changes/<issue>-<slug>.toml` with one line,
`summary = "..."`. `SIMULATION_PROTOCOL_VERSION` is 45 plus the number of these
files. Two branches that each add one have the same version, so the tag also
names the set, and their builds refuse each other. Merging both keeps both files
without a conflict. If an entry is missed, the peers connect and the per-poll
digest stops them at the first difference.

The Stage D and AOT comparison scripts still read the version from a line in
`wire.rs` (`version_for_python`). A change updates that line too, and a
`fn64-runtime` test fails while it is stale, as it is after two such branches
merge. Replay stamps and the room list carry the version alone, so they do not
tell such branches apart; the handshake does.

The shell policy digest v3 uses the clock of the active execution mode, and names the
RDP retirement policy when it is not `fn64.rdp-retirement.compatibility.v2`. Linked C
always uses `linked-c`. Linked Rust, dynamic and native use the CPU timing
revision. The same rule labels replay stamps. A v2 peer cannot join v3.

Native peers must also agree on the generated program. The shell builder
hashes the canonical semantic program specification: the domain tag
`fn64.program-artifact-identity.v2`, preset name, overlay policy, host kind,
`turn_check` flag, bank IDs, guest words, block extents, resident gaps (with
lookahead words), image origins, and ordered shard geometry (`bank_index`,
`shard_index`, `start_va`, `end_va`), plus the timing suffix for `block-v3`.
Because both the C99 shard backend and the Rust shard backend emit bit-exact
Block-clock semantics over the same bank/gap/overlay/shard geometry, hashing
this canonical specification keeps `ProgramArtifactIdentity` identical across
peers even when one peer compiled with C shards (for example macOS or Linux)
and another fell back to Rust shards (for example Windows MSVC without Clang).
User, paths, worker count, shard compiler backend, compiler outputs, and the
later driver entry point stay out of the program digest. The handshake checks
the normalized ROM separately.

The protocol number shared
with recording tools lives in `fn64-runtime` and is re-exported by
`fn64-net`. Adding a compatibility check leaves the number as it is. A change
to play timing or to a guest-visible result requires a simulation change entry
and fresh scripts. Protocol 5 changed what `DIV` by zero returns (#1139). Protocol 6
changed what the RDP does with a command list that ends inside a command or is
released from FREEZE (#1026). Protocol 7 made the unassigned COP0 functions no-ops
instead of reserved-instruction exceptions (#1008). Protocol 8 changed which bits
the COP0 registers and TLB entries keep, and made `DMFC0` and `DMTC0` reach every
register (#1145). Protocol 9 sets RDP completion times by the work drawn instead
of the number of triangles (#1142). Protocol 10 clears the coprocessor number in
Cause on every exception that has none, and lets Compare match only behind the
write (#1146). Protocol 11 gives a result to CPU, bus, SP DMA, XBUS and RSP
cases that used to stop fn64, and writes Context, XContext and EntryHi on an
address error (#1149). Protocol 12 runs a jump in the delay slot of a jump
instead of stopping, and raises Coprocessor Unusable for a COP1 branch in the
interpreter (#1149). Protocol 13 takes JR, JALR and ERET to all 64 bits of an
address and runs code there (#1149). Protocol 14 changes what SC and SCD test,
the FCR0 value, CFC0 and CTC0, the upper half after an LWR, a branch whose slot
cannot be fetched, the SP DMA registers and the low bits of an SP DMA skip (#1150). Protocol 15
raises Unimplemented Operation for a COP1 encoding that has no operation (#1150). Protocol 16
changes what COP1 does with a NaN, a denormal in ABS and NEG, a conversion to L of 2^53 or more
and an overflow in a directed rounding mode, and the high word of a single or W result and of
MOV.S (#1151). Protocol 17 changes the RSP's PC after a BREAK, what a PI DMA writes to RDRAM and
leaves in its address registers, and byte and halfword accesses to devices (#1152). Protocol 18
changes which elements and bytes RSP vector loads, stores, MTC2 and VMOV move, what `SP_STATUS`
does with both bits of a pair, and stops an RSP that sets its own HALT (#1153). Protocol 19
changes MULT of operands that are not sign-extended words, what the upper half of a 32-bit address
does, and 64-bit operations in 32-bit User and Supervisor mode (#1154).
Protocol 20 adds MI repeat stores, changes the RDRAM configuration readback
and exposes the DPC command buffer, clock and pipeline flags (#1157). Protocol 21
implements User-mode Reverse Endian (`Status.RE`) and applies block-clock
`MTC0 Count` at the write rather than the start of the slice (#1159).
Protocol 22 checks the operand of every CACHE operation, lets CACHE work on the
instruction-cache tags, finds a line by its virtual address, shows HALT of an RSP
task that waited when it ends, and stops the RSP in a wait that counts its polls
until the CPU's clock reaches it (#1160). Protocol 23 ends a raw RSP task that ran
whole soon after the CPU asks it to yield (#1089). Protocol 24 lands a raw
cartridge read in blocks of 128 bytes and ends a block-clock slice at the next
device event, not only at Compare. Protocol 25 charges for data-cache
transfers (#1121) and stops the VI beam while the control type is zero (#1134).
Protocol 26 snapshots SI `DramToPif` source bytes at admission (HARDWARE-
AMBIGUITY 63) and floors odd active RGBA16 VI scanout origins (entry 62).
Protocol 27 publishes earlier color-target runs of a multi-target async RDP
batch at their `WORK_V3` prefix deadlines and orders same-cycle DPC ties behind
earlier-queued device events (#1132).
Protocol 28 gates raw BREAK interrupts on INTBREAK, discards flushed DPC
ranges, fixes MI mask conflicts and PI lengths, and models direct PIF word
completion, bad accessory address reads and EEPROM busy reads. Save format
21 preserves raw BREAK ownership and direct word transactions. Cartridge
file formats and device selection stay unchanged. CPU-started SP DMA uses
RCP clocks for setup and beats. The simulation digest domain advances to v7.
Peers selecting the experimental ReleasedV4 policy must agree on its wire
name. WorkV3 remains the default ([HARDWARE-AMBIGUITY.md](HARDWARE-AMBIGUITY.md) #66).

Protocol 29 updates VI line comparison, AI clock gating and readback, raw
SP single-step, PI range errors, board probes and accessory responses.
Save format 22 and simulation digest v8 include paused AI progress and the
Rumble Pak unlock latch ([HARDWARE-AMBIGUITY.md](HARDWARE-AMBIGUITY.md) #67).

Protocol 30 changes SI memory boundaries, PIF controls, raw register probes,
SP queue overflow, DPC cancellation and FlashRAM and Transfer Pak responses.
Save format 22 and digest v8 retain the same fields
([HARDWARE-AMBIGUITY.md](HARDWARE-AMBIGUITY.md) #68).

Protocol 31 overlays live RCP `IP2` on `MFC0 Cause`, aligns interior CP0
`Count`/`Compare` and post-`ERET` `IP7` delivery, routes RDRAM config-bus
unaligned/merge stores ahead of sparse backing, preserves architectural TLB
cacheability for MI Repeat and fixes `MI_MODE` repeat latching, ignores
read-only `DPC_CURRENT` writes, and returns zero for write-only SI register
reads. Save format 22 and digest v8 retain the same fields
([HARDWARE-AMBIGUITY.md](HARDWARE-AMBIGUITY.md) #53, #65).

Protocol 32 models unpopulated PI Domain-2 Address-2 (`0x0800_0000`) DMA and
EPI I/O reads as AD16 open bus with write discard instead of host panics,
ignores the interlaced `VI_CURRENT` field bit during progressive (`SERRATE=0`)
VI scanout, and refines clean-room boot-bank cartridge save-chip auto-detection.
Save format 22 and digest v8 retain the same fields.

Protocol 33 switches `simulation_state_digest` to `fn64-sim-state-digest-v9`
(XXH3-128 over physical RDRAM folded into SHA-256) and negotiates cold Static
AOT rooms (`ROOM_PROTOCOL_VERSION` 2).

Protocol 34 ends an open block-clock slice right after a raw MMIO write that
schedules an earlier `host::device_deadline` and clamps static catalog slices
to `host::event_horizon`, so short in-slice device transfers commit and raise
interrupts on time across both dynamic and static runners. Save format 22 and
digest v9 retain the same fields.

Protocol 35 checks alignment before address translation and backing on the
block clock for `LWC1`, `SWC1`, `LDC1` and `SDC1`. With CU1 enabled, a
misaligned transfer raises AdEL or AdES even on a translation miss. With
CU1 disabled, Coprocessor Unusable still takes priority.

Protocol 36 advances both PI addresses after RDRAM-to-device DMA. Save
format 23 and digest v10 preserve the PI buffer that supplies the tail of
misaligned SRAM writes ([hardware ambiguity 46](HARDWARE-AMBIGUITY.md#46-what-a-pi-dma-leaves-in-its-address-registers)).

Protocol 37 samples Cause.IP7 at the Count read offset on `block-v3`
([hardware ambiguity 31](HARDWARE-AMBIGUITY.md#31-compare-written-behind-count-or-equal-to-it)).
In `exact-v3`, dirty data-cache writebacks consume an armed MI Repeat
([hardware ambiguity 53](HARDWARE-AMBIGUITY.md#53-mi-repeat-stores)).
The same protocol adds PI bus sampling, SI short transfers, diagnostic
registers and MI and DPC mirrors. Save format 24 and digest v11 preserve this state
([hardware ambiguity 71](HARDWARE-AMBIGUITY.md#71-register-diagnostics-and-short-transfers)).

Protocol 38 seeds cold-entry Cause.CE and the exception PCs and changes
which pixels a texture rectangle owns with AA off. It also checks live SP
signals at queue exits, retains the DPC fetch cursor and matches native
resident turns to dynamic block timing. The save layout is unchanged. See the
[entry state](HARDWARE-AMBIGUITY.md#cp0-at-cartridge-and-flashcart-entry)
and [rectangle edges](HARDWARE-AMBIGUITY.md#texture-rectangle-edges-with-antialiasing-disabled).

Protocol 39 extends a raw RSP graphics slice when its budget expires inside
an RDP command. The interpreter can finish the command before suspending.
The save layout is unchanged. See [RSP polling](HARDWARE-AMBIGUITY.md#rsp-polling).

Protocol 40 suspends checkpointed raw RSP slices right after effective
`MTC0 SP_STATUS` signal or interrupt writes and bounds `MAX_TASK_STEPS` per
resumed paced slice rather than across the lifetime of a persistent queue.
The save layout is unchanged. See [RSP polling](HARDWARE-AMBIGUITY.md#rsp-polling).

Protocol 41 decodes reserved RSP COP0 sub-opcodes (`rs` other than `MFC0`/`MTC0`)
as scalar NOPs, preserves trailing RSP DPC register writes (`DP_START`/`DP_END`/
`DP_CURRENT` and `XBUS`/`FREEZE`/`FLUSH`) executed after in-slice submissions,
and joins any pending async raw-DPC batch via `LaterGraphics` before reapplying
those trailing DPC registers. The save layout is unchanged. See
[RSP encodings](HARDWARE-AMBIGUITY.md#40-rsp-encodings-that-the-programmers-guide-leaves-out).

Protocol 42 sets the direct 4-byte SI-to-PIF (`WR4B` / direct PIF RAM word
store) completion latency to the hardware 3,225 VR4300 master cycles (`2,150`
RCP clocks at 62.5 MHz, retaining `MI_INTR_SI` on completion), applies hardware
additive `AlphaDither` (`alpha.saturating_add(offset)`) before
`AlphaCompare::Threshold` and blending in lockstep across `fn64-render-reference`
and `fn64-render-wgpu`, and adds level-2 aPLib and level-3 Shrinkler decoding to
the libdragon ELF boot loader. The save layout is unchanged. See
[direct PIF responses](HARDWARE-AMBIGUITY.md#65-protocol-28-device-responses-and-command-termination).

Protocol 43 matches VR4300 r2.2 signed 32-bit `DIV` behavior on non-sign-extended
64-bit divisors across both the interpreter (`fn64-cpu-runtime`) and AOT codegen
(`fn64-cpu-runtime-codegen`), flushes overlapping parked async raw-DPC RDRAM
writes before guest CPU stores so CPU framebuffer draws survive deferred
`DpcRetire` publication without shifting `DpcPublish`/`DpcRetire` deadlines, and
seeds measured CIC-6102 post-IPL3 `PI_DRAM_ADDR` and `PI_CART_ADDR` (`0x1000000C`)
at cartridge boot handoff. The save layout is unchanged. See
[DIV with a divisor that is not a sign-extended word](HARDWARE-AMBIGUITY.md#72-div-with-a-divisor-that-is-not-a-sign-extended-word).

Protocol 44 resolves deferred Joybus channel-4 EEPROM (`4K`/`16K`) hardware on
inferred `NoBootBankSaveDriver` sessions when the guest issues a channel-4
EEPROM command after decompressing or overlay-loading its libultra EEPROM driver
into RDRAM, leaving explicit `None` and Advanced Homebrew ROM Header
declarations untouched. The save layout is unchanged.

Protocol 45 anchors in-slice raw MMIO DMA triggers (`PI_RD_LEN`/`PI_WR_LEN`,
`SI_PIF_ADDR_RD64B`/`WR64B`, `SI_PIF_ADDR_WR4B`/direct PIF RAM word writes, and
`SP_RD_LEN`/`SP_WR_LEN`) at `slice_start + elapsed + latency` rather than
`slice_start + latency` so mid-slice transfers do not backdate their completion
deadlines, and resolves deferred PI Domain-2 Address-2 (`0x0800_0000`) cartridge
save chips (`SramBanked`/`FlashRam`) on inferred `NoBootBankSaveDriver` sessions
when an overlay-loaded driver first accesses Domain 2. Save-state format rises
24 -> 25 to record completed ROM-to-RDRAM PI DMA generation and deferred
save-chip probe eligibility state.

Protocol 46 and later are the files in `crates/fn64-runtime/sim-changes/`, one
per change. Each says in a line what moved.

### Bridge

`fn64-net-bridge` stands between two runners. Each runner still speaks the
two-party version 1 protocol, to the bridge's address instead of its peer's:

```sh
fn64-net-bridge --session <HEX32> \
  --host-listen 127.0.0.1:7100 --host-runner 127.0.0.1:7000 \
  --guest-listen 127.0.0.1:7101 --guest-runner 127.0.0.1:7001
```

The bridge holds every offer until all peers have offered the same session, ROM,
television standard, simulation protocol, save type, settings digest and
fingerprint, so no runner can accept early. On a mismatch it rejects both
runners and prints the field with both values. It then relays datagrams
unchanged, drops input for ports its sender does not own, and compares both
digest streams itself. If both runners go silent for `--idle-timeout-ms`, it
sends each a disconnect and exits. It binds loopback only and routes exactly two peers. More
players, or players on other machines, use a [room](#online-rooms).

## Online rooms

The desktop app hosts and joins rooms from its Multiplayer tab. `fn64-net::room` holds the
mechanism:

```text
fn64 (match)  -- FN64NP01 over loopback UDP --+
  Couch Drawer -- RoomLink over loopback TCP --+-- fn64 (home window) -- ws/wss relay -- other apps
```

The home window owns the relay connection, the member list and the chat, and stays alive during a
match. Each match runs in a child `fn64` process. A crashed game therefore ends that player's part
in the match and nothing else.

`RoomService` contains every rule and does no I/O. `RoomClient` runs it on one thread against the
relay and at most one runner process. The home window and the in-game drawer render the same
`RoomView`; the drawer gets it, and returns the player's commands, over RoomLink: JSON lines on a
loopback TCP connection that must open with the match ID.

### Members, seats and authority

The relay's peer 0 is the host. Members have a seat, P1 to P4, or are watching. Newcomers get the
lowest free seat. Guests ask for changes; only the host's roster and match messages take effect,
and the relay stamps every message with its real sender. If the host's app leaves, the room closes.
Seats are fixed from the proposal of a match to its end.

Desktop guests queue `Preview` before the first latency probe. The host allows 60 seconds
from `PeerJoined` to review and confirm the live roster. Other peers have 10 seconds to send
`Hello`. An active policy requires review even for a direct `Hello`.
Only roster members can contribute chat or receive `Pong` replies. Each link allows four replies
in a sliding second, enough for the three initial latency samples at 200 ms intervals.

Room protocol version is `ROOM_PROTOCOL_VERSION = 5`. Seated peers with a matching ROM toggle
explicit readiness via `ControlMessage::SetReady { ready: bool }` (`RoomCommand::SetReady`),
surfaced on `MemberView.ready` and reset cleanly on seat changes/swaps, ROM or cheats policy
changes, and match end. `ChatEntry` enriches messages locally on receipt with the sender's seat
(`Option<Seat>`) and local receipt timestamp (`received_at_unix_secs`) without changing the wire
chat frame. Hosts also enforce room moderation:

- **Mute chat and voice (`RoomCommand::SetPeerChatMuted`):** Host toggles `MemberView.chat_muted` (also
  exported as `PeerView`) in the authoritative `Roster`. Muted guests are blocked from sending chat
  locally, and every peer drops incoming chat and voice frames from a muted sender.
- **Kick (`RoomCommand::KickPeer`):** Host sends a host-authenticated `0xF6 0x05` control frame to
  the relay. The relay notifies the target (`0xF6 0x07 0x01`), closes its WebSocket with `4001`
  (`kicked_by_host`), immediately tombstones the socket so late frames are dropped, frees the seat,
  and notifies remaining peers (`0xF6 0x03`). Mid-match kicks follow the deterministic
  `SeatFreeze`/`SeatFrozen`/`SeatDrop` path (`GoneReason::Kicked`). Kicked peers may rejoin later.
- **Ban (`RoomCommand::BanPeer`):** Same immediate eviction and tombstoning (`0xF6 0x06`, WS `4003`
  `banned_from_room`), plus room-scoped persistence of the target's normalized IP bucket and
  optional `X-Fn64-Client-Id` in the relay Durable Object across hibernation. Subsequent join
  attempts are rejected with HTTP `403` (`banned_from_room`) until the room closes.
- **Fail-closed guest rejection:** Guests attempting moderation commands are rejected in both
  `RoomService` (zero outputs) and the relay (closes offending guest socket with WS `1008`).

### What members send

Inside the encrypted envelope, a `RoomMessage` is `FN6R`, version byte `1`, a kind byte and a body:

| Kind | Message | Body |
| --- | --- | --- |
| 1 | Control | JSON of at most 16 KiB. Unknown types and unknown fields are refused |
| 2 | Match frame | Match ID, then the sender's pads by poll and its state digests by poll |
| 3 | Boot save | Match ID, save kind, and exactly 512, 2,048, 32,768 or 131,072 bytes (cartridge) or 32,768 bytes (Controller Pak) |
| 4 | Voice frame | Codec tag (`VoiceCodecId`), flags (`0x01` = end-of-talkspurt), `u16` sequence, `u32` 16 kHz sample timestamp, `u16` payload length (`<= 512` B), and encoded audio bytes |

Every `RoomMessage` (control, chat, match frames, boot saves, and voice) is encrypted and authenticated
end-to-end with **ChaCha20-Poly1305 AEAD** inside an `FN6E\x01` envelope before crossing the relay:

- **Private invite rooms (`psk=<64-hex>` / `e2ee_secret`):** the host generates a random 256-bit
  client-side pre-shared key carried only in the invite link's `psk=<64-hex>` fragment (never sent
  to the relay) and mixes it into HKDF-SHA256 alongside the ephemeral X25519 shared secret. This
  authenticates the handshake against an active relay MITM (true ciphertext-blind E2EE).
  The Join preview labels these links **End-to-End Encrypted**. The same applies to a
  legacy `fn64://room/` link with a valid `#key=` secret. A modern `#key=` alone
  is a relay access credential and does not trigger the badge.
- **Code-only / public rooms (no client PSK):** peers perform an unauthenticated ephemeral **X25519**
  handshake (`KeyHello` / `KeyGrant`) over TLS, providing forward-secret encryption against passive
  or logging relays without an out-of-band client secret.
- Each peer join carries a unique 32-byte handshake-transcript binding (`join_binding`) stored in
  the epoch's explicit `allowed_senders` map. Each `(epoch, sender_id, join_binding)` derives a
  distinct 256-bit directional sender subkey via HKDF-SHA256, paired with a 96-bit nonce
  `[epoch_le(4) || counter_le(8)]` (`counter >= 1`, strictly monotonic per sender) and AAD binding
  `room_code`, `sender_id`, `join_binding`, `epoch`, and `counter`. Plaintext `FN6R\x01` frames,
  unlisted senders, tampered bytes, spoofed sender IDs, duplicate `KeyHello` handshakes for a live
  peer, and replayed counters are rejected fail-closed.
- The host admits a burst of four key handshakes, then recovers one admission every 500 ms.
  It queues one validated request per waiting peer and cancels it on departure. The host rotates
  to `epoch + 1` with a fresh 256-bit `room_key` on each admission and every departure, kick or ban
  of a peer with a key. This prevents `(key, nonce)` reuse even if a
  relay reassigns a departed peer ID. Dropping or evicting a peer strips it immediately from both
  `current` and `previous` epoch `allowed_senders` (blocking old-epoch injection after eviction),
  and each of up to 32 previous epochs expires independently after `PREVIOUS_EPOCH_GRACE` (`5 s`).

The supervisor admits at most 24 latency and version messages per second and stops admitting
them at 190 total sends in a sliding second. It coalesces roster updates above 12 per second
and waits for room for every copy of a match frame before draining its inputs. The 200-message
threshold for frames and rosters leaves space below the relay's 240-message limit for immediate
key changes and match control. The hosted relay defaults to 240 messages and 1 MiB
(`MAX_BYTES_PER_SEC = 1048576`) per socket per fixed one-second window. At four-player
match start, the host can send each of three guests a 128 KiB FlashRAM save and a 32 KiB
Controller Pak save (491,520 bytes total). The limit leaves room for voice and control
traffic while bounding malicious broadcast fan-out. The relay closes only the over-limit
sender with code 1008 before forwarding the excess message. Packet decode errors produce
at most one diagnostic per room per second.

**No message carries a ROM, a patch, generated code or an asset.** A room names its game by SHA-256,
header game code and title. Each app looks for that game in its own library and reports one of: has
the game, has a different version (same media and cartridge ID, other contents), or is missing it.
The host cannot start while a seated member lacks the exact game. A member who only watches may lack
it; that member receives control messages and nothing else.

Match frames and saves are addressed to each player and never broadcast. The relay lets a newcomer in
before the other apps hear of it, so a broadcast could reach a member who does not have the game. For
the same reason the relay does not give a departed member's ID to the next newcomer.

Chat lines hold at most 280 characters. Control and text-direction characters are removed before
sending, and a received line that contains them is refused.

### Host-synced cheats

Every room and every game selection starts with **Cheats: Off (host disallowed)**.
Only the host can opt in from the lobby. The encrypted roster carries a snapshot of
enabled GameShark sections. Invites and the public directory have no live policy.
After connecting to the relay, desktop guests see the exact list before accepting
membership. Anyone already in the room must also accept active cheats before playing.
The lobby and Quick Drawer show **Host Cheats Active (N)** with the names, and a
small on-screen indicator stays visible in play. The policy is fixed from proposal
through match end. Runners ignore local cheat files, including the host's.

The canonical text is at most 4096 bytes with up to 32 printable ASCII names of
1 to 64 bytes each. Names exclude brackets and comment markers. Codes use uppercase
hexadecimal pairs, one per line. Only constant writes (`80`, `81`, `A0`, `A1`),
repeaters (`50`) and memory conditions (`D0` through `D3`) are allowed. Local GS
button writes (`88`, `89`) cannot synchronize and are rejected. Synced matches use
Instant Play. The ABI validates RDRAM targets and executes at committed VI retraces.

`ConfirmPolicy`, `MatchPropose` and `MatchReady` bind the game, mode, text (including
names) and canonical simulation digest with SHA-256. Each runner reads the confirmed
snapshot over RoomLink and independently recomputes the ABI digest before offering
its simulation settings. A mismatch prevents play. These checks detect disagreement
between cooperating clients. They cannot attest to a modified executable or the
accuracy of a host's descriptions.

### Starting a match

1. `MatchPropose`: the host fixes the match ID, seats and input delay, then sends its save, and its
   Controller Pak if it has one, to each player. A runner starts only after every announced save has
   arrived with the right digest.
2. Each app starts its runner and holds the runner's handshake offer. `MatchReady` sends the offer to
   the host.
3. The host checks each offer against its own with the [semantic fingerprint](#semantic-build-fingerprint)
   rules. The first difference ends the attempt with `MatchRefused`, which names the member and the
   field. No runner reaches its first poll.
4. `MatchStart`: each app lets its runner finish the handshake.

A guest's runner plays in a throwaway profile that holds the host's saves and a copy of the guest's
settings. The guest's own saves are neither read nor written. The host plays from its own profile and
keeps its progress. Runners use a negotiated cold Static AOT binary when every participating peer
reports an identical cold-AOT build key (without machine-local `PlayObserved` pages), and fall back
to `--no-native` (`dynamic`) otherwise.

The input delay covers half the slowest round trip between any two members, plus 8 ms and one poll,
between 2 and 15 polls. The indicator shows delay and ping in milliseconds, counting one poll
per 60 Hz field. A match that negotiated [rollback](#negotiation) subtracts one poll, leaving at
least one. No released app negotiates it yet.

### During a match

An app is its runner's opposite peer in the two-party protocol and answers for every port the runner
does not own. It forwards the runner's pads and digests to the other apps, and gives the runner the
others' pads once all of them have arrived. It compares every member's digest at every poll. The
runner sees either the agreed digest or a differing one, and in that case stops at that poll.
`Desync` then ends the match for everyone. With three or more players it names the one whose game
differs from all the others.

A player who quits, crashes, is kicked/banned, goes silent for 8 seconds, or stalls the lockstep
input window past `STALL_EVICT_LIMIT` (10 seconds, even while continuing to answer `Ping`/`Pong`
keepalives) is dropped:

1. `SeatFreeze`: the others stop accepting that player's input.
2. `SeatFrozen`: each reports what it holds from the player.
3. `SeatDrop`: the host picks the first poll that nobody holds input for and sends the input some
   members missed. From that poll on the port reads as an idle controller.

While a seated peer blocks `next_remote_input` past `STALL_GRACE` (1.5 seconds), `RoomView.stall`
exposes `StallAttribution` (`poll`, `members`, `stalled_ms`, `evict_in_ms`, `paused`) and marks
`MemberView.stalled = true` so the HUD clearly attributes the stall (`RoomView::explain_stall()`)
until the peer recovers or is evicted at `STALL_EVICT_LIMIT` (`GoneReason::Stalled`).

All survivors thus run the same input sequence, even if the player's last frame reached only one of
them. This also applies when the host's own game crashes.

If a game waits for more than 100 ms, its audio fades out over 45 ms and returns over 30 ms. This is
presentation only; guest audio timing is unaffected.

### Entering a room

The relay issues a six-character code and a host secret. **Play Online** opens
the Multiplayer screen. Choose **Unlisted** (the default), **Invite Only** or
**Public**, then select **Host Room**. Invite Only requires a join key.
**Custom Relay (Advanced)** holds the relay address and presets. **Join Room**
opens the same invite checks as a pasted link in the library. A custom relay
in an invite still requires confirmation before connecting. In a private link such as `https://fn64.app/join/<CODE>#key=<KEY>&psk=<64-hex>`,
the client keeps the 256-bit encryption secret (`psk`) separate from the relay join key.
The Join field accepts codes, web links, native `fn64://join/` links, and legacy
`fn64://room/` links with a query join key and a client secret in the fragment. It masks
`key` and `psk` values even in incomplete links and links with percent-encoded separators,
preserving cursor positions with one bullet per input character.

Creating a room is capped at 30 per ten minutes per IP bucket (`429`), and relays with
`CREATE_POW_BITS > 0` (16 bits on the public Worker) return `428` so `WsRelayTransport` silently
fetches a single-use `GET /challenge` nonce and retries with `X-Fn64-Pow` (~20–50 ms, no CAPTCHA
UI). A second connection as host without the host secret gets `403`, banned peers get `403`
(`banned_from_room`) for the lifetime of the room, and 20 failed joins from one IP address within
ten minutes get `429`. `wss://` connections use rustls and the system's root certificates.

### Hosted relay abuse controls

The Worker validates paths, methods, codes, query keys and values, WebSocket upgrades,
token syntax, PoW difficulty and lobby JSON before any Durable Object lookup.
Only lobby PUT accepts a body (2048 bytes, checked while streaming).
`GET /health` stays local. Optional Workers rate limits use the same IPv4 or
IPv6 /64 bucket as `JoinLimiter`. A burst refusal returns `429` without waking
an object. The stored windows, single-use challenges, room authority and
four-peer, 140 KiB message and 1 MiB/s per-peer limits still apply.

The [relay runbook](../infra/fn64-relay/README.md#zone-waf-rules) gives the
dashboard steps. Configure these zone WAF rules by IP over 10 seconds, all
methods, with Block (HTTP `429`) for 10 seconds. The Worker thresholds apply
separately per location. These are configuration targets, not live measurements.

| WAF expression | WAF requests / 10 s | Worker requests / 10 s |
|---|---:|---:|
| `(http.host eq "relay.fn64.app" and http.request.uri.path eq "/challenge")` | 12 | 8 |
| `(http.host eq "relay.fn64.app" and (http.request.uri.path eq "/lobby" or starts_with(http.request.uri.path, "/lobby/")))` | 40 | 30 |
| `(http.host eq "relay.fn64.app" and (http.request.uri.path eq "/room" or starts_with(http.request.uri.path, "/room/")))` | 30 | 20 |

Set billing-cycle warning / urgent alerts at 500,000 / 800,000 Durable Objects
requests, 200,000 / 320,000 GB-s of duration and 25,000,000 / 40,000,000 SQLite
rows written. Compare sampled `relay_edge` sums of `edge_reject` and `do_wakes`
by route and status. The latter counts Worker stub lookups, not billed requests.
Neither counter includes IPs, room codes or credentials.

### Hash-matched public room directory (`LOBBY`)

Choose **Multiplayer → Public → Host Room** to list a game. **Open Rooms** in Multiplayer
or the library opens the join dialog and fetches matches in the background. Selecting
a row fills the room code and starts the same preflight as a pasted invite.

Hosts may explicitly opt a non-private room (`RoomTarget::Create { private: false, public_listing: Some(meta) }`)
into the relay's bounded `LOBBY` directory (`PublicLobby` Durable Object on Cloudflare Workers,
mirrored by `fn64-relay-local`):

- **Hash-only privacy guarantee:** public directory records carry ONLY `room_code`, `rom_sha256`
  (64 lowercase hex characters), `protocol_version` (`SIMULATION_PROTOCOL_VERSION`),
  `room_protocol_version` (`ROOM_PROTOCOL_VERSION`), sanitized `region` (<= 16 printable ASCII
  chars), `seats_filled`, `seats_max`, `cold_aot_ready`, `voice_enabled`, optional
  `cheats_enabled` and `in_match` booleans (defaulting to `false`), sanitized `host_name`
  (<= 24 printable chars with control chars and Unicode `\p{Cf}` format/bidi characters stripped;
  unpaired UTF-16 surrogates rejected with `400`), `created_at_ms`, and `updated_at_ms`. Unknown
  JSON fields on `PUT /lobby/<CODE>` are rejected fail-closed (`400`). **Zero game titles, box
  art, or ROM bytes ever touch the relay**, and host secrets and internal IP rate-limit buckets are
  **never returned** in directory responses.
- **Local library hash matching:** guests query `GET /lobby` (with optional `?rom_sha256=`,
  `?protocol_version=`, `?room_protocol_version=`, and `?region=` filters) via
  `fn64_net::room::fetch_public_rooms()` (which parses rows resiliently so one malformed row never
  breaks the directory) and classify entries strictly locally against their own indexed ROM hashes
  using `fn64_net::room::classify_lobby_rooms()` / `match_rooms_to_library()` (and
  `room_ui::resolve_all_public_lobby_entries()` for the direct Online lobby browser with local
  title display and `Unknown ROM (SHA ...xxxx)` fallback for missing ROMs). Mismatched ROM hashes,
  mismatched simulation/room protocol versions, full rooms, and `in_match` rooms are classified
  locally (`LibraryMatchStatus::InMatch` / `WrongVersion` / `MissingRom` / `Full`).
- **Host authority & automatic lifecycle:** `PUT /lobby/<CODE>` and `DELETE /lobby/<CODE>` are
  rate-limited per IP bucket before waking `RelayRoom` (`30` mutations per `60 s` -> `429`), then
  verified in constant time against the live `RelayRoom`'s `host_secret` (guests and wrong secrets
  fail closed with `403`; private rooms fail closed with `403 private_room_cannot_be_listed`).
  Identical unchanged heartbeats within `10 s` return `200` without rewriting storage. `RoomClient`
  heartbeats every 30 s while in `MatchPhase::Lobby`, updates seat counts automatically, and
  unlists on match start or room close without blocking `Drop`; `RelayRoom` also auto-unlists on
  host disconnect or idle timeout, and `PublicLobby` enforces a 90 s heartbeat TTL via lazy pruning
  and throttled alarm cleanup.
- **Anti-DoS caps:** at most `256` active listings globally (`503 lobby_capacity_reached`), at most
  `2` active listings per normalized IP bucket (`429 per_ip_lobby_cap_exceeded`; IPv6 `/64`), at
  most `120` `GET /lobby` queries per IP bucket per 60 s (`429`), and at most `30`
  `PUT`/`DELETE /lobby/<CODE>` mutations per IP bucket per 60 s (`429`, metered in `JoinLimiter`
  before waking `RelayRoom` or `LOBBY`).

### Built-in room voice chat

In the lobby and the in-game **Tab** drawer, **Mute Mic** and **Deafen** affect
your own audio. **Mute Peer** and volume adjust local playback for one member.
Hosts can also use **Mute Room** on a member to block their chat and voice for
everyone, **Kick** to remove them, or **Ban** followed by **Confirm Ban** to
prevent rejoining until the room closes. The confirmation expires after four seconds.

**Open Mic** disables the **PTT** button. In the lobby or the quick drawer’s Online Room view, focus
PTT and hold the controller’s confirm button to talk. Releasing the button or moving focus
off PTT stops transmission in push-to-talk mode. Opening Settings or losing window focus releases
Talk over the room link immediately, even when the drawer cannot draw another frame.
The supervisor drops voice until the room key is established
and passes voice frames to the mixer only for authenticated roster members who are not host-muted.
Dropping a host-muted frame clears that sender's jitter buffer while preserving local mute and
volume. The next accepted frame starts a fresh sequence even after a gap of 32,768 frames or more.

Rooms include optional voice chat routed through the existing room WebSocket (`KIND_VOICE_FRAME = 4`)
with zero external voice servers, zero peer-IP exposure, and no relay wire-format change
(`infra/fn64-relay` forwards opaque `0xF7` binary frames verbatim, so the deployed Worker supports
room voice without redeploying):

- **Codec:** Pure-Rust 16 kHz wideband mono IMA-ADPCM behind a typed `VoiceCodecId` enum (`1` =
  `ImaAdpcm16kMono`). Each 20 ms frame (320 samples) encodes into a self-contained 164-byte payload
  (~65.6 kbps) with its own predictor and step index so packet loss never corrupts later frames and
  builds stay zero-C across macOS, Linux, Windows MSVC, and Android.
- **Rate budget & lockstep priority:** Outbound voice frames are broadcast (`dest = 0xFF`, 1 relay
  message per 20 ms regardless of room size) and capped at 50 pkt/s inside a sliding 1-second
  `RelayRateBudget` (`<= 190` total outbound messages/s, reserving headroom below the relay's
  `MAX_MSGS_PER_SEC = 240` cutoff even during match-start bursts). Excess voice packets are dropped
  best-effort and never block or delay lockstep inputs or control messages.
- **Privacy & controls:** Capture defaults strictly to `VoiceMode::Muted` on room join — no host
  microphone stream is opened until the player unmutes into `PushToTalk` or `OpenMic` (RMS VAD gate
  with hysteresis and 240 ms hangover). `Deafen` silences all incoming peers and forces outbound
  capture off. If a runner process exits, crashes, or drops its `RoomLink` while holding
  Push-to-Talk, the room supervisor immediately releases Push-to-Talk so the mic cannot stay stuck
  open. Per-peer mute, per-peer volume (`0%..=200%`), on-demand input device refresh/selection, and
  live speaking indicators are available in the Multiplayer lobby. The in-game Couch Drawer
  routes voice and per-peer controls over `RoomLink`. Players can also bind a Push-to-Talk
  keyboard key (default `V` when unbound to game controls) and/or gamepad button in
  **Controllers & Paks** or **Online Room** (persisted as `ptt_key` and `ptt_gamepad_button`
  in `input.toml`) to talk mid-match without opening the drawer; losing window focus releases
  Push-to-Talk immediately. Change input devices in the lobby.
- **Zero simulation coupling:** Voice capture, per-peer jitter buffering (2-frame / 40 ms prime,
  6-frame drop-oldest burst cap, smooth fade-to-silence concealment), mixing, and its dedicated
  `cpal` playback stream run off the guest emulation/lockstep thread and separate from the game
  audio `CpalBackend` and its underrun counters. All blocking `cpal` device enumeration and stream
  open/reopen calls run on a dedicated `fn64-voice-io` background worker thread with exponential
  reopen backoff (`250 ms` to `5 s`) and zero-allocation real-time audio callbacks, so audio device
  probing never stalls lockstep relay. Device enumeration runs only on explicit user/UI refresh in
  the lobby, never periodically while muted or during a match. Machines without a microphone or
  output device degrade cleanly with a status note.

### Room evidence

`cargo test -p fn64-net --test room_voice` exercises synthetic 440 Hz PCM across 2-peer and 4-peer
loopback `RoomClient` sessions over `fn64-relay-local` (zero hardware audio required), verifying the
muted privacy default, PTT/OpenMic VAD gating, per-peer mute isolation, deafen inbound/outbound
silence, and 4-peer concurrent lockstep input/digest parity with zero desyncs or stalls.

`cargo test -p fn64-net --test room_match` runs four apps against `fn64-relay-local` through the fault
proxy. Each supervises a real child process that speaks `FN64NP01` around a SHA-256 chain, so no ROM is
involved:

- Four members commit 3,600 polls with equal digests while every member's chat arrives in order at
  the other three. Between two members the proxy adds 80 ms one way, up to 20 ms of jitter, and 2%
  loss. The relay runs on TCP, so a lost chunk appears as one round trip of extra delay for
  everything behind it.
- `kill -9` on a guest's runner, and in a second case on the host's, leaves four apps in the room with
  working chat. The other three finish with equal digests, and the lost port goes idle at the same
  poll for all of them.
- A policy mismatch on one member stops all four runners before their first poll and names that member
  and field on all four screens.

`cargo run --release -p fn64-net --example room_soak` does the same with real `fn64` processes and a
ROM you supply on a local relay. On one Apple silicon Mac with 30 ms one way between members, four muted
runners played 1,800 fields and committed 873 polls with equal digests in 45 s; two runners took
40 s. The first launch of a new build took 72 s, and the cause was not isolated. Killing one of four runners
12 s into a 900-field match left the other three with 423 equal polls. These timings
apply only to that local setup.

### Limits

- A controller port cannot change hands during a match. The runner's handshake fixes which ports it
  samples.
- Nobody can join a running match; newcomers wait in the room.
- A lost relay connection ends the room for that member. The host secret would let a host return, but
  the app does not do so yet.
- `fn64-relay-local`'s two-party `LockstepNetplaySession`, with its mid-match port handoff and Direct
  LAN transport, is tested but not used by the app.

### Two-process evidence

`cargo test -p fn64-shell --test netplay_two_process_soak` launches two
independent OS processes with actual loopback UDP sockets and separate ABI
executors and 8 MiB RDRAM allocations. Both children keep their ephemeral
sockets bound while handing their addresses to the other child. The guest
waits for the host's first offer and then delays its handshake by 360 ms
(exceeding the default 12-offer 300 ms ceiling). On macOS and Linux, it
reserves its port with a connected UDP source filter during that delay. A host
offer to the filtered socket can receive an ICMP port-unreachable reply while
the guest still owns the port. A local macOS socket probe observed
`ConnectionRefused` during the filter interval and delivery after reconnecting
to the host.

The success case drives 64 two-port Joybus `0x01` polls with a delay of two.
It forces an authoritative SI wait, mutates each RDRAM from both Joybus
responses, and adds different unused live pad values on each peer. The
parent compares all 64 committed digests and the final digest with zero
differences. A second case rejects incompatible policy on both peers before
the first poll. A third flips one RDRAM bit on the guest after committing poll
20 and before capture. Both peers report poll 20 and the same two differing
digests from opposite perspectives. That fixture stops scheduling additional
polls at the injection point so it can check both reports at that boundary.
An additional eight-poll case uses zero delay, the minimum two-slot window,
and a guest that owns no ports. All eight digests and the final digest match.

### Real-game evidence

`scripts/netplay-loopback-soak.py --rom <path> --fields 36000` starts the bridge
and two `fn64` processes with separate empty profiles and no audio. It passes
only if both runners finish every field, all committed polls were compared by
both runners and by the bridge, and no digest differed. Measured on 2026-12-23
on one Apple silicon Mac, release build, `dynamic` execution, `wgpu` renderer, delay
2, with other builds running:

| Workload | Fields | Digests compared | Mismatches | Seconds | Polls/s | Digest µs (mean / p50 / p99 / max) |
| --- | --- | --- | --- | --- | --- | --- |
| Title A, polls every field | 36,000 | 35,997 | 0 | 642.5 | 56.03 | 3710 / 3570 / 4933 / 12126 |
| Title A, polls every field | 1,800 | 1,797 | 0 | 30.3 | 59.27 | 2939 / 2859 / 3369 / 9600 |
| Title B, polls every 2–3 fields | 1,800 | 753 | 0 | 35.3 | 21.33 | 3706 / 3564 / 4759 / 7051 |

Digest and rate columns are the host's. At one poll per field the digest takes
about a fifth of the 16.7 ms field, so the long run fell short of full speed on
the loaded machine. Giving the guest a different ROM ends both runners before
their first poll, and the bridge prints both ROM digests. The input script
presses buttons blindly; which scenes it reached was not recorded.

## Remaining integration and explicit nonclaims

- **No linked-game netplay run yet:** The two-process soak covers
  `NetplaySession` and the raw SI/PIF + 8 MiB RDRAM path, and `fn64-abi` unit
  tests cover `resume_held_controller_time_target` across `D < T` commits. The
  `#[cfg(fn64_game_linked)]` shell pump (`pump_field`, `boot_step`, `emu_pump`,
  `schedule`) has no automated linked-ROM test yet, and no two-process session
  has been run with a linked C or Rust game.
- **Cross-platform determinism** remains unverified. The two-process measurements
  above used one executable on one Mac. The live relay results do not establish
  agreement between independently compiled builds, across CPU architectures,
  or between Windows and macOS. A matching fingerprint permits a session to
  start. Only the subsequent poll comparisons test agreement during play.
- **Native execution** requires matching [cold builds](#starting-a-match) in a
  room. The public totals do not break down results by execution mode. For a
  direct two-process test with mixed installs, pass `--no-native` to both peers.
- **Guest-initiated time advances:** Guest-initiated advances (for example,
  EEPROM busy-wait shims) still trap if they reach a poll whose input has not
  arrived.
- **Transport scope:** The shell's lockstep pump uses loopback UDP; a
  [room](#online-rooms) carries it over the relay. The settings overlay's older
  Netplay tab still shows lobby defaults and refuses its Host/Join/Swap/Export
  actions. Direct LAN play, peer discovery, NAT traversal, and bounded
  duplicate-receipt history remain future stages.
- **Bounded history:** The ABI retains only the most recently committed poll,
  the coordinator compares within a bounded window, and the UDP adapter's
  duplicate receipt history still grows with session length.

## Record/replay role

`RecordingInputSource` appends only bundles successfully consumed by the
wrapped source. A missing poll records nothing. `ReplayInputSource` requires
the same session, active ports, and contiguous next ordinal and fails when the
recording ends. This gives SI integration a deterministic local oracle for
the input stream accepted through the UDP adapter.

`netplay_record_replay_is_byte_identical_across_multi_port_polls_and_missing_waits`
records a six-poll, three-port session through the gate, with waits and a
reordered arrival, then replays the recording with no waits and different live
input. Per-poll chained digests (committed bundle, PIF RAM, guest pad bytes,
guest time) and the final RDRAM/SI/PIF-identity digest match exactly. Changing
one bit in one bundle changes the digest from that poll on. An exhausted
replay, a wrong session, a wrong port set, and a conflicting duplicate each
stop with the exact `InputSourceError` and leave the ordinal where it was.

The recording retains authoritative complete bundles. UDP captures retain
peer contributions and transport events such as retries. The host can compare
successful polls against a recording independently of packet arrival order.

## Live lockstep and experimental rollback

**Online rooms still play delayed lockstep.** Rollback of up to two guest fields is an
experimental capability in room protocol 5, off unless asked for. PR 1 of #1502 added the
socket-free `fn64_session::rollback` engine. PR 2a adds the negotiation, the coordinator in
`fn64-net::room` and multi-peer proofs on both sides. No shipped app calls
`RoomService::set_rollback_support`, so every room negotiates zero fields, and there is no desktop
setting for it. Before an app may offer support, these must exist:

- **Remote input for the runner.** In a speculative match `Lockstep` consumes each merged remote
  bundle as soon as it is complete. `RunnerPort` reads those same bundles to feed the game process,
  so it would find none and the game would wait forever. The coordinator also wants each seat's pads
  as they arrive, which the two-party loopback link does not carry.
- **The negotiated horizon outside the room service.** Neither `RoomView` nor the runner launch
  carries it, so the runner cannot choose its engine and the status line cannot name the mode.
- **A desktop runner on `Rollback`.** The shell's loop still boots and pumps the ordinary session.
  It also needs the confirmed audio, rumble and save outputs, and a presentation reset on a rewind.
- **Live proof.** Nothing here has run between two machines, and no test drives a 60 or 120 Hz
  window over a rollback match. Smooth motion stays [suspended online](SETTINGS.md).

### Negotiation

`max_speculative_fields` is 0, 1 or 2. Zero is delayed lockstep.

1. The host opts in with `RoomCommand::SetRollback`. Only then does it send `RollbackProbe`, with
   `ROLLBACK_CAPABILITY_VERSION = 1`, to each member and to later newcomers.
2. A member that speaks this version and can rewind answers `RollbackSupport` with its own cap. The
   host stores at most two fields, whatever the answer claims.
   Everyone else stays silent. An app from before rollback cannot decode the probe and drops it.
3. At `MatchPropose` the host takes the least of its opt-in, its own support and the support of
   every player. A watcher's runner also plays the match, so it counts. One silent player, or another
   capability version, yields zero. A watcher without the game has no runner and does not count. If
   its app cannot decode the proposal, it stays in the room as a bystander of the match.

A nonzero result travels beside the plan in `MatchPropose`. A zero result is left out, so the
proposal has the bytes that protocol 5 always wrote, and `ROOM_PROTOCOL_VERSION` stays 5. A
proposal above two fields does not decode. A member that did not offer as many fields as a proposal
names leaves the room with an explanation.

### Checkpoint boundary

As described in the [design](DESIGN.md), the GuestKernel catalog can park
at a resumable block boundary. A whole-function native coroutine cannot
resume from an arbitrary instruction. `Rollback::start` boots the dynamic
GuestKernel catalog with in-memory media and checks the concrete wgpu
backend for `MaterializeHostDigest` before installing it. It refuses
`DeferredGpuResident`. Manual saves still report
`Unsupported("a netplay session is running")` throughout authoritative play.

The internal ABI guard reuses the parked machine owners behind the
[v26 save format](SAVE-FORMAT.md). No save file is written or loaded.
Each slot holds a detached 8 MiB RDRAM copy, up to 4 MiB of encoded owners
(CPU, executor, devices, DMA, RSP, RDP and media), the exact catalog exit,
SI poll and port ordinals, last commit, wait and held time target. The
coordinator records the input cursor, VI age and pending audio cut. Restore
joins an outstanding RSP graphics batch on the abandoned timeline before
replacing RDRAM and RDP state. Otherwise a correction at a VI edge could
wait forever for the next guest deadline while the pump is stopped.
Restore invalidates abandoned renderer contents and both pending VI deliveries.
An open step, unresolved GPU work or a checkpoint over budget prevents
prediction. The caller can submit authority at the same held poll and retry.

A wrong prediction can crash the guest, which strands its coroutine inside the
faulting instruction. Capture refuses that state. Restore unwinds the dead
coroutine, parks a new one on a masked idle loop and installs the checkpoint over it.
Restore decodes the whole checkpoint, including the renderer's part, and checks it against the
session first. The check never asks the renderer, which may still be drawing. A damaged or foreign
checkpoint is refused with the crashed guest, its input gate and RDRAM untouched. It then joins an
outstanding RSP batch, and only after that replaces the coroutine. If a later step fails, the
original crash is latched again.

### Prediction and publication

The ring retains four poll positions. Each missing seat repeats its previous
pad. An unseeded seat waits. The oldest outstanding prediction stops the pump
after the negotiated number of guest VI fields even when no new poll occurs. A
guest that polls more than twice per field fills the ring and waits earlier. A
prediction that turned the VI off is bounded by 2,000,000 CPU cycles per field,
which is longer than an NTSC or PAL field. A stale correction returns `Horizon`.

A disagreement rewinds the earliest affected poll, drops the unpublished suffix
and replays the seat log until the same field has elapsed. The corrected guest
may poll at other instants, so replay does not expect the abandoned timeline's
boundary. Replay has no input sampler, socket, file store or audio device.

If the guest crashes or halts while a prediction is outstanding, `advance` reports
`Faulted` and runs nothing more. A correction rewinds the crash. Authority that
agrees with the prediction makes it the real `Error::Guest`.

`drain_confirmed` releases each contiguous confirmed poll once, including
its digest, guest AI events and PCM, and the changed cartridge and Controller Pak images
of all four ports. Rumble is a log of motor changes on every port with their device
times, sampled after each scheduler step, so a pulse between two polls is kept. An on and
off inside one PIF packet has no duration in the device model and is not reported.
Each pending batch holds at most 1,024 audio events, 1,024 motor changes and
131,072 signed 16-bit samples. Overflow refuses the next poll before the guest
receives it, and only a rewind past the overflow clears it. Device padding,
playback scheduling and the live audio reserve remain outside this proof.

### Speculation coordinator

`Speculation` in `fn64-net::room` orders one member's work against a `SeatLog` of
authoritative pads and a `SpeculativeEngine`. It has no socket, clock or emulator.

- Each local pad is sampled and sent once, `delay` polls ahead. A rewind never moves that cursor
  back. The first `delay` polls are idle for every seat, so nobody waits for them.
- A seat's pads reach the engine in poll order. `Lockstep::speculative` keeps a pad that arrived
  ahead of a gap but hides it until the gap fills. Otherwise a member could play input that
  everyone else replaces with an idle pad when its sender is dropped.
- Digests are released in poll order, only for polls that authority alone produced, and go through
  the same per-poll comparison as delayed lockstep.
- At the horizon a step returns `Stalled` with the poll and the missing seats. The stall is counted
  once, with its length in steps. Play resumes with the first step that can run.
- A member that stays away is dropped by the [existing rules](#during-a-match). Its idle pads are
  then the authority the survivors were waiting for. Ending the match also ends the wait.

### Synthetic evidence

`rollback_determinism_matrix` runs a synthetic GuestKernel program whose
Joybus response affects AI, RDP, rumble and EEPROM. Capture alone, a failed
capture, and one- and two-field corrections each matched the uncaptured
baseline across nine ordered poll digests, 12,288 PCM samples, six post-VI
images, eight motor changes and eight save changes. An uncorrected wrong
pad changed all five outputs.

`rollback_corrects_an_rsp_batch_spanning_vi` forces a threaded RSP batch
across each VI edge. Capture still refused the outstanding batch. All ten
consecutive corrections matched the on-time run across twelve poll digests,
the AI event stream and 16,384 PCM samples.
`rollback_speculative_crash_while_an_rsp_batch_renders` crashes the guest in the retrace handler
while such a batch is in flight. The corrected run equals the on-time run in all ten poll digests
and every published output.

The engine tests also force each of these against an on-time run of the same guest: a
correction that removes a poll, seen from four stopping points; a crash in guest code and a host
device fault during a prediction; a prediction without video; an overflowed prediction; and
rumble pulses and Controller Pak writes on all four ports.

`rollback::tests::peers` plays whole rooms. Each of two or four peers is a process with its own
synthetic GuestKernel session and the coordinator above, compiled from the `fn64-net` source. The parent
process is the network. It counts time in fields and gives every packet its own latency, so packets
overtake each other. Each peer publishes 24 polls and must match one process that held every
seat and never predicted: poll digests, AI events, PCM, motor changes with their times, EEPROM
and Controller Pak images. Counts are per peer.

| Room | Packets on time / 1 / 2 fields late | Corrections, 2 peers | Corrections, 4 peers | Stalls |
| --- | --- | --- | --- | --- |
| 1 field | 22 / 30 / 0 and 145 / 167 / 0 | 11, 16 | 21, 21, 20, 22 | 0 |
| 2 fields | 18 / 18 / 16 and 122 / 107 / 95 | 13, 15 | 21, 22, 20, 23 | 0 |
| 2 fields, every wrong pad crashes the guest | 17 / 18 / 16 and 120 / 106 / 92 | 15, 13 | 23, 27, 23, 25 | 3 to 8 |
| 2 fields, pads move the poll cadence | 16 / 18 / 16 and 120 / 106 / 92 | 8, 15 | 16, 23, 15, 18 | 0 |
| 2 fields, one pad 8 fields late | all but that one on time | 1, 13 | 1, 13, 1, 1 | 1 |
| Not negotiated, delay 2 | all on time | 0 | 0 | 0 |

The first two rows ran once with Rumble Paks and once with Controller Paks, with equal counts.
The `fn64-net` tests `room::service::tests::rollback` run the coordinator and `Lockstep` inside
two- to four-member rooms with a synthetic game: the negotiation matrix, unchanged lockstep wire
traffic, an older member, reordered frames, a watcher, an older watcher without the game, a stall, an
eviction and a match that ends mid-stall.

These rooms ran on one Windows PC with a synthetic guest and a simulated network. They do not show
that a commercial game stays eligible for checkpoints, that replay meets a frame deadline,
or that the relay path works between machines.

Run the release measurement with
`FN64_ROLLBACK_TIMINGS=1 scripts/pipeline-slot.sh cargo test --release --locked -p fn64-session --lib rollback_ring_reuses_storage_and_measures_replay -- --nocapture`.
After four warmup polls on Studio (Apple M5 Max, macOS 27.2.1), 128 of 128
synthetic SI waits qualified.
Each payload measured 8,726,518 bytes with 12,583,272 bytes reserved per
checkpoint. The four slots and shared 4 MiB encoding scratch retained their
addresses and capacities. The runtime and renderer still allocate temporary
snapshots and decoded state. This test measures ring reuse only.

| Release time in ms | p50 | p95 | p99 | Max |
| --- | ---: | ---: | ---: | ---: |
| Capture | 0.188 | 0.215 | 0.223 | 0.227 |
| Restore | 0.383 | 0.405 | 0.447 | 0.489 |
| Replay from one SI wait to the next, including digest | 6.674 | 6.707 | 6.767 | 6.863 |
| Digest alone | 0.209 | 0.218 | 0.225 | 0.227 |

Two replay fields plus a live field in 16.67 ms with 2 ms overhead allow
4.89 ms per field on average. Even the synthetic median exceeded that budget.
This run establishes neither deadline recovery nor live checkpoint availability.

## Staged path

1. **Done:** Authoritative SI read admission with local record/replay identity.
2. **Done:** Fail-closed ABI simulation digest at a committed boundary.
3. **Done:** Socket-free delayed-bundle exchange and per-poll digest comparison.
4. **Done:** Versioned loopback UDP, strict handshake, configurable retry
   policy, and two real endpoints under relay-injected faults.
5. **Done:** Four-seat rooms over the WebSocket relay, with text chat and supervised runners.
6. **Partial (wiring, synthetic two-process soak and desktop Instant Play
   playback done; linked-game playback and LAN sockets pending):** Interactive
   shell CLI/pump wiring, a ROM-free, separate-process loopback differential
   with real SI/PIF polls and digest comparison, and the bridged real-game soak. Real linked-game two-process session evidence (including
   rendering and VI pacing) and non-loopback LAN support remain open.

None of those stages should couple renderer presentation or audio-device
delivery to simulation advancement. Render and host audio are consumers of
committed simulation state; controller input is an authority boundary.
