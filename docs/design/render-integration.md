# Render integration design

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§1).

### Render integration design

The first render-IR consumer is intentionally a synthetic raw-DPC integration
test, not a replacement for production DPC dispatch. After the ABI-side test
owner validates an exact owned DRAM command capture, `fn64-render` translates
it into one ephemeral `WorkloadPacket`/`DecodedTicket`. Three different owners
then hold the `SubmissionQueue`, reference-renderer
`BackendCompletionAuthority`, and ABI-side `GuestCommitAuthority`. The ABI
guest owner captures an exact-submission preimage while retaining an exclusive
borrow of that live allocation; moving its one immutable snapshot produces a
distinct transaction state that alone can commit. The reference adapter
installs each immutable stream only into that call's shadow image, executes
under transaction-local diagnostic isolation, receipts the exact declared
RDRAM effects, and discards its cloned backend even on success because this
first slice does not yet receipt persistent RDP/TMEM/hidden-bit state. Only a
completion matching the queue, submitted identity and ordinal, transaction
ordinal, byte length, and full live-memory preimage can obtain the guest
receipt and copy bytes back. Rejection or a dropped completion therefore
leaves live RDRAM, the backend template, process-global observations, and
diagnostic files unchanged.

`WorkloadRecord` is content-silent replay data and may be derived before
commit; that construction is not an architectural publication claim. Durable
semantic publication uses `CommittedSemanticWorkloadRecord`, whose private
construction requires a `GuestCommittedTicket`. Architectural raw-DPC
observation publication remains outside this synthetic slice and must acquire
the same committed authority when it is added. The IR ticket API currently
represents cancellation by consuming and dropping the ticket; it does not yet
have an explicit cancellation outcome type.

Production `dispatch_dpc_submission` remains on the compatible
`RenderBackend` atomic path. Its eventual migration order is renderer-staged
completion, `LiveDpcTransaction::commit`, committed semantic publication and
guest-effect application, then DP completion scheduling. The synthetic test
proves the authority placement and rollback mechanism only; it does not yet
prove that production scheduling order.

`LiveDpcTransaction::new` returns its transaction paired with a single
`DpcAckGuard`, and `validate_atomic_completion` consumes that guard. The guard
is move-only (no `Clone`, no `Copy`, no public constructor) and keyed by
`DpcTransactionId`, so validating one transaction's atomic acknowledgment twice
is a compile error rather than a runtime assertion, and a guard handed to the
wrong transaction is a named panic. An acknowledgment that is not awaiting its
acknowledgment -- in practice one poisoned by `DpcScheduledExecution::poison` --
keeps its own loud, named panic. No production path reaches that arm today (the
only non-test `poison()` callers are on a `#[cfg(test)]` type that poisons a
different value; `fn64-abi`'s regression reaches it by poisoning the field
directly), but `poison` is a live `fn64-runtime` API a future backend-rejection
path can call and the phase is not excluded by the type system, so the
alternative would be silently validating un-acknowledged work.

M3.1 introduced `fn64-render-wgpu` as the first native GPU consumer of that
ownership model (`docs/RENDER-WGPU-PORT-PLAN.md`, M3.1). The retired synthetic
fixture admitted one 2x2 RGBA fill with an exact
`CMD_END -> FullSync -> DP interrupt` observation sequence and one 16-byte
journal-declared color-framebuffer effect. Its journal is exactly ordered as
operation-zero command read then operation-one framebuffer write; additional,
reordered, or renumbered accesses are not part of this fixture. Render-IR owns
the canonical effect-byte digest (`WriteContentDigest::FastXxh3`, xxh3-128 for
runtime renderer-to-guest byte transport; cryptographic SHA-256 `ContentDigest`
is retained at conformance wire and frozen-TMEM boundaries) used by both the
pre-existing M1.2 guest staging adapter and wgpu, so identical bytes cannot
acquire backend-specific receipt identities. The backend exclusively borrows its
prewarmed headless
device while one move-only `SubmittedTicket` is in flight, binds that semantic
identity to wgpu's opaque `SubmissionIndex`, and retains its paired
`BackendCompletionAuthority`. It issues a receipt only after the exact indexed
wait shape characterized by the M2.3 native probe, callback observation,
bounded map/readback, and exact byte comparison. This is lifecycle mechanism
evidence only: it does not claim general RDP decode, VI, presentation, RT64
parity, or performance.

M4.0 replaces the next whole-memory temptation with an owned deferred-read
boundary before broader TMEM work begins. Renderer preflight projects every
RDRAM `TmemLoadSource` access from the exact ordered `ResourceJournal` into a
move-only, renderer-neutral plan; it neither borrows nor reads RDRAM. The ABI
memory owner then bounds that plan against the installed physical layout and
copies only the named half-open ranges through fn64's canonical N64Recomp
byte-lane mapping into N64-logical-order owned bytes. Finalization consumes
the plan and capture and requires exact access index, operation ID, resource,
range, order, byte length, and content digest before it can construct a
`WorkloadPacket`. Runtime content identity and read-set comparison use
xxh3-128; the content-silent v3 replay encoding still carries stable per-read
SHA-256 digests, computed only when encoding and checked during cold replay.
The packet identity and replay record bind the resulting read-set identity and
per-read digests; replay must supply the same owned bytes again. A missing,
extra, reordered, overlapping substitute,
layout alias, short/long capture, or digest mutation therefore fails before a
packet or record can be retained. No renderer type retains an RDRAM pointer or
borrow, and the normal capture path allocates only the sum of declared reads,
not an eight-MiB snapshot.

Version 3 is an intentional wire break: its magic, version, workload identity,
and integrity domain all changed together, and the decoder rejects v2 records
rather than treating a record without a guest-read identity as an empty plan.
The cross-language replay golden is mechanically rebound to the v3 bytes;
retained v2 evidence remains interpretable only through its pinned v2
verifier, never through this decoder.

This first slice is an executable synthetic cross-crate mechanism proof. It
does not migrate production DPC dispatch, decode texture commands, populate
TMEM, prove a GPU upload, change guest scheduling, or establish RT64 parity or
performance. `fn64-abi` owns only bounds, byte-lane translation, and capture;
the renderer remains the sole owner of which semantic reads are required.
Provenance: fn64's resource-journal contract above and the N64Recomp-generated
`MEM_*` storage mapping documented in this file's RDRAM section; no reference
runtime implementation was consulted.

**Production raw-DPC seam (T0, `fn64-render`/`fn64-render-ir`).** The
production-dispatch migration card (`docs/RENDER-WGPU-PORT-PLAN.md`) freezes
one transactional, TMEM-only, no-FullSync, no-guest-write vertical slice
driven through the real ABI raw-DPC ingress, as a minimal sealed/session
design (v11 interface freeze, superseding an earlier broader
public-constructor sketch and a generic-capsule sketch, both rejected for
widening the public forge surface).

Two role objects split one lifecycle: `new_raw_dpc_roles() -> (RawDpcAbiSession,
RawDpcBackendAuthority)`. `RawDpcAbiSession` (ABI-owned) holds the submission
queue, the guest-commit authority, and a diagnostic retirement ledger.
`RawDpcBackendAuthority` (backend-owned) holds the paired completion
authority; it enters the registered backend at concrete construction, not
through an object-safe `RenderBackend` method -- pairing is a one-time,
backend-concrete construction fact, not a per-call production operation. The
session stamps one `OwnedRawDpcCapture` with its own queue identity into a
`RawDpcPlanRequest`; the backend's sole route to a plan-writing capability is
`RawDpcBackendAuthority::begin_plan(request)`, which *consumes* the request
by value (one stamped request cannot mint two writers or two plans) and
traps immediately -- before any plan field can be written -- if the request
was not stamped by the paired queue.

The returned `ExactRawDpcPlanWriter` is a private-field, push-only handle
(`push_tmem_load`, `push_state`, `push_command_decode_access`). Its sole
`finish(journal)` first proves the writer's own accumulated access list
equals `journal`'s ordered access list exactly -- same count, same order,
same `ResourceAccess` identity -- rejecting a missing, extra, reordered, or
mutated access with a named `ValidationError` before any plan exists; it
then derives both the source identity and journal identity from the
writer's own request capture and that same journal (never from a
caller-supplied identity parameter that could disagree with what was
actually pushed), builds the matching preflight internally, and returns the
sealed `PlannedRawDpcSubmission`. There is no public constructor for
`PlannedRawDpcSubmission`, `ExactValidatedRawDpcPlan`, an owned
semantic-command builder enum, or any bare ticket type; the only route onward
is `RawDpcAbiSession::finalize_and_submit`, which owns queue readiness and
ticket issuance entirely inside the session so a bare `DecodedTicket`/
`SubmittedTicket` never escapes to a caller, returning only the sealed
`BoundSubmittedRawDpc` -- the session still records a diagnostic
`RawDpcRetirementHandle` into its own ledger for this ordinal, but does not
hand a second copy of it back to the caller; same-module test code inspects
the ledger directly instead. Neither `PlannedRawDpcSubmission` nor
`BoundSubmittedRawDpc` exposes a plan-visiting method to a generic caller:
`BoundSubmittedRawDpc::execution_view` is the sole route, and it is
paired-authority-checked, nonextracting, and statically dispatched (a
generic `<V: RawDpcExecutionView<PV>>` parameter, never `&mut dyn Visitor`)
rather than a getter -- ABI never gets a plan-extraction surface it can hold
onto past the call.

`BoundSubmittedRawDpc::into_backend_prepared(&mut RawDpcBackendAuthority,
BackendEffectReport)` is the sole unseal route: it validates the exact paired
authority queue identity before moving any field (a mismatch loudly traps;
the still-sealed value then drops normally, recording exactly one `Rejected`
and exposing no parts), then consumes the submitted ticket internally via the
paired authority's own `issue`, so the resulting `GpuCompleteTicket` can only
ever be the one this exact submission produced. It carries no physical-state
field or identity of any kind -- the backend's own physical candidate lives
entirely in `RawDpcCoordinator`'s double-buffered slots (below), never in a
value this method returns. The result, `BackendPreparedRawDpc`, retains the
GPU-completion ticket and exposes only `stage()`/`submission()` facts -- no
plan-visiting method, no `complete()` getter.

