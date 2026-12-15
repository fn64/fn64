# When does a ROM need rebuilding?

**Run one dynamic probe per revision for runtime correctness.**
[probe-at-main](../scripts/probe-at-main.sh) caches by tool and commit.
For AOT-specific fixes and ms/VI claims, build the seven admitted ranks and
~15 eligible controls once per ROM, profile and side. Run fresh interleaved
trials. Reserve the 341-ROM Stage A sweep for discovery, capture, codegen
or gate changes. Keep older passes dated per [ledger rules](CORPUS-LEDGER.md).
Recheck affected probes before claiming fresh Stage A evidence.

[Stage A and field AOT](FAST-LOOP.md) build their Cargo dependencies once
per configuration. Cold and captured Stage A share one O1 compile, link and
arbitrary-PC execution path, except early refusals and unsupported captures.
Fields use different live-word shards. Both call rustc directly, outside Cargo
timings and sccache (55% host Rust hits). In `gate_rom_recompile.rs`,
`ShardCacheContext` hashes generated units, compiler, flags and the entire CPU
runtime rlib. A changed archive misses every shard. K10-only changes can reuse
shards but still rebuild the driver. The [Rust shell](../crates/fn64-shell/rs/Cargo.toml)
links one title. Its generated function crate depends on the CPU runtime via
`recompile_rom.rs`, so Cargo recompiles it on that dependency change and runs
fat LTO. The C bridge can relink unchanged objects.

## What to optimize first

Lane 8's private `lane8-a1709c52/profile.json` gives cold Stage A median/p90
examples in seconds. Discovery + pack took 6.29/20.02, emission 0.047/0.366,
parallel shard rustc 10.12/52.38 and driver 0.46/1.64 **including** linker
0.062/0.129. Totals were 17.29/75.16.

| Priority | Evidence and recommendation |
|---|---|
| 1. Complete field executable | Seven dirty experimental `block-release/play-o3-fat/*/build.json` receipts at 59a90ebd spent 1,285 of 1,673 summed wall seconds in driver + LTO (77%), 301 in shards. A clean exact repeat can skip the driver. Unique keys save nothing. |
| 2. Shared builds and profiles | Reuse one discover and one K10 artifact set across ROMs. Lane 7's `eret/landed/build.log` shows 70 s setup once. Keep Stage A O1. Main offers O2/O3 and optional ThinLTO for fields. Seven `native/gate` experiments spent 325/428 s in shards. |
| 3. Shape and scheduling | Already capped at 2,048 words/function and 4,096/unit. Test one parameter at a time. Budget for [645–875% rustc CPU](PIPELINE.md#build-slots-the-studio-cpu-cap) before splitting independent ROMs onto MacBook. |
| 4. Linker | Even eliminating the p90 example's entire link saves only 0.13 s. Deprioritize lld versus ld-prime. |

[Opt-in field reuse](FAST-LOOP.md#reuse-an-exact-field-link) at 2a1cd3c4b
hit 4/4 deliberate repeats after two misses on ranks 2 and 5 (`play-o3-thin`).
With warm shards, one uncached link per ROM versus mean of two hits took
35.9 → 5.8 s and 44.7 → 14.2 s end to end. Summed CPU fell from 499 to 18 s.
Miss overhead was 6.6 and 4.3 s. Measure ordinary hit rate before making this
the default. Never cache performance results.

**Deferred until misses and break-even are measured** — stable per-function
buckets, ABI relinking, default LTO and PGO. Concrete Rust `RecompContext`,
`Rdram`, `BlockRun` and inline accessors make dropping the archive hash unsafe.
A versioned C ABI could move cold faults/MMIO behind opaque handles. Preserve
checked RAM access and dispatch in an inline shim and test ms/VI before adoption.

Cranelift (rustc backend and direct emission) — rejected: perf.
