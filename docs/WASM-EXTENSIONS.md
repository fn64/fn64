# Capability-Scoped Metered WebAssembly Extensions (Tier 3 M4)

fn64 supports opt-in, deterministic, fuel-metered WebAssembly extensions
declared inside offline `fn64.mod-profile.v2` mod profiles. Default builds of
`fn64-shell` carry **zero** WebAssembly runtime dependencies and remain
byte-identical when unarmed.

## Architecture & Crate Isolation

- **`crates/fn64-extension-host`**: Optional pure-Rust structural validator and
  deterministic interpreter built on pinned `wasmi = "=2.0.6"`
  (`default-features = false`, `["stable", "std", "validate", "deterministic", "portable-dispatch"]`)
  and matching `wasmparser = "=0.228.0"` (`["std", "validate", "features"]`).
  Zero dependency on `fn64-abi`, `fn64-runtime`, `fn64-session`, or `fn64-shell`;
  all inputs and outputs cross as owned scalars.
- **`crates/fn64-shell` (`--features wasm-extensions`)**: Opt-in Cargo feature
  implying `runtime-rom` and `dep:fn64-extension-host`. Disabled builds reject
  `fn64.mod-profile.v2` extension profiles cleanly at preview without pulling
  any WASM crates into the dependency graph.
- **`crates/fn64-abi/src/extension`**: Simulation-thread-only typed driver slot
  behind an object-safe `ExtensionRuntimeAdapter` trait (zero `extern "C"`
  additions, zero WASM dependency in `fn64-abi`). Reset alongside M1 memory
  rules on session teardown.

## Manifest Schema (`fn64.mod-profile.v2`) & Grants

`fn64.mod-profile.v1` stays strictly closed and rejects both the `extension`
table and v2 permission tokens. `fn64.mod-profile.v2` extends the M2 profile
shape with exactly one package owning one `extension` table:

```toml
schema = "fn64.mod-profile.v2"
id = "example-ext"
source_sha256 = "<64-hex>"
output_sha256 = "<64-hex>"

[[packages]]
id = "ext-pkg"
version = "1.0.0"
dependencies = []
permissions = ["event.vi", "snapshot.cells", "effect.write"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "module.wasm"
sha256 = "<64-hex>"
target_sha256 = "<64-hex>"
events = ["vi"]
cells = [{ id = 0, address = 2148532224, width = "u16" }]
effects = [{ id = 0, cell = 0, action = "write-once" }]
```

- **Exact grant set equality:** `event.vi` and/or `event.poll` (events sorted
  unique in `vi` before `poll` order), `snapshot.cells` iff `cells` is nonempty,
  and `effect.write` iff `effects` is nonempty (effects require `event.vi` and
  reference validated cells with pairwise disjoint physical spans also disjoint
  from M1 mutating rules).
- **Canonical digest `E` (`fn64.extension.v1\0`):** SHA-256 over owner ID, ABI
  (`fn64.ext.v1`), module SHA-256, derived ROM SHA-256 (`D`), ordered events,
  cells `(physical u32be, width)`, effects `(cell u16be, action)`, sorted
  grants, exact runtime version (`wasmi-2.0.6`), policy version (`1`), and the
  approved host data-range evidence digest (`fn64.extension.ranges.v1\0`).
- **v2 receipts (`S` and `R`):** `fn64.mod.sim.v2\0` and
  `fn64.mod.receipt.v2\0` append `E` to the v1 field sequences without altering
  any v1 hash. Preview renders owner package, module 12-hex prefix, physical
  cell spans, effect actions, and execution budgets before user approval.

## Deterministic Metered ABI (`fn64_v1`)

Modules must export **exactly one** function `on_event(kind: i32, ordinal: i64,
cycles: i64) -> i32` returning `0` to commit (`kind = 1` VI, `kind = 2` poll).
Only module `fn64_v1` function imports matching declared grants are admitted:

| Import | Signature | Authorization & Semantics |
|---|---|---|
| `cell` | `(i32) -> i32` | VI only with `snapshot.cells`; returns zero-extended U8/U16 from prevalidated snapshot |
| `pad` | `(i32) -> i64` | Poll only with `event.poll`; port `0..=3`, `0` when absent, else `(1 << 32) \| word_be` |
| `get` | `(i32) -> i32` | Private 64-word state (`0..64`), sees pending writes |
| `put` | `(i32, i32) -> ()` | Updates pending private state word (`<= 64` calls per event) |
| `emit` | `(i32, i32) -> ()` | VI only with `effect.write`; stages at most 1 typed effect within declared width |

### Structural Admission & Runtime Budgets

- **Integer core only:** rejects floats, SIMD, atomics/threads, tables,
  indirect calls, reference types, mutable globals, memory64, bulk memory,
  passive data, start functions, custom sections, and `memory.grow`.
- **Structural limits (checked before allocation):** binary `<= 256 KiB`,
  `<= 128` functions (including imports), `<= 64` types, `<= 16` params/func,
  `<= 1` result, `<= 256` locals/func, `<= 64` control nesting depth,
  `<= 32,768` total operators, at most one fixed 64 KiB private linear memory
  (`min = max = 1`), `<= 64 KiB` active data.
- **Per-event isolation & metering:** fresh `wasmi::Store` + resource limiter
  + fresh private memory per event; immutable precompiled module reused.
  `50,000` fuel/event (no carry/retries), `<= 128` host calls, `<= 64` `put`
  calls, `<= 64` call frames, `64 KiB` value stack, `<= 64` polls between VIs.
- **Fault policy:** traps, budget exhaustion, nonzero exit, invalid indices,
  duplicate emission, reuse of a fired `write-once`, or failed coherence
  discard pending state/effects, record the structured fault (module 12-hex
  prefix, event kind, ordinal, fault code), and poison the session so the guest
  cannot resume with a silently disabled module.

## Boundary Ordering, Data Ranges, Checkpoints & Netplay Interlock

- **Boundary order:** committed nonempty live standard-controller PIF reads are
  captured after `commit_authoritative_poll` (excluding boot capture, queries,
  absent ports, and held retries) and merged with committed VI presentations by
  emulated cycle (poll strictly before VI on ties) after host/fabric/executor
  borrows release. On VI: presentation -> M1 `execute_on_vi_boundary` ->
  extension snapshot, evaluation, and single coherent RDRAM commit via M1's
  shared `WriterChannel::HostAbi` path.
- **Host-confirmed non-executable data ranges:** every granted cell must lie
  inside a positively classified `HostConfirmedDataRange` disjoint from live
  executable mappings (including dynamically executed instruction words tracked
  for module-only sessions). Event-only profiles (`cells = []`) require no data
  ranges.
- **Save-state checkpoint (bit 6, exact 340 bytes):** `SlotMeta` flag bit 6
  (`FLAG_EXTENSION_CHECKPOINT`, legal only alongside bit 5 `FLAG_MOD_PROFILE`)
  encodes `version=1`, `E`, `vi_ordinal`, `poll_ordinal`, `polls_since_vi`,
  rolling SHA-256 `event_digest`, `fired_effect_mask`, and 64 `u32be` state
  words. The checkpoint is separate from the ABI payload. Bare `capture()`/`restore()` refuse
  when armed so checkpoints cannot be omitted. `simulation_state_digest()`
  includes the 340-byte checkpoint only when armed.
- **Offline-only netplay interlock:** combining WASM extensions with netplay or
  rooms is refused at CLI/profile validation and enforced bidirectionally in
  `fn64-abi` (`set_netplay_session_active` <-> `install_extension`) even for
  event-only modules.