**`RawDpcCoordinator<P>` -- the physical-state ownership fix.** An earlier
draft threaded a `RawDpcReadyPhysicalIdentity` (a bare, publicly constructible
content-digest value) through every typestate and had the terminal publish
step compare a caller-supplied copy against it. Independent review correctly
rejected that shape: identity equality alone is not proof that a physical
mutation happened, so any caller could echo a matching digest back without
ever performing it. The fix moves physical-state *ownership*, not just its
identity, into `fn64-render`: `RawDpcBackendAuthority::into_coordinator<P>(self,
initial: P) -> RawDpcCoordinator<P>` consumes the paired authority into a
coordinator generic over the backend's own physical state type `P` (a plain
owned value -- for a real backend, its concrete `wgpu`-side TMEM/texture
state -- never a callback or trait object). The coordinator owns `P` in two
slots (`[Option<P>; 2]`) plus an `active: u8` index; `physical()` always
returns the currently-published slot.

**Why two slots, not `mem::replace`.** `P` is an arbitrary backend type whose
`Drop` this module does not control. Replacing the *active* slot in place
would run the old active `P`'s destructor at the exact instant a new
candidate becomes current -- precisely the moment
`ReadyPublication::commit`'s straight-line body must be Drop-free. With two
slots, `RawDpcCoordinator::complete_execution(&mut self, BoundSubmittedRawDpc,
BackendEffectReport, next_physical: P) -> Result<BackendPreparedRawDpc,
ValidationError>` -- the coordinator's own wrapper around
`into_backend_prepared` -- overwrites the currently-*inactive* slot with
`next_physical`, dropping whatever `P` used to occupy it right there, inside
this ordinary fallible method, before any publication exists. `commit` later
only ever flips the `active` index, an integer write; a colocated test
(`old_inactive_slot_physical_state_drops_during_complete_execution_not_during_commit`)
proves this by tracking exactly when a droppable `P`'s destructor runs across
two successive `complete_execution` calls on the same never-flipped
coordinator. `complete_execution` also records private `(queue, submission,
inactive slot index)` metadata for this ordinal, consumed exactly once by the
matching `prepare_publication` call.

`RawDpcAbiSession::commit_zero_guest_writes` is unchanged in shape from
before this fix (card v10 section 1 point 2): it *consumes*
`BackendPreparedRawDpc` and returns the sealed `GuestCommittedRawDpc`, moving
plan and retirement together (no physical-state field to carry, since none
ever entered `BackendPreparedRawDpc`). Before issuing the guest-commit
receipt it hands `GuestCommitEffectReport::try_new` an empty write list
against the prepared ticket's own packet, which re-derives that packet's
actual `guest_write_accesses()` and requires an exact-length match -- a
defensive re-check independent of what this method is named, proven by a
colocated test that hand-builds a ticket with a real guest-visible write
(bypassing the normal writer path, which can never produce one) and confirms
this re-check rejects it.

`RawDpcAbiSession::seal_publication(GuestCommittedRawDpc,
fn64_runtime::device::ReadyDpcFabricCommit<'a>) ->
Result<ReadyRawDpcCommitCapsule<'a>, ValidationError>` -- v11's exact
signature -- seals a guest-committed submission against the concrete,
backend-retained T2 fabric-ready value and advances retirement to
`FabricPrepare`, the boundary where a real fabric commit is in hand but no
physical mutation has happened yet. It validates only what this session alone
owns (`committed`'s queue against the session's own); full
authority/submission/ready-slot validation is deliberately deferred to
`RawDpcCoordinator::prepare_publication`, the one place backend-owned
physical state is actually available.

`RawDpcCoordinator::prepare_publication(&mut self, ReadyRawDpcCommitCapsule<'a>)
-> ReadyPublication<'_, 'a, P>` is where v11's "validate authority, queue,
submission, proposal, and ready-slot identity while durable state is
unchanged" actually happens: it looks up (and consumes) the private ready-slot
metadata `complete_execution` recorded for this exact submission -- queue,
submission, and (the strongest of the three) a private `Arc::clone` of the
exact retirement slot `complete_execution` observed, checked via
`Arc::ptr_eq` against the capsule's own retirement -- and traps if any
disagree (no legitimate `complete_execution` call preceded this
`prepare_publication` call, the queue disagrees, or this capsule is not the
one the ready slot was actually prepared for). Only then does it advance
retirement to `PhysicalPrepare` and construct a `ReadyPublication` borrowing
the coordinator, holding the matched slot index and the capsule together.
The `PhysicalPrepare` advance happens here, inside `prepare_publication`,
*before* a `ReadyPublication` is ever returned -- not inside `commit` --
so that stage is observable the instant a caller holds one, whether or not
`commit` is ever called. That private retirement-slot clone (kept on the
coordinator's own ready-slot record, never on the capsule) is also what
lets a coordinator notice and reap an abandoned/rejected candidate's slot
without a public capsule-side observation accessor a caller could otherwise
reach the same state through -- an earlier draft exposed a public
`ReadyRawDpcCommitCapsule::retirement_handle()` for exactly that purpose;
it is removed, since nothing outside this module needs it once the
coordinator holds its own private clone. By the time a `ReadyPublication`
exists, every check has already passed -- there is nothing left to
validate.

`ReadyPublication::commit(self) -> CommittedRawDpcOutcome` is the sole
terminal step, and the only method anywhere that can produce
`CommittedRawDpcOutcome`: it flips `coordinator.active` to the already-checked
slot index (the first, and only, durable physical move), commits the inner
fabric transition infallibly, and unconditionally disarms retirement as
`Published`. `commit` performs no stage advance of its own -- retirement is
already at `PhysicalPrepare` by the time `commit` runs, set by
`prepare_publication` before this value existed -- so no callback, trait
object, allocation, lookup, `assert`, `Result`, `stage` write, or `Drop` of
`P` runs after the flip. `ReadyRawDpcCommitCapsule`
itself exposes **no bare public route to `Published`** -- no `commit`, no
other `CommittedRawDpcOutcome`-returning method -- closing the exact
fabric-only-terminal-route hazard the digest-based design had; a colocated
source-shape test asserts by name that the capsule's own `impl` block has
zero methods returning `CommittedRawDpcOutcome` and that
`ReadyPublication::commit` is the sole one anywhere in the module. Dropping
an unconsumed `ReadyPublication` (or the capsule it wraps, before
`prepare_publication`) cancels: `ReadyPublication` itself borrows rather than
owns the coordinator, so its `Drop` runs no code of its own and `active`
stays untouched; the capsule's own `Drop` -- inherited from every earlier
typestate -- rolls back the inner fabric commit and records exactly one
`Rejected` at `FabricPrepare`.

Every issued ordinal owns a `SubmittedRawDpcRetirement`: a pre-created shared
`Arc<AtomicU8>` terminal slot, also retained by the
diagnostic `RawDpcRetirementHandle`. This type has no `Clone` impl and this
module's own source-shape sweep forbids `mem::forget`/`ManuallyDrop`, so the
*same* retirement -- and therefore the same shared slot -- moves by value
from `BoundSubmittedRawDpc` through `BackendPreparedRawDpc` into
`GuestCommittedRawDpc` and on into `ReadyRawDpcCommitCapsule`; a colocated
test proves the slot is the exact same `Arc` allocation (`Arc::ptr_eq`) across
that whole chain. Drop performs only "if empty, set `Rejected {stage,
submission}`"; it allocates nothing, takes no `RefCell` borrow, and cannot
panic during unwind. This exact-once guarantee is scoped to submissions that
entered through `RawDpcAbiSession`: `fn64-render-ir`'s public,
admission-agnostic `DecodedTicket::new` and
`TicketAuthoritySet::submit`/`SubmissionQueue::submit` remain callable
outside the session (v11 explicitly keeps them public), and a raw-DPC ticket
minted that way is intentionally outside this ledger, exactly as under v10.

No `Any`/`TypeId`/downcast/`FnOnce` callback exists anywhere in this seam --
in particular, no generic trait stands in for a concrete backend authority,
fabric-commit, or physical-state type (`RawDpcCoordinator<P>`/
`ReadyPublication<P>` are generic over a plain owned `P`, never a `dyn`
anything); the colocated source-shape sweep enforces this too. The backend seam is
split into three traits (`fn64_render::backend`): `RenderBackend` (lifecycle,
HLE task execution, presentation), `RawDpcBackend` (the raw-DPC plan/execute/
publish surface), and `SettingsSink` (typed settings/policy staging). A
blanket-implemented `FullBackend: RenderBackend + RawDpcBackend +
SettingsSink` is what the ABI and shell store behind `Box<dyn ...>`, since one
registered backend is driven through all three surfaces; consumers that touch
a single surface take that trait's own object type. `RawDpcBackend`
has exactly four object-safe raw-DPC production methods: `raw_dpc_ir_capability`,
`plan_raw_dpc(RawDpcPlanRequest) -> Result<PlannedRawDpcSubmission,
RenderError>`, `execute_raw_dpc(BoundSubmittedRawDpc) ->
Result<BackendPreparedRawDpc, RenderError>`, and
`publish_raw_dpc(ReadyRawDpcCommitCapsule<'_>) -> CommittedRawDpcOutcome` --
the last with no `Result` in its signature, matching v11 exactly, and its
own object-safe shape unchanged from earlier drafts (only what a conforming
backend does *inside* it changed). The first three have loud, named-error
defaults; `publish_raw_dpc`'s default instead drops the capsule (cancelling
its fabric commit and recording `Rejected`, never `Published`) and panics,
since there is no `Result` arm available to report "unsupported" and this
default is architecturally unreachable in practice -- a capsule cannot exist
unless `execute_raw_dpc` already succeeded against a real, capable backend.
This keeps every existing backend implementor across the workspace
unrelated to raw-DPC production (test mocks, other backends) compiling
without adding a fourth required method to each of them -- since the split,
such a backend writes `impl RawDpcBackend for MyBackend {}` and inherits every
one of those defaults. A real
raw-DPC-capable backend instead stores a `RawDpcCoordinator<P>` (`P` = its own
physical state type) and implements `publish_raw_dpc` as exactly
`self.coordinator.prepare_publication(publication).commit()`. There is
deliberately no `install_raw_dpc_backend_authority` object-safe method, since
v11 moves that pairing to concrete backend construction (now: the same
construction site that calls `into_coordinator`). The call into any of these
four methods through `dyn RawDpcBackend` (or `dyn FullBackend`, which upcasts
to it) is the sole dynamic dispatch in the raw-DPC production path; everything from validating authority/queue/
submission/ready-slot identity through the terminal state transition,
including `ReadyPublication::commit`'s fixed consuming body, is monomorphic
Rust with no further vtable call. This holds only because `fn64-render`/
`fn64-render-wgpu` do not, and must never, depend on `fn64-abi` -- a
load-bearing reentrancy guarantee (not a hygiene preference) against
`fn64-abi`'s `with_host`/`with_executor` gateway, which has already produced
a real nested-reentry panic through an analogous path.

