# Deterministic multiplayer-input foundation

The authoritative SI/PIF poll gate, simulation-state digest, delayed-lockstep
coordinator, and two-peer loopback UDP adapter are implemented. ROM-free ABI
tests exercise two independent simulations. Separate runtime tests exercise
real UDP sockets through a fault-injecting relay with deterministic inputs and
fixture digests. Shell integration and internet sessions remain future stages.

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
  the 64-byte PIF block with the same decoder and command-shape rules the
  executor uses, from either a Controller Manager start (`osContStartReadData`)
  or a raw DRAM-to-PIF transfer. Queries, accessory traffic, EEPROM, and VRU
  commands are not polls and consume nothing. If any channel in the packet is
  malformed or overruns PIF RAM (including a malformed `0x01` or any bad
  channel preceding a valid `1/4` read), preflight stops immediately without
  consulting the source or reporting `Missing`, and execution traps loudly on
  that channel.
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
  missing, so no guest can observe an instant a replay never shows.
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
`fn64-sim-state-digest-v1` domain. Fixed-width encodings, explicit enum tags,
and length-prefixed fields make the digest independent of Rust layout and map
insertion order. Event and queue ordering is preserved.

The digest covers the eight MiB of physical RDRAM in logical guest-byte order,
the virtual clock and CP0 timer state, the guest-visible `FPC_CSR` register,
scheduled OS timers, and the executor's representable thread, interrupt, and
message-queue state. It binds MI, SI/PIF, PI, VI, AI, SP, and DP registers,
RSP memory and exposed interpreter registers, queued device events and
deadlines, PI/SI manager completion latches, cartridge save bytes, pending
EEPROM writes, and the FlashRAM command sequencer.
Controller identities, rumble, Controller Pak memory, Transfer Pak state, VRU
state, and the last committed bundle and read ordinals also enter the digest.
The poll gate contributes its session, fixed port set, poll counts, and next
poll ordinal.

The digest requires an installed authoritative gate and a registered physical
RDRAM device. An input wait, poisoned source, uncommitted time target, active
guest, or in-flight renderer or RSP transaction returns a typed error. Digest
capture leaves the source, guest clock, and devices at the same boundary.
Per-poll digest runtime over 8 MiB of RDRAM has not been benchmarked yet, so
choosing per-poll vs. periodic cadence belongs to the session layer.

Live `PifModel` pad samples, future input ingress, wait retry counts, host
pointers and file paths, wall-clock timestamps, and renderer, audio, and trace
diagnostics are excluded. Also currently excluded (and therefore outside this
digest's authority): native coroutine stacks, execution state held only by a
recompiler or renderer backend, compatibility `MmioSpace` fallback registers
not owned by `DeviceFabric` (such as `MI_MODE` at `0xA430_0000`),
`GRAPHICS_TASK_EXECUTION_POLICY`, `RspArchitecturalState`'s internal
`rdram_read_epoch` / `rdram_before_images` / `rdram_storage_identity` replay
metadata, and program compatibility policy. The digest compares the exposed
runtime state after commitment, including guest-visible renderer or audio
writes already published to RDRAM.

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
fingerprint of the runtime build and exact linked game program, television
standard, active ports and their ownership, input delay, reorder capacity, and
`SimulationPolicyDigest`. The caller supplies the fingerprints. The policy
commitment covers gameplay-affecting configuration such as initial accessory
configuration and compatibility or timing policy. Include renderer settings
in that commitment when they affect guest-visible timing or state.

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

## Remaining integration

- The shell does not install the gate or check `controller_input_wait()`. A
  pump that treats `run_one_step() == false` as idle and calls
  `advance_virtual_time` will spin on the wait without progress until input
  arrives. The shell pump still needs to install the source, suspend guest
  advancement on a wait, and choose its wall-clock policy.
- Guest-initiated time advances (for example the EEPROM busy-wait shims) cannot
  wait. If one reaches a poll whose input has not arrived, it traps. The
  session layer must keep input ahead of the guest's poll cadence.
- The bundle carries button and stick state only. The session creator still
  needs to construct and verify the program and policy fingerprints from
  the actual runtime, game program, and accessory setup.
- The ABI gate retains only the most recently committed poll as evidence
  (`last_committed_controller_poll()`). The loopback coordinator retains
  digests only while they await comparison within its bounded window.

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

## Why this is not rollback

Delayed lockstep waits for authoritative future inputs. It does not rewind.
The current whole-function execution lane cannot serialize or restore an
arbitrary native coroutine continuation. `docs/DESIGN.md` records this as
"Instruction-exact savestate transplant is NOT REPRESENTABLE here": a saved
PC normally lies inside a recompiled native function, while the lane exposes
only whole-function entry points.

Consequently this module makes no savestate, resynchronization, prediction, or
GGPO-style rollback claim. Generic rollback requires the arbitrary-PC block
lane plus portable state for every runnable/suspended thread and every future-
affecting device. That is a separate architecture program, not an extension of
this input queue.

## Staged path

1. Done: `ControllerInputSource` is integrated at authoritative SI read
   admission, with local record/replay identity proven. The shell and a
   second-process consumer are not wired.
2. Done. The ABI produces a fail-closed simulation digest at a committed
   boundary.
3. Done. The socket-free loopback coordinator exchanges delayed input
   bundles and compares committed per-poll digests.
4. Implemented and verified at the runtime seam with versioned datagrams,
   a strict handshake, and two real loopback endpoints under injected faults.
   A separate-process game run and LAN integration still need host wiring.
5. Pending. Add shell and UI integration, real-game session evidence, internet
   sessions, authentication, peer discovery, relays, and NAT traversal.

None of those stages should couple renderer presentation or audio-device
delivery to simulation advancement. Render and host audio are consumers of
committed simulation state; controller input is an authority boundary.
