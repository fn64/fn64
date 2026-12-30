# User Memory Rules & GameShark / Action Replay Importer

fn64 provides a clean-room, deterministic memory-rule engine for offline local
play and debugging. Zero per-game tables, zero commercial game titles, zero
ROM keys, and zero bundled cheat databases exist anywhere in the repository:
rules are supplied strictly as external user files and validated into one
versioned typed IR before activation.

## Typed Memory Rule IR (`fn64_abi::memory_rules`)

Every rule in a [`MemoryRuleGroup`](../crates/fn64-abi/src/memory_rules/mod.rs)
carries:

- `version`: schema version (`MEMORY_RULE_IR_VERSION = 1`).
- `rule_id` and `label`: unique rule identifier and human-readable label.
- `enabled`: per-rule toggle; disabling a rule removes it from execution and
  from the active simulation manifest digest.
- `sequence_number`: unique `u64` defining the exact deterministic execution
  order on each VI boundary.
- `event`: `MemoryRuleEvent::OnViBoundary` — rules execute strictly between
  guest steps on the simulation thread at committed VI retrace boundaries,
  never via an unconditional per-instruction callback.
- `address`: `RdramRuleAddress` — a validated newtype covering physical RDRAM
  (`0x0000_0000..0x0080_0000`), KSEG0 (`0x8000_0000..0x8080_0000`), or KSEG1
  (`0xA000_0000..0xA080_0000`), width-aligned and strictly data-only. MMIO
  registers (RDRAM regs, SP, DP, MI, VI, AI, PI, RI, SI, e.g. `0xA400_0000`),
  cartridge ROM/PIF ranges (e.g. `0xB000_0000`), out-of-range RDRAM targets,
  and live executable code ranges are rejected loudly before any rule in the
  group activates.
- `width`: `U8` (1-byte aligned, value `0x0000..=0x00FF`) or `U16` (2-byte
  aligned, big-endian N64 byte order).
- `predicate` can be `Always`, a bounded RDRAM comparison (`Eq` or `Ne`),
  the offline `GsButton` input, or a conjunction `All([...])` of predicates.
- `action`:
  - `Watch`: read-only observation (does not mutate guest memory or simulation
    digests).
  - `WriteOnce { value }`: applies once on the first matching VI boundary while
    enabled.
  - `Freeze { value }`: applies on every matching VI boundary while enabled.

## Coherent Execution & Zero-Delta Guarantees

- **Single execution owner:** `execute_on_vi_boundary` runs on the simulation
  thread at every committed VI retrace boundary in strict `sequence_number`
  order.
- **Memory & GPU coherence:** reads synchronize overlapping GPU-resident
  ranges before reading; writes enforce data-only checks against live
  executable ranges, synchronize and invalidate overlapping GPU-resident
  ranges, and route through `write_guest_physical` (`WriterChannel::HostAbi`)
  so the mutation journal and dynamic dirty-line tracker remain coherent.
- **Canonical simulation manifest digest:** `active_simulation_rules_digest()`
  computes a domain-separated SHA-256 over active simulation-mutating rules in
  `sequence_number` order and returns `None` when no simulation-mutating rule
  is active (empty, disabled, or watch-only).
- **Save states, flight records, and state digests:**
  - Save-state headers (`SlotMeta`) record `memory_rules_digest` (and fired
    `WriteOnce` sequences) only when active, refusing incompatible loads before
    restoring state. When inactive, header bytes are bit-identical to rule-free
    saves.
  - `FlightPolicyIds.memory_rules_digest_sha256` is omitted when `None` (zero
    JSON delta) and recorded when active.
  - `simulation_state_digest()` omits memory-rule fields when inactive, so
    disabled rules execute bit-identically to a rule-free run.

## GameShark / Action Replay Importer (`fn64_abi::memory_rules::gameshark`)

The importer parses the documented public 8-hex + 4-hex line dialect into the
same typed `MemoryRuleGroup`:

| Opcode | Width | Meaning |
|---|---|---|
| `80xxxxxx 00yy` | `U8` | Freeze byte at KSEG0 RDRAM `0x8000_0000 \| xxxxxx` |
| `81xxxxxx yyyy` | `U16` | Freeze big-endian halfword at KSEG0 RDRAM (2-byte aligned) |
| `A0xxxxxx 00yy` | `U8` | Freeze byte via KSEG1 alias mapped to physical RDRAM |
| `A1xxxxxx yyyy` | `U16` | Freeze big-endian halfword via KSEG1 alias (2-byte aligned) |
| `5000XXYY ZZZZ` | Next write | Repeat the following constant write XX times |
| `88xxxxxx 00yy` | `U8` | Freeze a KSEG0 byte while the GS button is held |
| `89xxxxxx yyyy` | `U16` | Freeze a KSEG0 halfword while the GS button is held |
| `D0xxxxxx 00yy` | `U8` | Equal-to activator (`Eq`) guarding the next line |
| `D1xxxxxx yyyy` | `U16` | Equal-to activator (`Eq`, 2-byte aligned) guarding the next line |
| `D2xxxxxx 00yy` | `U8` | Not-equal activator (`Ne`) guarding the next line |
| `D3xxxxxx yyyy` | `U16` | Not-equal activator (`Ne`, 2-byte aligned) guarding the next line |