This T0 slice defines the neutral vocabulary, sealed session/writer/typestate
seam, the generic physical-state coordinator, and the real terminal
capsule/publish transition, sealed against the concrete
`fn64_runtime::device::ReadyDpcFabricCommit` T2 landed. That capsule's
readiness check binds to the plan's *captured* source identity, never live
device state: a public STATUS-mode command may legitimately change XBUS
selection while an already-admitted DPC transaction is still in flight, and
`fn64-runtime`'s `commit_dpc_submission` deliberately preserves the pending
submission's captured source rather than re-reading live XBUS -- a
live-XBUS-equality gate at publish time would be a correctness bug, not a
stricter check; neither `seal_publication` nor `prepare_publication`/`commit`
reads any live DPC/XBUS register as a validation gate. T0 does not implement
`fn64-render-wgpu`'s decoder (T1) or instantiate a real backend's
`RawDpcCoordinator<P>` with `P` = concrete `wgpu` physical state (T3, which
also owns `PendingTmemTransaction::into_physical_successor` and proposed
logical RDP state/durable before-after identity -- T0 provides only the
generic coordinator mechanism, not a backend state payload or its own
generation-tracking logic); see the migration card's ticket DAG and T0's
freeze report for the exact scoped boundary.

**T3 Phase A/B -- the concrete `wgpu` backend.** T3 Phase A adds
`PendingTmemTransaction::into_physical_successor(&self, base: &PhysicalTmemState,
effects: &fn64_render_ir::BackendEffectReport) -> Result<PhysicalTmemState,
PhysicalTmemError>`: the exact `next_physical` shape
`RawDpcCoordinator::complete_execution` needs, produced without touching
`base` and never durably published until a later `commit` flips a
coordinator's active slot to it. It runs the identical three ordinal checks
`PhysicalTmemPublicationAuthority::publish` runs
(`CrossStatePublication`/`StaleBaseGeneration`/`StaleLoadEpoch`), then a new
`BackendEffectMismatch` check that the backend report's declared writes
exactly match this transaction's own proposed effects. The move-only pending
transaction's only constructor establishes its internal projection/digest
consistency and its fields stay private and immutable, so this successor path
does not re-hash the same projected bytes. `FN64_REVALIDATE_SEALED_TMEM=1`
restores that redundant audit for diagnostic runs; it does not relax any
base-state or externally supplied backend-effect check.

T3 Phase B adds `fn64-render-wgpu`'s `production` module: a concrete
`WgpuBackend` owning `fn64_render::RawDpcCoordinator<PhysicalTmemState>`,
obtained exactly once at construction via `RawDpcBackendAuthority::
into_coordinator`. `plan_raw_dpc` decodes a `RawDpcPlanRequest`'s capture
through T1's real decoder (`crate::decode_raw_dpc`) and T1's push loop
(`crate::raw_dpc::push_decoded_raw_dpc`) into a sealed
`PlannedRawDpcSubmission`, using the same two-pass journal probe T1's own
tests use (decode once against a throwaway single-source journal, read the
real access list back off `RawDpcDecodeError::JournalMismatch::expected`,
decode again for real) since the exact journal `ExactRawDpcPlanWriter::finish`
requires is not knowable before a first decode attempt. `WgpuBackend` also
carries a durable `RdpState`, updated via each successful plan's own
`RdpStateDelta`, so a submission's `SetTile`/`SetTextureImage`/`SyncLoad`
state depends correctly on what an earlier submission staged rather than
re-decoding from a fresh default every time.

`execute_raw_dpc` reaches plan contents exclusively through
`BoundSubmittedRawDpc`'s authority-scoped, nonextracting `execution_view` --
never a bare `SubmittedTicket` or the private decoder's own
`BoundTmemTransfer`. This exposed one genuine seam gap: `PhysicalTmemState`'s
existing `stage_transfer` (and its `PhysicalTmemPacketTransaction` chaining
counterpart) is hard-typed to that decoder-owned pair, which a production
`execute_raw_dpc` implementation cannot obtain by design. T3 Phase B adds an
additive, crate-private neutral counterpart --
`PhysicalTmemState::stage_neutral_transfer`/`PhysicalTmemPacketTransaction::
stage_neutral_transfer_next` -- that performs the identical checks
(destination-access/physical-word coverage via the same
`validate_physical_plan`, epoch ordering, cross-state/generation binding)
against `fn64_render::TmemLoadSemantics`'s neutral fields (which mirror the
private decoder types field-for-field) instead. It reuses
`PhysicalTmemState`'s existing `stage_word`/`finish_load`/`into_pending`
unchanged, and reuses (via widened `pub(crate)` visibility, not
reimplementation) the exact same tested LoadBlock/LoadTile/LoadTLUT
byte-to-physical-lane mapping functions the decoder-typed executors already
use -- LoadBlock and LoadTile share one identical mapping (both are pure
linear/split-bank fragment placement with no quadrication), so only one copy
is reused for both. `publish_raw_dpc` is implemented as exactly
`self.coordinator.prepare_publication(publication).commit()`, matching v11's
frozen shape: one non-`Result`, callback-free terminal path that flips the
physical slot, commits the concrete fabric transition, and records
`Published` together.

Scope, matching the T3 ticket DAG and card v11 exactly: TMEM-only,
no-FullSync, no-guest-write raw-DPC execution/publication, headless only. No
visible presentation, no raster parity, no native GPU testing.
`WgpuBackend::process_task`/`present` are honest, named `RenderError`
rejections rather than invented gfx-task/presentation behavior -- the landed
`RenderBackend` trait requires both as non-defaulted methods, but this slice
proves only the raw-DPC production seam. T3 Phase B does not itself wire any
ABI producer to this seam; that is T4, below.

**T4 -- real ABI raw-DPC ingress (`fn64-abi`).** Wires all three concrete
production raw-DPC producers -- sp_dp DRAM (`sp_dp.rs`), MMIO DRAM/XBUS
(`pi/mmio.rs`, both sources), and RSP XBUS (the coalesced pending-submission
loop inside `dispatch_lle_task`, `task_dispatch/rsp_commit.rs`) -- through
the T3 `plan_raw_dpc -> finalize_and_submit -> execute_raw_dpc ->
commit_zero_guest_writes -> seal_publication -> publish_raw_dpc` conveyor,
conditionally: only when a `RawDpcAbiSession` is registered
(`set_raw_dpc_session`, paired at construction with a concrete backend via
`fn64_render::new_raw_dpc_roles`, exactly as `RawDpcBackendAuthority::
into_coordinator`'s own doc comment requires). No session registered (the
default, and what `Rt64Backend` always uses) is byte-for-byte the pre-T4
legacy atomic `process_rdp_commands` path, unchanged.

`fn64-abi` never depends on a concrete backend crate to do this --
`RawDpcAbiSession` is a `fn64-render` type, so the ABI layer stays
backend-agnostic per this document's crate-layout rule; only a shell or test
harness ever names `WgpuBackend` and registers the paired session. The
routing decision (`session_registered`) is checked before
`LiveDpcTransaction::new` runs at every one of the three call sites, so a
submission is never claimed by the T4 path and then abandoned back to the
legacy path -- either it is taken by the session path in full (through to
`publish_raw_dpc`) or the legacy path owns it from the start, never both.

Guest-read bytes are sourced from live RDRAM for both DRAM- and
XBUS-sourced captures: every admitted TMEM load's source access is
`RdramResource::Buffer` regardless of which bus carried the command stream
(`raw_dpc::production_adapter`'s push loop; XBUS changes only where RDP
*command words* come from, never where `LoadBlock`/`LoadTile`/`LoadTLUT`
read texel data). `OwnedRawDpcCapture` preserves the exact original
source/range/bytes with no synthetic staging suffix, unlike the legacy
`dispatch_captured_raw_rdp` path. `plan_raw_dpc` rejects `FullSync` and any
command outside the admitted TMEM/state subset loudly (a named panic, never
a silent downgrade to the legacy path); `commit_zero_guest_writes`
independently re-rejects any guest-visible write. Fixed this slice: T3
Phase B's `single_source_probe_journal` always declared its command-decode
access as an RDRAM `RawCommands` region, which `fn64-render-ir`'s
one-to-one command-read validation rejects for a genuinely XBUS-sourced
stream -- every XBUS producer would have panicked on its first
`plan_raw_dpc` call once a T4 session was registered. Now branches on
`submission.source()` (`ResourceRegion::RspDmem(DmemRange)` for XBUS).

Nonclaims, unchanged from T3 Phase B: TMEM-only (no raster/combiner/blend),
no visible presentation, no native GPU testing, no RT64/Rt64Backend
migration (that backend keeps the legacy path unconditionally, since it
never implements `plan_raw_dpc`/`execute_raw_dpc`/`publish_raw_dpc`), and
no shell wiring -- no shell in this workspace constructs a `WgpuBackend` or
calls `set_raw_dpc_session` in production; that registration is exercised
only by `fn64-abi`'s own dev-dependency test suite
(`task_dispatch::tests::raw_dpc_session_integration`).

`fn64-runtime` depends on nothing else in this workspace. It is pure, safe
Rust: the scheduler, message-queue semantics, timer wheel, rdram buffer
ownership, and the diagnostic/watch hooks. It has no knowledge that it is
being called from generated C, and no knowledge of RT64. This is what makes
it independently testable (unit tests drive scheduler/queue invariants with
no ABI or graphics involved) and is also the reuse seam: any future
recompiler backend (not just N64Recomp's C) links against the same core.

`fn64-abi` depends on `fn64-runtime` only. It is the thin, mechanically-
checkable translation layer: every `#[no_mangle] extern "C"` symbol
generated `RecompiledFuncs/*.c` calls (`recomp.h` dispatch helpers and the
`_recomp` shim inventory) lives here,
each one a direct call into an `fn64-runtime` API. This crate is deliberately
"dumb" -- if a function's `fn64-runtime` counterpart already exists, its
`fn64-abi` wrapper is a signature-and-marshalling adapter, not a place new
policy gets invented. Reviewing `fn64-abi` in isolation should answer "does
this match ABI-SURFACE.md" without needing runtime-internals knowledge.

`fn64-boot-harness` depends on `fn64-abi` and `fn64-runtime`. It owns the
game-agnostic generated-C boot boundary shared by `fn64-shell` and the
headless boot examples: the clean-room `recomp_overlays.inl` bridge, its
`fn64_register_func` callback and section accumulator, registration-order
adapter (`register_linked_sections_with`, plus the `c-bridge`-gated
`register_linked_sections` and `recomp_entrypoint` externs), and the one RDRAM
allocation sized for physical RDRAM plus the raw MMIO/non-RDRAM window.
Both harness crates leave `c-bridge` off by default. Cargo unifies features
across workspace members, so a default on either harness puts unresolved C
references back in the shared archive on MSVC (#284). Standalone C harnesses
using the convenience wrappers enable `c-bridge` explicitly.
`fn64-shell` binds those four `extern "C"`
declarations locally only when `RECOMPILED_DIR` links a C game
(`cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))`), so content-free builds
link cleanly on Windows MSVC without a C toolchain while trapping loudly if the
bridge entry points are reached without a linked C game. Which
sections begin resident and all input/save/render/audio policy remain local
to each harness because those choices differ by game and host.
The allocation API requires a typed `TvType` (`Pal`/`Ntsc`/`Mpal`) and the ROM,
and installs the IPL-owned `osTvType`, `osRomType`, `osRomBase`, `osResetType`,
and `osMemSize` globals before thread 0 runs; `osMemSize` reports the 8 MiB
`DEFAULT_RDRAM_SIZE` fn64 populates. The ROM's IPL3 build (`Ipl3Build`, keyed
by the SHA-256 of ROM `[0x40, 0x1000)`) selects the CIC-specific words. Measured
from the unencrypted IPL3 code of builds in the permitted corpus: the
6103/7103 build stores `osCicId = 6103` at `0x8000_0310`; the 6105/7105 build
stores `osCicId = 6105` and also writes the RDRAM size to `0x8000_03F0` before
copying it to `osMemSize`; the 6102/7101 and 7102 (`6604c219c283`) builds never
write `osCicId`. The 6106/7106 second stage, decrypted as described in
[the IPL3 notes](../HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3),
stores `osCicId = 6104`. The shared corpus boot retains measured stage 2
bytes and SP exit banks (including 7102 `0x4c0..0x750` and zero-filled SP
banks, plus its hardcoded `0x8000_0480` boot load/entry via
`Ipl3Build::effective_boot_entry`). For 6101 and unrecognized IPL3 builds,
CIC-specific global stores remain unmeasured. Installation reports this
on stderr (`CicIdStore::Unmeasured`). A ROM whose unknown IPL3 would load an
ELF executable boots through fn64's own loader instead
([what it finds](../HARDWARE-AMBIGUITY.md#26-state-an-elf-program-finds-at-its-entry-point)). Every measured build also stores the
PIF hand-off `s7` as `osVersion` at `0x8000_0314`; fn64 does not seed that word
yet, so it stays zero until a public source fixes the retail `s7` value. Titles read `osCicId` directly:
one 6105 title starts its main thread only when `osCicId == 6105`.
The same 6105/7105 digest selects the RSP side of the skipped cold boot.
The ABI runs the cartridge's own IPL3 RSP program with the relocated boot
image and the portion of the PI transfer it samples. The scalar and vector
registers survive BREAK. The generated-C harness, validated bootstrap import
and boot capture install the final IMEM writeback after the boot copy.
The RSP program at cartridge offsets `0x848..0x868` sets the transfer
registers for 24 eight-byte rows. The ABI checks those registers against
the modeled request. The source window is inferred from guest reads
(see the handoff assumptions below). Bootstrap import rejects an overlap
with any published or watched executable range, including an unloaded
generation. Such a collision needs an explicit image admission rule.
The CPU exit loop fills DMEM and IMEM with its end
pointer before the first task. The 6103/7103 CPU exit loop instead fills
both banks with ones and then writes `0x000017d7` to the first IMEM word.
These writes are measured observations of that IPL3 build (offsets
`0x70c..0x74c`, see [clean-room observations](../CLEAN-ROOM.md)). Guest
initialization reads both banks before loading rspboot. Other builds
keep the reset policy.
See the [boot handoff assumptions](../HARDWARE-AMBIGUITY.md#10-61057105-rsp-handoff).

New process allocations explicitly select the public cold-reset value;
`osRomBase` receives the cartridge's canonical KSEG1 base. A zero-filled buffer
is not valid console boot state: generated initialization reads these globals
before any ABI shim can repair them.
The same seam reproduces IPL3's initial DMA—one MiB from cartridge ROM
`0x1000` to RDRAM `0x400`—so translated CPU execution and hardware DMA
consumers such as rspboot observe one resident boot image. Once game policy
selects the registered sections that begin resident, the harness also copies
each section's declared ROM range to its static RDRAM range. That geometry
comes directly from the generated section table; overlay sections remain
unloaded until the game requests their DMA.

The ABI task loader retains a typed CPU-side image for each immutable
`OSTask::ucode_boot` range and re-DMAs that image at every `osSpTaskLoad`.
This represents the public R4300/RSP cache-coherency contract at the seam where
generated CPU accesses and physical device DMA otherwise share one host
allocation: a CIC/custom task may write its response over rspboot's physical
DRAM bytes while the CPU cache still owns the boot text used by the next task.
The device write remains visible in RDRAM; only the subsequent boot-code DMA
uses the retained CPU image.

`fn64-shell` depends on `fn64-abi`, `fn64-runtime`, `fn64-timing-trace`, and
`fn64-rt64`. It owns
the parts every recompiled game needs but that aren't part of the libultra
ABI surface itself: windowing, input device polling, audio output backend,
loading a user's own locally-recompiled ROM output (per `README.md`'s "no
game content in this repo" rule -- the shell is where a user's own build
artifacts get linked/loaded, never anything checked into fn64).

**Runtime ROM lane.** With no linked title, the default `runtime-rom` feature
boots `--rom` through `fn64-session` (`cfg(fn64_runtime_rom)`; a linked build
never takes this lane). `PreparedRom::discover` is pure and refuses an image it
cannot prove, `install` configures the thread's ABI owners, the shell registers
its renderer, audio and save store, and `start` hands guest RDRAM to the ABI.
The rest of the shell is the linked path, with one difference. The cartridge's
own kernel is a single host thread whose idle loop never yields, so a field
steps the guest until its clock crosses a VI interrupt (`pump_to_vi_edge`)
instead of jumping to the edge and draining (`pump_edge_then_drain`). A linked
game drains on the block clock and ends at the edge on the issue clock, where
its idle thread keeps the CPU (`field_ends_at_vi_edge`). If the guest stops
VI during the drain, the pump ends without a following deadline. As at
boot, the shell runs guest work and device events until VI restarts. The
first new edge gets a fresh wall-clock epoch.

With no `--rom`, `crates/fn64-shell/src/rom_drop.rs` opens the `fn64-ui` library
view (`fn64_ui::couch`), with a shelf of recent ROMs and those in the profile's
`roms` folder, `~/ROMs` and its immediate subfolders, a file dialog (macOS and
Windows x64), and drag and drop. A game's title there, in an online room and
in the window of a game started from its file is the file or header name without
its extension and release tags, and with the punctuation that `_` stood for
(`crates/fn64-shell/src/display_title.rs`); a title set with `FN64_APP_TITLE`
is shown as given. The Windows picker runs GetOpenFileNameW
on the picker thread and passes a native path to the same vetting step.
Windows release builds use the GUI subsystem. Debug builds retain a console.
The picker saves and restores the process working directory, since Microsoft
documents [OFN_NOCHANGEDIR](https://learn.microsoft.com/windows/win32/api/commdlg/ns-commdlg-openfilenamew)
as ineffective for this dialog. Windows resolves the profile root before
opening the UI. Invalid profile arguments produce a CLI error. Relaunches
and netplay match runners start in the initial directory. Before loading
backends, [SetDefaultDllDirectories](https://learn.microsoft.com/windows/win32/api/libloaderapi/nf-libloaderapi-setdefaultdlldirectories)
limits bare DLL searches to the application directory and System32. This
keeps the DX12 Auto compiler's local DXC and system FXC routes available.
The persistent runtime observability log (`fn64.log`, rotating to `fn64.log.1`
at 1 MiB under the profile data directory or `--profile-dir`) records
UTC-timestamped startup, GPU adapter/video, Free Games catalog/installer,
audio, gameplay/exit perf, multiplayer, ROM rejection, and location-only panic
records (file basename and line number, omitting panic payloads and full paths)
on all platforms while redacting invite codes, host secrets, raw IPs, and user
filesystem paths.
ABI state and the event loop are once-per-process, so a
choice, there or a drop on a running game, is vetted and then relaunches the
process with `--rom`. **Settings** holds automatic native builds, batch
compilation, and the Build Center when available. On a cold launch, the
Build-First waiting screen shows the game title, live progress, elapsed time,
and **Cancel**, offering **Compatibility Fallback** only if a build genuinely
fails (and per-game fallback stays tucked under **Per-Game Settings -> Advanced
/ Compatibility Fallback**).

The **F1** Quick Drawer uses the same look presets and widescreen availability
checks as the display panel. Its Game Volume and Mute controls send
`GameAudioChange` through the settings command handler. Dragging updates the
live mixer and releasing saves the preference. Room voice has separate controls.
**F6** posts the new frame rate target through the drawer’s toast queue.

In game, the Couch Drawer (`couch_dock.rs`, `Tab`)
takes the right quarter of the window, with a 300-pixel minimum capped at
half the window width. The frame fits into the remaining space. Gamepad
hints stay below the scrollable controls and live stats. Opening the
settings overlay hides the drawer. A saved HUD choice is not applied at
launch on this lane, so nothing covers the game until F3. Resolution supports
explicit `1×`/`2×`/`4×` plus opt-in `Auto` display-fit mode (`zoom_fill.rs`),
which picks the highest legal `{1×, 2×, 4×}` scale fitting the actual viewport,
guest source size, and `8,388,608`-pixel raster cap and recomputes only after
a 250 ms stable resize debounce (never per field or mid-resize-storm). The
drawer's side-panel live stats surface predicted raster dimensions, rolling HD
coverage over unique guest fields (`geometry_playback.rs`, excluding repeated
redraws and holds), negotiated swapchain present mode, and audio underrun
deltas. Latency presets (`[audio] latency-preset`) offer `Safe` (the 80 ms host
audio queue and FIFO `desired_maximum_frame_latency = 2` baseline verbatim) and
`Low` (40 ms host audio queue, `desired_maximum_frame_latency = 1`, and only
concrete present modes reported by the active surface — never advertising VRR).
V-Sync stays locked when the surface reports only V-Sync modes, and toggles
`Immediate` only when actually supported. Standalone export remains unavailable
in this build.

**Per-game controls, right-stick tuning, and opt-in mouse routing (`input_map.rs`, `gamepad.rs`, `emulation_session.rs`).**
Global input mappings remain in `input.toml`; optional sparse per-game profiles
under `game_profiles."<rom-sha256>"` layer above global mappings by canonical
normalized ROM SHA-256 identity, inherit every omitted field live from global,
stay isolated across ROMs, and support one-click reset to global. Right-stick
to C-button translation uses a per-port Schmitt trigger (`RightStickTracker`)
with configurable activation threshold, release hysteresis, and X/Y axis
inversion so diagonals stay crisp without boundary chatter. Opt-in relative
mouse routing (`Off`, `C-Buttons`, or `Analog Stick`) quantizes raw motion
deltas into fixed-point integer units (`1/16` px) inside `MouseDeltaLatch` and
drains once per guest VI field at the existing input seam; capture
(`MouseCaptureController`) strictly releases on window focus loss, Couch Drawer
open, settings overlay open, `Escape`, or disabling mouse routing.

**Local offline hold-to-fast-forward (`timing.rs`, `emulation_session.rs`, `main.rs`).**
Eligible offline sessions accept a configurable hold-to-fast-forward hotkey
(default `Space`, yielding automatically if bound to an N64 control). While
held, guest execution order, `EmulatedInstant` advancement, and controller poll
quantization remain unchanged while `fn64-emu` relaxes host wall-clock waits
(`Schedule::Now`), throttles redundant presentation (`FastForwardPresentGate`),
mutes host output gain, and drops/drains host PCM (`FastForwardAudioBackend`).
Netplay / multiplayer rooms, active recordings, and deterministic capture or
replay modes strictly refuse fast-forward with an explicit reason. Releasing
fast-forward re-anchors `EmulatedWallClock` to `(emulated_now, wall_now)` and
restarts the host audio ring so normal `1.0×` pacing resumes without catch-up
bursts or stale audio.

**Explicit accessory setup (`gamepad.rs`, `controller_pak.rs`, `cartridge_accessories.rs`).**
The Couch Drawer's Accessories section exposes an explicit P1–P4 port map
showing connected controller identity, live guest Rumble Pak motor state
separately from host force-feedback capability (`HostHapticSupport`), and a
host-only rumble test pulse per port. Port 1 accessory selection
(`Rumble Pak`, `Controller Pak`, or `None`) persists restart-safely in
`fn64.toml` (`p1-accessory` synchronized with `controller-pak`); live Transfer
Pak hot-swapping is intentionally not exposed. A P1 Controller Pak backup
browser lists fn64-managed recovery copies under `<sha256>.p1.copies/` and
restores selected copies under the exclusive writer lock after validating the
image, preserving the current pak as a new session copy, and read-back
verifying so existing backups survive any failed operation.

The save chip is a guess unless
`fn64.toml` names one, so the save file is created on the guest's first write
and a file of another device's size is refused (`cartridge_file.rs`). One window
at a time plays a game that has a save file (`save_lock.rs`).

**Local native builds.** On this lane `crates/fn64-shell/src/aot_manager.rs`
compiles a ROM on the user's machine and `--rom` prefers the result, whether it
comes from the command line, the shelf, a drop or a restart (`--no-native`
skips it once). A game without one is compiled before it is played: see below. The builder is the field builder, `fn64-discover
build-aot-probe --host shell` ([FAST-LOOP](../FAST-LOOP.md#comparing-resident-aot-and-dynamic-fields)):
the driver it links calls `run_native` in the shell itself, built as a library
by `crates/fn64-shell/play/Cargo.toml`, so a native game is the ordinary shell
plus one ROM's generated banks. `--overlays native` compiles the resident bank
and the overlays discovery can bound
([FAST-LOOP](../FAST-LOOP.md#native-overlays)). The shards check each live
instruction word, so code replaced under the resident bank exits as
`ImageChanged` instead of running stale. An overlay runs natively only while
live memory matches it, and the dynamic runtime covers everything else. Apps
before #1041 built with `--overlays dynamic`, the resident bank alone. Their
builds count as another engine's: they are never started, the game plays on the
dynamic engine, and a game that was played or added is built again.
`scripts/install-desktop-app.sh` builds the app and its engine (generator,
shell library, toolchain path) from one clean revision into
`<data>/fn64/aot-engine/<revision>`. Each build compiles a private copy of the
ROM bytes that were hashed. A result is stored only if the builder's own report
names that ROM, a clean build of the app's engine revision, and the `--profile`
and `--overlays` that were asked for. Finished games are
`<data>/fn64/aot-cache/<rom sha256>/fn64-<rom sha256>`
with a receipt naming all of these and the executable's digest. Anything else
or a damaged file is a miss. A finished game is replaced under a lock that a
launch holds from checking it until it has become it. The launch also leaves a
marker of its own, named after the build it starts and held by a file lock that
passes to the game (`native_start.rs`). Playing 3,600 fields removes it, a
minute at 60 Hz, and clears the earlier crashes of the same build. Any exit
without a panic removes it too, headless modes and rejected options included, and
so do Ctrl-C, SIGTERM and SIGHUP. A minute is six times
the trial below and covers what a player does first: leave the title screen,
load a save, open the drawer. A longer count would take more forced quits for
crashes. A marker nobody holds is a start that crashed, or hung until it was
killed. The launch after it uses the dynamic engine and says so, and the
one after that tries the native game once more. If that crashes too, with no
good start of this build in between, the build is recorded as failed and the
game stays on the dynamic engine until the player asks for another build or the
engine changes. A native game that its own settings restart was launched by
nobody, so it leaves a marker for itself and the same rules hold: at most two
crashes. A native game never becomes itself again: if its cache entry
turns out to hold another ROM's code, it drops the entry and boots dynamically.
A native build is faster, not a 60 fps
guarantee. On an M5 Pro, ROM cbd44033868d's first 1,800 fields run in the paced
window at 59.6 fields/s (33.9 on the dynamic engine before this change), but
9,000 fields that reach its attract-mode matches average 17.5 ms and 54.4
fields/s. RSP microcode interpretation, dynamic overlays and per-block dispatch
split the rest. Comparing frames with the dynamic engine needs care when a
game's idle thread spins on `rand()`: a few cycles of slice skew reseed later
attract matches. The dynamic engine diverged from itself at the same field when
`--diag-entry-count` moved the entry Count from 0 to 5000. Native games embed
code derived from the user's ROM and are tuned to the local CPU: they are
private and must not be distributed.

**Building before play.** The dynamic engine is never the unannounced default.
With `[native] automatic` on and the engine installed, a game the player starts
that has no tried build of this engine is held back in the home window
(`before_play.rs`, `rom_drop.rs`). That window shows the game, the step its
build is at, the time so far and two ways out, and starts the game natively as
soon as the build has passed its trial. It is the same for Play, a dropped ROM
and `--rom`.

- **Order.** The game waited for is built alone and with every core. All other
  builds of that window, requested ones included, give way and start over later.
- **Leaving.** Cancel goes back to the library and stops the build. Closing the
  window kills it, and the next home window goes on with it. Launching with
  `--no-build-first` (or `[native] play-while-building = true`) starts on the
  dynamic engine while compiling beside play under the system's background
  policy and runs the trial after play ends. A restart of that game keeps the
  flag, another game does not.
- **No build.** A build that fails, is refused or is stopped from another window
  leaves the reason and three buttons: Back, Try Again, Compatibility Fallback.
  Back stops nothing, here or in another window, and the shelf keeps the reason.
  A recorded failure is shown again on the next start, not built again.
- **Dynamic at once, and said.** Three starts do not wait: the engine is not
  installed or fn64 is an ordinary `cargo` build, the native version crashed
  early last time (below), or the build could not be read. A message over the
  game names the cause.
- **Dynamic at once, by choice.** `--no-native`, automatic builds switched off,
  Compatibility Fallback chosen in Per-Game Settings for the build that is
  there, and an online match.
- **Nobody waiting.** A launch that replays, records, traces, measures, dumps
  frames or exports keeps the engine it finds and opens no window of its own
  (`Knobs::is_attended`). A file that cannot boot, or a game another window
  plays, is refused as before. The second is checked again after the build,
  which can take minutes.

**Automatic native builds.** `aot_policy.rs` decides what to build, in what
order and when to yield. It is pure; `aot_manager.rs` builds, publishes and
carries its decisions out. The queue is not saved: every process that hosts
builds derives it from the shelf and the cache. A game is built because it was
played or added and has no build, or because its build is another engine's.
Games only found in a folder wait until they are played. The most recently
played go first. What the player asks for goes before all of these and may
take the place of an automatic build, which starts over later. A game the
compiler refuses or fails on leaves `failed.json` beside its build and is tried
again only by another engine or on request. A failure that is not the game's,
such as a full disk, a compiler ended by a signal or a file fn64 could not
write, lasts only until the process that saw it ends.

- **One state per profile.** Every window looks at the same three things before
  it starts a build, before the compiler starts, right before the renames that
  publish it, and every 250 ms while it has work: whether a match runs, whether
  a solo game runs, and the switch (`profile_state.rs`). The wait for the
  publish lock can be cancelled like the rest. A game holds a shared lock on
  `<data>/fn64/playing.lock`; a match holds one on `match.lock`, taken by the
  window that hosts or joined it, since a guest's game runs in a profile of its
  own. The kernel drops both after a crash. If the locks cannot be read, builds
  wait. Other `--profile-dir` profiles are not seen.
- **Beside a game.** Nothing is compiled during a match. While a solo game runs
  in any window, requested builds run one at a time under the system's
  background policy (`taskpolicy -b`, `nice 19` on Linux). `[native]
  beside-game` in `fn64.toml` says whether automatic ones do the same
  (`background`) or wait (`hold`, the default until its cost to play has been
  measured). A build that has to give way is killed and queued again, not
  frozen: a frozen one would keep its memory, and its lock on the game would
  keep the drawer of the running game waiting. Finished shards are reused;
  discovery and the final link start over.
- **After a game.** When the player closes a game without a native build, its
  process starts another one from the same executable (`finishing.rs`) and
  exits. That one has no window, Dock icon or terminal, builds this game alone
  at the pace of the home window, and ends with it. Any new game or match, the
  switch and the home window's Stop Building end it for good, whatever
  `beside-game` says. Nothing is started after a match, a restart, a failed or
  measured run, or Quit from the menu.
- **Stopping one build.** Stop Building on the home view works for every build
  shown as waiting or running. The window looks at the played games again when
  it gets the focus, so a game played elsewhere shows up as building: its own
  build of it waits for the other process's lock on the game. To stop that
  process the window writes a word into the lock file, which the lock's holder
  looks at every 250 ms. A build that gets the lock at once empties the file.
  One that had to wait for it finds the word and does not take over, unless the
  player asked for it after that: a requested build empties the file when it
  starts to wait, and only a later Stop ends it. No build of a window takes the
  lock while a Stop of that window is on its way there. A stopped game is left
  alone until the player asks for it or opens fn64 again.
- **Quitting and crashing.** Each build is a process group (`aot_guard.rs`).
  fn64 kills what is left of it when the builder exits or has to stop, and reaps
  the builder only afterwards, so the group's id cannot have been reused. For
  when fn64 ends or replaces its image there is a guard, a shell process waiting
  on a pipe held by fn64. It then kills the group once, at once.
- **One switch.** `[native] automatic`, shown on the shelf and in the drawer's
  Export tab, is on by default. Off kills and forgets every automatic build in
  every window. The saved file is the only truth: if it cannot be written, the
  player is told and nothing changes. Without an engine nothing is built, and
  only builds that can start are shown, so the player can still switch them.
- **Disk.** No build starts with less than 5 GB free. A shard averages 6 MB (820
  of them in a development cache, 4.7 GB) and the largest games have around 100,
  so a build with its final link may take 1 GB; up to four run at once, which
  should leave 1 GB for saves and everything else. That reserve is an estimate,
  not an enforced bound: the peak of a real build was not measured, builds in
  several windows check the same free space without counting each other, and
  nothing stops a build as space runs out.
  A game keeps one build. The old engine's is replaced by the new one
  once that is finished. An unfinished build's shards stay in the game's
  `scratch` folder until it is published or fails. Leftovers of dead builds and
  other engines' shards are removed when the home window opens. Only `aot-cache`
  is ever cleaned; old engines are the installer's. A cache folder that turns
  out to be a link, the root included, is refused by name: nothing is built,
  cleaned or started through it. Files are replaced, never written through.

**Trying a native build before it is offered.** Discovery and compilation can
succeed for a game that then panics or aborts at the start, so a finished build
is offered only after a trial (`aot_trial.rs` judges, `aot_manager.rs` runs it,
`game/trial.rs` is it). The trial is the finished executable with
`--trial-start`: up to 600 fields, no window, no sound, no input. It exercises
the start and the picture path, not play. Once compiled native code has run
(`compiled > 0`) and a non-flat picture has been rendered (`!flat`), the trial
exits cleanly after staying up for `EARLY_PASS_STREAK = 30` additional fields
across at least 3 monotonic reports (monitored by `TrialObserver`) instead of
burning the rest of the 600-field budget. In 57 games with a record of their
first 600 fields, the first picture that is not one flat colour came by field
178, so the 600-field ceiling still protects slow-booting intros without false
failures.

- **What decides.** Its compiled code has to run: the trial counts the compiled
  blocks the game entered (`measure_cpu_run`), and a build that plays without
  any, for example one of another ROM, never triggers early pass and is refused
  at the 600-field ceiling. Either a clean early pass after the non-flat native
  stability streak or all 600 fields played with a picture seen passes. A
  premature clean exit before the stability streak or ceiling counts as a
  crash. A crash is held against the same executable with
  `--no-native`: if that plays, the build is refused and recorded like a
  compiler's failure; if not, nothing is decided. So is a trial that only ever
  showed one flat colour, black included, unless the dynamic engine shows no
  more by then, which passes. No report for 60 seconds, or an end by SIGKILL,
  SIGTERM, SIGINT or SIGHUP, is undecided too: that can be the computer. Each report, one per ten fields, starts the 60 seconds anew, so a
  slow computer is not a hang.
- **Undecided is not a pass.** The game stays on the dynamic engine and a later
  fn64 process tries again. The attempt is counted before it runs, so one that
  takes the computer down counts. The third undecided one refuses the build, and
  so do three that nobody saw the end of. An attempt that fn64 itself interrupts
  does not count. Compile Native after a refusal gives the build that is there
  new attempts, without building it again. Going on with a request from before
  fn64 last ended does not: only a click does.
- **When.** Only while no window of the profile runs a game or a match, even if
  the player asked for the build. A game that starts ends the trial, which then
  waits. While a game runs the drawer says that the test comes after it.
- **What it can touch.** It gets a copy of the ROM and an empty profile in a
  folder of its own, which is removed afterwards. `TMPDIR` is in there too, so a
  Controller Pak it cannot store is rescued to nowhere else. `FN64_*` and `ROM`
  are taken out of its environment. It has the same guard process as a compiler,
  so nothing is left if fn64 ends.
- **Whose result it is.** `trial.json` names the executable by digest. A build
  from before trials existed has none and is tried like a new one.

**The way back.** Compatibility Fallback (tucked under Advanced / Compatibility
Fallback in Per-Game Settings or the in-game engine drawer) restarts a native
game on the dynamic engine and writes the executable's digest to `declined`.
Per-Game Settings has the same choice for a game that leaves no time to open
its drawer. Several windows share the builds, so one looks again where a build
stands when its drawer opens and once more before it closes the game to restart
into it. It does so under the lock that launches and new builds take, so it
never sees half of what they change. A build that is ruled out by then,
replaced, gone or due to be skipped once after a crash leaves the game running
and says why. As long as the two agree every launch of that game is dynamic;
Restart in Native removes the file, and another build ends the choice. Both
restarts are refused in a match by the check that also guards a dropped ROM
(`game/restart.rs`), before anything is written. The emulation thread then ends
the game between two fields, after storing its saves once more. If a Controller
Pak cannot be stored, the first request only says where the copy is. If the
cartridge save has no file, it says that the saves are only in memory. The
choice is kept, the restart is not.

[Switching to a finished build during play](../plans/switch-to-native-now.md) is
only proposed.

**Build-First Native AOT default, background pre-warm, and Native Build Center (F5).**
The Home view defaults to **Build-First Native AOT** (`[native]
play-while-building` defaults to `false`; also accepting `play_while_building`
in `fn64.toml` and synchronized across windows via `ProfileState`). Precedence
is `--no-native` > `--no-build-first` > `--build-first` > `[native]
play-while-building` > default (`false`). Newly imported ROMs and downloaded
Free Games schedule cancelable background pre-warms via `AotManager::prewarm`
(cancelled via `AotManager::cancel_prewarm` when a library folder is removed).
The Home Settings tab exposes the Native Build Center backed by
`AotManager::build_center_report` and the reorderable top-down **Build Queue**
panel/drawer backed by `AotManager::build_queue_snapshot` (`aot_manager.rs`,
`before_play.rs`, `profile_state.rs`, `cli.rs`, `home.rs`), reachable both from
a compact Library header pill (`Building N · M queued`) whenever builds are
active or queued and immediately upon clicking **Compile All (N)** in Settings.
The Build Queue displays **Active Now** (live stage `Discovering` / `Compiling`
/ `Linking` / `Verifying`, progress bar, elapsed timer, and per-item Cancel)
above **Up Next** in exact execution order with **Top**, **Up**, **Down**, and
**Remove** actions, **Cancel All** (atomically clearing waiting jobs, pending
pre-warm scans, and non-launch background builds without requeuing), and a
persisted `[native] concurrency` control (`Auto` = 2 slots on `>= 8` cores / 1
slot on `< 8` cores, or explicit `1` / `2`) that splits
`default_shard_compile_jobs` across active slots (`max(2, total / slots)`) while
foreground `Reason::Launch` builds preempt to #1 with full cores. Off-lock
pre-warm scan workers wrap in-flight and worker accounting in RAII `Drop` guards
so panic unwinds never leak `prewarm_scan_in_flight` or worker counts. The Build
Center also surfaces per-game `trial.json` outcome, failure reason, Retry and
Stop actions, on-disk cache footprint under `aot-cache` (computed off the UI
thread without following symlinks and without auto-deleting private builds),
local engine/toolchain readiness requirements, and separate **time-to-input** vs
**time-to-native-readiness** readouts. Existing file locks (`build.lock`,
`publish.lock`, `playing.lock`, `match.lock`), receipts, and match-time build
pauses remain unchanged.

**Asynchronous library index and opt-in local artwork (F8).** `LibraryIndexer`
(`rom_shelf.rs`, `game_identity.rs`, `rom_drop.rs`, `cover.rs`, `home.rs`)
indexes user-chosen folders (at most one subfolder deep — never recursive `~`
scans or eager full discovery on startup) off the UI thread with cooperative
cancellation (`AtomicBool` generation tokens) checked between files and every
64 KiB chunk while streaming normalized `.z64`/`.v64`/`.n64` SHA-256 digests.
Persisted metadata in `<profile>/library-index.json` stays isolated per
`--profile-dir`, collapses canonical duplicate ROMs sharing a normalized SHA-256
into one shelf entry, stores per-profile favorites (surviving file moves),
supports opt-in local PNG covers decoded off-thread with bounded downsampling
and automatic fallback to deterministic procedural covers (zero unsolicited
network lookups), and repairs missing files automatically on scan or explicitly
via identity-checked relink (`relink_missing_rom`).

**Netplay invite preflight (F9).** Before entering a room from an invite link or
code (`room_ui.rs`, `room_games.rs`, `rom_drop.rs`, `home.rs`), pre-join
preflight evaluates six domains — build/wire/simulation protocol & semantic
fingerprint compatibility (`fn64-net/src/fingerprint.rs`, `admission.rs`), local
ROM identity match (by SHA-256 only; ROM bytes are never transmitted),
simulation settings digest and non-blocking disclosure for locally configured
offline modifiers (`--patch`, `--memory-rules`, `--mod-profile`, which
`runner_args` strips automatically), 2-seat/4-seat port availability and seat-loss idle policy,
explicit host-save isolation disclosure, and off-thread relay reachability /
estimated lockstep delay. Checks requiring remote room state not carried in a
bare invite link report `Pending` (verified on lobby connect) rather than
fabricating a pass, and every failed check pairs with one concrete actionable
remedy before enabling room entry.

**Mod profiles, VCDIFF & ordered patch stacks (Tier 3 M2).** Unlinked offline
launches accept `--mod-profile <PATH>` (or top-level `mod-profile` in
`fn64.toml`, suppressed by `--no-mod-profile`; see
[MOD-PROFILES](../MOD-PROFILES.md)). `fn64-rom-intake` implements a pure-Rust,
dependency-free RFC 3284 VCDIFF decoder (`apply_vcdiff`, profile-only at the
shell boundary) and ordered `BPS | IPS | VCDIFF` patch stacks
(`apply_patch_stack`) with per-step input/patch/output SHA-256 verification.
`fn64-shell::mod_profile` validates closed `fn64.mod-profile.v1` manifests with
strict relative-path confinement, declared execution ordering, exact per-package
permission set equality, isolated in-memory title settings over derived-ROM
discovery, merged single-group M1 memory rules with physical writer-overlap
rejection, and F1 verified HD texture packs bound to `fn64.pack.tree.v1`.
Canonical receipts (`B`, `D`, `S = fn64.mod.sim.v1`, `R = fn64.mod.receipt.v1`)
gate explicit local owner-only approvals (`mods/approvals/<R>`) and materialize
isolated child profiles at `<outer-saves-parent>/mods/v1/<B>/<R>` with
save-state metadata bit 5 (`FLAG_MOD_PROFILE`) enforcing exact `D`/`R`/`S` and
M1 latch compatibility without altering unprofiled save-state bytes, netplay
fingerprints, ROM shelf entries, or AOT native builds.

**Capability-scoped metered WASM extensions (Tier 3 M4).** Opt-in shell builds
(`--features wasm-extensions`; zero new dependencies in default builds; see
[WASM-EXTENSIONS](../WASM-EXTENSIONS.md)) add `fn64-extension-host` (pure-Rust
pinned `wasmi` + `wasmparser` integer-core validator and metered interpreter)
and `fn64.mod-profile.v2`, binding canonical extension digest `E`
(`fn64.extension.v1`) into v2 `S`/`R`. `fn64-abi::extension` owns a
simulation-thread-only typed driver slot (zero `extern "C"` additions) that
runs committed live controller polls and VI boundaries strictly after M1 rules
with `50,000` fuel/event, `128` host calls, `64` cells, `16` effects, and
host-confirmed non-executable data ranges. Armed save states carry exact
340-byte checkpoints in `SlotMeta` bit 6 (`FLAG_EXTENSION_CHECKPOINT`, legal
only with bit 5, keeping ABI `FORMAT_VERSION` unchanged while refusing bare
capture/restore), fold the checkpoint into `simulation_state_digest()` only
when armed, and enforce a bidirectional offline-only netplay interlock.

The typed-Rust windowed shell requires `FN64_BOOT_CONTEXT` to name the
out-of-tree header-handoff observation for the exact ROM. It resolves thread
0 from that context's entry PC rather than from section-table position and
fails loudly on a missing, malformed, ROM-mismatched, or TV-mismatched input.
The file supplies CPU/CP0 handoff authority only; `seed_ipl3_image` supplies
the resident memory image, while any future RCP handoff state requires a
separate typed observation rather than title-specific compensation.

For bounded differential timing runs, `FN64_DEVICE_TIMING_TRACE` selects an
absolute, not-yet-existing JSONL output path and
`FN64_DEVICE_TIMING_TRACE_ID` supplies the nonempty identity shared with the
reference run. `FN64_DEVICE_TRACE_SCOPE` optionally selects a unique subset
of `pi,ai,si,sp,vi,mi`; omitted selects all six. The shell parses this
configuration once at boot and seals the runtime's already-cycle-stamped
device trace before ABI teardown. It uses create-new output and fails loudly
rather than overwriting evidence. The wire's first retained event is cycle
zero, so independently launched producers compare relative device timing
without claiming a shared boot-observation instant. The trace contains event
metadata only, never framebuffer, PCM, ROM, or other game bytes.

`gate_timing_diff` compares two fully ingested instances of that wire without
depending on either producer's implementation. A verdict requires the same
opaque trace identity, distinct producer labels, equal schema, clock basis,
and observation scope, nonempty event evidence, and two completed envelopes.
Event kind, device, and applicable payload align strictly by position; the
first mismatch is the first semantic divergence, with no guessed
resynchronization. Cycle bands account for both timestamp quanta: a possible
delta wholly inside the band agrees, one wholly outside diverges, and an
interval that straddles the band is refused as ambiguous. Missing end records
are rejected by ingest and declared aborted captures are refused, so a shared
truncated prefix cannot become agreement. Producer labels and the caller's
opaque trace identity establish comparison pairing, not independent proof of
ROM, input, or reference-emulator provenance.

The shell's audio backend keeps two clocks and two queue views explicit. AI
DMA buffers arrive at the exact typed `VI_CLOCK / (DACRATE + 1)` rational;
the floored rate returned by `osAiSetFrequency` remains guest ABI and telemetry
metadata rather than resampling authority. cpal may run at a different device
rate and resamples at that boundary without accumulating an integer-Hz
truncation. `AI_LEN`
reports only the current emulated DMA. The host output prebuffer is separate,
retains the bounded ring used to absorb callback jitter, and starts only when
one accepted payload is also the active hardware DMA. A second queued but
CONTROL-gated or FIFO-waiting payload cannot start host playback. An idle
enabled AI starts its first accepted DMA immediately in emulated time.
Letting host depth leak into `AI_LEN` would make guest buffer sizing depend on
host latency rather than N64 hardware state. The host ring allocates its full
250 ms bound before playback and keeps the producer's drop-oldest policy as a
last resort; ring depth control (below) holds it near 80 ms in the `Safe`
preset (default) or 40 ms in the `Low` preset. A
preallocated lock-free queue gives the emulation thread unique admission
ownership and the cpal closure unique normal-consumption ownership;
producer-side overflow eviction is the only second pop authority. Every
sample carries a monotonic transport sequence and exact landmark identity.
Callback delivery and overflow eviction advance one atomic retirement
frontier, while the producer-owned DMA ledger derives host-only remaining-byte
telemetry from that frontier. The callback therefore never turns transient
producer mutex ownership into an entire silent device buffer. The queue is
bounded and allocation-free after construction but is not claimed wait-free:
its atomic pop and forced drop-oldest operations may retry a CAS. The retained
contention counter and reason remain trace-schema compatibility fields;
production queue delivery contributes zero contention slots. Empty or short
pulls remain counted host-inserted silence, and producer-dropped slots remain
separately visible without changing emulated DMA progress.
AI FIFO admission and DAC start are separate typed events. Each accepted
buffer receives a monotonic `AiDmaId`; an idle enabled FIFO reports its start
with admission, a CONTROL-gated buffer reports the later enable edge, and a
second-slot buffer reports the exact completion-cycle promotion. PCM is still
copied at admission, before guest RDRAM can change. Every admitted DMA also
carries a frame-zero presentation marker through the stateful resampler and
host ring. When cpal consumes that marker, its callback timestamp predicts the
host playback `Instant`; a bounded atomic slot joins that observation to the
matching typed `AiDmaStarted` instant. Start-first and callback-first are both
valid and neither can publish a half-anchor. Underrun, contention, eviction,
retiming, or stream error invalidates the current continuity generation.
The backend reports that generation even while it has no complete anchor, so a
joined presentation diagnostic can discard the prior correlation immediately
and wait for a later DMA to establish a complete anchor in the new generation.

The shell maps exact scheduled VI instants through one emulated-cycle to
host-wall epoch rather than accumulating rounded field durations. Lag beyond
50 ms moves that epoch (`EmulatedWallClock::forgive_lag`). Audio presentation anchors are correlation measurements only:
callback-inserted silence or host buffering must not feed back into VI or guest
pace. The callback never advances or retimes the executor, AI, VI, a timer, or
any guest-visible clock.

The opt-in
`FN64_AV_SYNC_PROBE` selects the first above-threshold stereo frame after a
configurable quiet interval (`FN64_AV_SYNC_QUIET_MS`, with
`FN64_AV_SYNC_THRESHOLD` selecting the sample magnitude), carries that
identity and source-frame position
through the stateful sinc filter, and records the exact callback slot that
crosses it. The callback converts cpal's predicted callback-to-playback stream
timestamp plus that intra-buffer frame offset into one wall `Instant` without
locking. Ring eviction and live DACRATE retiming are explicit invalidation
flags; neither silently produces a phase claim. This landmark diagnoses audio
production/start/delivery. The title-neutral video half is selected with
`FN64_AV_SYNC_VIDEO_HASH` and an optional one-based
`FN64_AV_SYNC_VIDEO_OCCURRENCE`. It counts only new renderer-owned
presentations, never expose redraws, and settles only after the corresponding
window submission succeeds. The result binds the RGBA hash, explicit source
or post-VI stage, and stage-specific presentation generation to the exact typed
VI-edge cycle carried by that renderer request and to the post-submit wall
`Instant`. `fn64.host-presentation.v10` serializes that stage, a neutral
`presentation_generation`, and the renderer-batch and admission-keyed guest-task
observations described below. Renderer-worker records carry scheduled thread
CPU duration when the host exposes that clock; wall minus thread CPU is labeled
non-CPU wall and does not by itself distinguish blocking from preemption. When
`FN64_AV_SYNC_CUE_ID` supplies an opaque
experiment identity, v10
also records the exact audio and video halves and emits their rational guest
cycle and signed host-time pair only if the callback's audio-continuity
generation is still current. It requires both exact probes; the runtime does
not infer correspondence from nearest timestamps. Schema v10 retains v9's
distinction between the
host stream's successful preactivation return from the first active DMA's
payload queue, emulated start, guest-authorized PCM-delivery activation, and
first delivery callback. Both v8 and v9 remain readable for existing traces;
v8 treats its first-DMA `play` return as the delivery boundary. Schemas before
v8 are rejected rather than silently
treated as complete: v1's `source_generation` cannot describe a post-VI Wgpu
field, v2 has no renderer-batch record contract, v3 has no exact-cue authority,
v4 has no execution-mechanism identity, and the independently developed v5
dialects each omit either per-admission lifecycle or exact-cue/startup authority.
Schema v6 has no renderer-worker CPU clock, so it cannot separate CPU-consuming
worker time from non-CPU wall time. Schema v7 has no per-callback underrun
timestamp or distinct renderer-scanout and window-submission spans, so it cannot
attribute lost audio continuity to the host owner active at that instant.
Schema v8 added those host-only observations. The realtime callback publishes
only content-free counters through a bounded allocation-free queue: empty and
short rings retain their exact pre-drain depth, while producer contention uses
a null depth because the callback could not inspect the ring. Queue loss is an
explicit record and makes attribution incomplete. Schema v9 also carries a
bounded calibration stream: each producer admission names its typed AI DMA id,
exact resampled sample-slot count, post-push ring depth, negotiated host rate,
and channel count, while the callback publishes only its first requested slot
count and later geometry changes. The
realtime producer uses `try_lock` and reports explicit loss rather than
allocating, waiting, or changing delivery. These records permit timestamp
correlation of an underrun with the preceding and following DMA admissions
without exposing PCM or making host buffering guest clock authority. Five
mutually exclusive host
activity labels (`waiting`, `guest_step`, `device_advance`, `vi_scanout`, and
`window_present`) diagnose ownership; they are not N64 states and never feed a
guest clock. One renderer VI operation span retains both source and post-VI
generation/availability outcomes because one backend call produces them and
at most one can be ready. Exact retrace/stage/generation identities join a
ready outcome to its successful window span and existing presented-field
record. Ready fields superseded by normal redraw suppression remain explicit
unsubmitted observations rather than malformed joins. The shell drains VI
observations after every pump, independent of redraw submission, so a long
suppressed interval cannot overflow the bounded producer.
Once
both halves settle, the shell
reports signed video-minus-audio deltas in guest cycles and host milliseconds;
a dropped or retimed audio landmark stays labeled and cannot silently become a
phase claim. Choosing corresponding cues and comparing them with an external
reference remain experiment inputs rather than title knowledge in the runtime.
The exact FNV RGBA identity is a lazy per-presentation authority. The frame
tripwire, frame-dump filename, enabled presentation trace, unsettled video-sync
probe, nonuniform first-frame log, and 60-swap heartbeat demand that same
cached value; ordinary intervening fields do not scan every RGBA byte merely
to discard an identity no consumer requested.
`FN64_AV_SYNC_FRAME_DUMP` may name a diagnostic-only directory outside the
repository; the shell writes its latest cached prior presentation when that
audio landmark settles. The next redraw has not occurred at this polling
point, so this is a visual observation aid, not the nearest-field claim or an
exact VI cue binding, and game-derived pixels remain forbidden from git.
Guest-order AI sample decoding reuses one thread-owned buffer across
submissions, and disabled audio diagnostics are launch-time cached values, so
the ordinary DMA path neither reallocates its sample vector nor scans the
process environment at buffer cadence.
That split is also enforced by the Rust seam: `AiSamplePeriod` carries the
device clock and DAC divisor without loss, guest and host whole-Hz rates remain
distinct nonzero compatibility types, `GuestPcm16` proves complete interleaved
frames, and
guest sample slots, host sample slots, host frames, and guest DMA bytes cannot
be passed interchangeably. Raw integers exist only at device, cpal, atomic,
and C-ABI edges where their representation is required.

The game-neutral multiplayer-input foundation follows the same ownership
rule. `fn64-runtime::multiplayer` gives a transport/input coordinator only the
producer half of a bounded mailbox carrying immutable, session- and
controller-poll-qualified bundles. The simulation thread exclusively owns the
consumer, deterministic reorder window, recording, replay cursor, and the
authoritative SI poll gate (`fn64-abi`; the shell does not install it yet). A
poll names one exact session, fixed port set, and SI/PIF read-transaction
ordinal. Missing input leaves that ordinal
unconsumed and returns an error; it never becomes an inferred neutral pad.
Duplicate, conflicting, stale, wrong-session, wrong-port-set, and
outside-window bundles fail explicitly. Network sockets, relay/NAT policy,
lobbies, and executor/RDRAM access are deliberately absent from the module.
See `docs/NETPLAY.md` for the integration boundary and staged scope.

This mechanism is delayed-lockstep groundwork, not rollback or savestate
support. It does not alter the whole-function lane's arbitrary-native-
continuation limit documented in the negative result below. The ABI/SI gate is
implemented for host-driven virtual-time advances: with a source installed, the
SI owner consumes one exact bundle at controller-read admission before the PIF
samples input, and a missing bundle surfaces a typed `ControllerInputWait`
holding the SI event and later same-cycle work (`docs/NETPLAY.md`). Guest-
initiated time advances (such as blocking EEPROM waits) cannot suspend mid-shim
and trap if input is missing, and the shell/session layer still updates live
controller state between steps rather than installing the gate.

`fn64-rt64` depends on `fn64-render`, which owns the backend-neutral task,
microcode-admission, runtime-policy, and raw-DPC completion seams, and on
`fn64-runtime` for persistent RSP memory and device value types. It is the ONLY
crate in the workspace permitted to contain C++ or call into RT64's C++ API.
Rationale, three reasons:

1. **License and language boundary are the same boundary.** RT64 is MIT but
   C++; keeping all `cxx`/`bindgen`/raw-FFI surface in one crate means a
   `cargo geiger`-style or manual audit of "where is this workspace not
   memory-safe Rust" has exactly one crate to look at, not a foreign-function
   call site sprinkled through the runtime.
2. **The gfx task handoff is explicitly an open question, not a settled
   contract** (`ABI-SURFACE.md` section (e): "the gfx task handoff signature
   that RT64 consumes is NOT visible from generated RecompiledFuncs C in this
   snapshot for either game -- no direct osSpTaskLoad/osSpTaskStartGo
   `_recomp` call site found... this is a real gap, not a resolved ABI
   point"). Quarantining the unresolved seam in its own crate means the
   uncertainty doesn't leak into `fn64-runtime`'s otherwise well-specified
   scheduler/queue model; when the real call shape is observed (a profile.toml
   rename reaching that call site), only `fn64-rt64` and the `fn64-abi` glue
   need to change.
3. **Independent buildability.** A contributor working on scheduler
   correctness should never need a C++ toolchain or RT64 checked out. Only
   building `fn64-shell` (which needs real graphics output) pulls in
   `fn64-rt64`; `cargo test -p fn64-runtime -p fn64-abi` stays pure-Rust and
   fast in CI.

#### License boundary: what the RT64 wrap is allowed to link (LIVE CONSTRAINT)

fn64's linked binary stays MIT/Apache-clean **only because the RT64 build is
scoped to its render/HLE path.** This is a standing build constraint, not a
one-time finding — re-check it whenever the RT64 pin moves or the wrapper's
CMake scope changes.

**The rule: build RT64 as a static lib for its render/HLE target only, and do
NOT enable the mupen64plus plugin target.** `mupen64plus-core` is **GPLv2**
(source: `third_party/rt64/src/contrib/mupen64plus-core/LICENSES`, "licensed
under the GNU General Public License version 2"). It is not linked today:
RT64 puts only `.../mupen64plus-core/src/api` on the *include path*
(`third_party/rt64/CMakeLists.txt:421`) to consume the mupen plugin ABI
headers (`m64p_*` descriptor types), and no RT64 source outside `contrib/`
`#include`s an `m64p` header in the evaluated tree. That include exists for
RT64's own future emulator-plugin build — a feature its `README.md:6` says is
"not available in this repository yet." Enabling that target is what would
pull GPL into fn64's binary.

Everything else RT64 links is permissive, audited 2026-07-16 against the
`reference-title-recompiled/third_party/rt64` @ `f0728a2` checkout: RT64 itself MIT
(`third_party/rt64/LICENSE`); `plume` GPU abstraction + `re-spirv` MIT
(`src/contrib/plume/LICENSE`, `src/contrib/re-spirv/LICENSE`);
`imgui`/`implot`/`im3d`/`hlslpp`/`VulkanMemoryAllocator`/`stb`/`ddspp` MIT or
public-domain; `xxHash`/`zstd` BSD; `nativefiledialog-extended` Zlib;
`spirv-cross` Apache-2.0; `dxc` LLVM/Apache-with-exception and build-time only
(a shader compiler binary, not linked into the runtime —
`third_party/rt64/CMakeLists.txt:39-61`).

The same one-crate quarantine that bounds the unsafe audit bounds this license
audit: there is exactly one crate to check.

**Provenance note (clean-room):** RT64 is HLE "directly reverse engineered by
observing console behavior" (its `README.md`) — it studied *hardware output*,
not copyrighted game code. That is different in kind from the matching
decompilations this project rejects, and consuming it as an MIT dependency does
not touch fn64's own from-ROM-bytes provenance for game code. `raster.rs:17-24`
already cites RT64's MIT `shared/rt64_color_combiner.h` as its algorithm
source; reading MIT RT64 is an allowed source under AGENTS.md, GPL runtime
internals are not.

No longer planned-only: `fn64-cpu-runtime-codegen` emits typed Rust against the
linked `fn64-cpu-runtime` execution runtime. Generated shard crates depend only
on that runtime package, so an emitter-only edit cannot invalidate their
normal Cargo dependency edge. `fn64-recomp` remains the N64Recomp comparison
adapter. Together they provide the second lane below.