A `50` repeater must precede an `80`, `81`, `A0` or `A1` write. All fields
are hexadecimal. `XX` counts the original write (1 to 255 total), `YY` is an
unsigned byte stride and `ZZZZ` increments the value after each write,
wrapping at 8 or 16 bits. For example, these lines write `FE`, `00` and `02`
two bytes apart when the comparison matches.

```text
D0100000 0001
50000302 0002
80100010 00FE
```

The importer assigns each expanded write a unique ID and sequence number.
It checks every address for alignment and RDRAM bounds without address
wrapping. Consecutive `D0` through `D3` comparisons guard each resulting
write independently, in order. A group may contain up to 4,096 expanded
rules and 4 MiB of expanded labels. Predicates allow up to 64 leaves.

The GS button starts released. A host calls
`fn64_abi::memory_rules::set_gameshark_button_pressed(bool)` on the simulation
thread. There is no default keyboard or controller binding. The level is
sampled once per VI boundary. Released button writes skip even the comparison
reads and leave guest memory unchanged. The configured predicate stays in the
manifest digest across presses so save and profile identity remain stable.
Clearing the group resets the button. Netplay rejects both the setter and
rule installation.

Comments (`#`, `//`, `;`, `--`) and optional `[label]` headers are supported.
Malformed codes, dangling activators, unsupported opcodes and out-of-width
values reject the entire group. For code changes use a `.bps` or `.ips` soft
patch. The importer rejects `EE`, `F0` and `F1`.

## CLI & `fn64.toml` Configuration

Pass a local rule file on the command line or in `fn64.toml` (there is no
`FN64_*` environment variable):

```sh
fn64 --rom path/to/rom.z64 --memory-rules path/to/rules.gs
fn64 --rom path/to/rom.z64 --memory-rules path/to/rules.toml
```

Or in `fn64.toml`:

```toml
memory-rules = "/path/to/rules.toml"
```

Pass `--no-memory-rules` to ignore any `memory-rules` configured in `fn64.toml`
for a single launch. Switching ROMs from the home window, dropping a new ROM,
launching an online room runner, or overriding a different `rom` from `fn64.toml`
on the command line without an explicit `--memory-rules` automatically suppresses
inherited rules so rules cannot leak across games or into online matches.

Example clean-room synthetic TOML rule file:

```toml
version = 1
group-id = "synthetic-demo"
label = "Synthetic Local Rules"

[[rules]]
rule-id = "watch-word"
sequence-number = 10
address = "0x8010_0000"
width = "u16"
action = "watch"

[[rules]]
rule-id = "once-byte"
sequence-number = 20
address = "0x8020_0010"
width = "u8"
action = "write-once"
value = "0x2A"

[rules.predicate]
kind = "eq"
address = "0x8010_0000"
width = "u16"
value = "0x0001"
```

### Offline-Only & Lane Restrictions

- **Refused in netplay and online rooms:** combining `--memory-rules` with
  `--netplay-*` or `--room-link` fails closed at startup, and the ABI enforces
  a bidirectional netplay interlock covering both M1 memory rules and M4 WASM
  extensions (`fn64_abi::memory_rules::set_netplay_session_active` <->
  `fn64_abi::extension::install_extension`).
- **Shared coherent snapshot/commit helpers (Tier 3 M4):** M1 exposes
  crate-private coherent RDRAM snapshot and single-effect write helpers plus
  mutator span overlap checks to `fn64_abi::extension` so VI-boundary extension
  snapshots run strictly after M1 rules and extension writes share the same
  GPU sync/invalidation and `WriterChannel::HostAbi` journal path (see
  [WASM-EXTENSIONS](WASM-EXTENSIONS.md)).
- **Refused in linked builds:** `--memory-rules` requires an unlinked
  `runtime-rom` build.
- **Bypasses cached unpatched AOT builds:** launches with `--memory-rules`
  automatically run on the dynamic-mapped runtime lane rather than execing a
  cached native AOT binary, and disable observed-code AOT recording for that
  session.
