# fn64 runtime completeness vs N64ModernRuntime

This is the mechanically maintained compatibility inventory for
N64ModernRuntime's public libultra `_recomp` shim surface. It measures ABI
surface coverage only. It does not claim that a present shim is cycle-exact,
hardware-exact, or behaviorally identical to the GPL reference runtime.

## Clean-room source and denominator

The canonical set is `crates/fn64-abi/nmr-surface.json`: 116 symbol names and
their subsystem grouping. It was transcribed from fn64's prior clean-room
inventory, whose provenance is N64Recomp's MIT `reimplemented_funcs` list,
N64Recomp-generated public ABI signatures, and public libultra names. It
contains no GPL implementation logic.

The denominator excludes N64Recomp's ignored functions, libc/libm renames, and
the codegen helpers `get_function`, `switch_error`, and `do_break`. Low-level
helpers that fn64 exports but N64Recomp does not include in the canonical 116
are reported separately rather than silently changing the denominator.

## Mechanical gates

Run the ordinary synchronization gate with:

```sh
scripts/check-nmr-surface.py --check-doc
```

It fails if the manifest is malformed, the live source changes without this
document being regenerated, a duplicate export appears, or the generated
matrix drifts. `cargo nextest run -p fn64-abi` runs the same check through
`tests/nmr_surface.rs`, and `scripts/lint-docs.py` runs it as part of the doc
gate.

Refresh this document after an intentional ABI change with:

```sh
scripts/check-nmr-surface.py --write-doc
```

The eventual full-surface release gate is:

```sh
scripts/check-nmr-surface.py --require-complete --check-doc
```

That strict command intentionally fails until all 116 canonical shims are
classified `implemented`, with zero partial, trap, or absent entries. Do not
weaken it to make a pre-parity tree green.

Once canonical parity is green, the broader runtime gate also checks every
adjacent `_recomp` export so title-specific helpers cannot hide outside the
116-name denominator:

```sh
scripts/check-nmr-surface.py --require-complete --require-all-exports --check-doc
```

## Behavioral parity frontier

The export gate is green, but behavioral parity is tracked independently.
Raw SI now executes controller query/read and external-channel EEPROM
probe/read/write packets. It also executes Controller Pak/Rumble Pak
accessory reads and writes with the public address and data CRCs. Transfer Pak
power/probe, mode/status, bank, and 16 KiB Game Boy bus windows run through
the same raw accessory protocol. Inserted cartridge images use typed ROM/RAM
state with ROM-only, MBC1, MBC2, MBC3, and MBC5 mappers, so mapper-register
writes and persistent cartridge RAM are not flattened into a guessed byte
array. Timer-bearing MBC3 cartridges advance seconds on exact guest-cycle
boundaries even while Transfer Pak power is off, retain immutable latch
snapshots, honor halt/resume, and implement the 9-bit day counter plus sticky
overflow carry. Plain MBC3 cartridge types do not fabricate timer registers.
Timer+battery types also support an exact-ROM-bound, checksummed v1 RTC
sidecar. The host explicitly injects checkpoint/resume Unix nanoseconds;
restore rejects clock rollback and materializes the elapsed interval once,
after which guest cycles are again the sole clock. Host timestamps and powered
mapper/latch/Pak state are not retained in runtime evidence, while the
materialized live RTC and subsecond phase remain covered.
The six public `osGbpak*` adapters use
that same bus for aligned reads/writes, sticky cartridge-removal status,
registration-header validation, and address-line connector checks. Their
documented 0.2-second initialization and 0.12-second power-on waits advance
the deterministic guest clock. EEPROM packets and `osEeprom*` share the
fabric's single save store and typed write-busy deadline;
`raw_eeprom_and_high_level_shims_share_one_backing_store` proves both
directions. A write latches eight bytes, leaves the backing store unchanged
until the exact guest-cycle deadline, exposes status bit `0x80` through Info
and overlapping raw Write responses, then commits without requiring another
SI command. Single high-level writes return after command acceptance;
high-level reads and consecutive writes poll the same state, while LongWrite
advances the public EEPROM Manager's conservative 15 ms timer once per block.
Raw 4-Kbit block addresses ignore their upper two bits as documented, while
the stricter high-level API rejects out-of-range addresses. Raw Controller Pak
blocks and high-level PFS notes share one authoritative physical image. The
host can select 1–62 32-KiB banks at runtime without recompiling the game.
Joybus writes in the upper address half update the retained bank latch, reads
there return zero, and lower-half transfers address the selected bank. Uniform
out-of-range selects on power-of-two capacities use the documented low-bit
mirror (including the published four-bank 5→1 vector); nonuniform select
payloads and out-of-range selects on odd capacities are rejected because their
latch/mirror behavior is not publicly established. Each bank contributes a primary
and backup FAT page in bank zero, the directory follows those tables, and the
checksum slot reserves the first physical page of every later bank. High-level
allocation/deletion encode global 16-bit page chains across bank boundaries;
raw metadata writes determine later discovery, chains, and free space.
Ambiguous FAT copies, cycles, shared pages, orphan pages, reserved boundary
pages, and invalid directory records report `PFS_ERR_INCONSISTENT`. These
rules follow the public
[Controller Pak hardware map](https://n64brew.dev/wiki/Controller_Pak) and
[filesystem geometry](https://n64brew.dev/wiki/Controller_Pak/Filesystem?oldid=5639).
Raw Rumble writes share the
typed motor latch with `osMotor*`. The parser distinguishes 4K and 16K EEPROM
identities, reports the documented absent-device responses, and traps
malformed shapes or checksums with protocol context.

A host can swap the Controller Pak and Rumble Pak of a connected controller
while the game runs (`fn64_abi::AccessorySwap`). Raw Joybus, `osCont*`,
`osPfs*` and `osMotor*` all see the same removal, empty slot and changed
accessory. The Controller Pak's bytes stay mounted while it is out. A swapped-in
Rumble Pak needs `osMotorInit` again, as the libultra manual requires. A save
state records how far the swap has got, so saving and loading work at any point
of it. No fn64 program starts a swap yet, and without one every
controller reply and evidence byte is unchanged. The timing choices are in
[section 22 of the hardware ambiguity log](HARDWARE-AMBIGUITY.md#22-swapping-a-controller-accessory-during-play).

In the linked shell, `controller-pak = true` under
`[game."<sha256>".settings]` equips port 1 with a Controller Pak after relaunch.
The setting contributes to the active simulation digest. Physical images live
at `<profile-saves>/<sha256>.p1.mpk`. The shell takes an exclusive writer lock
and atomically replaces the image after a guest pump with dirty PFS or Joybus
writes, with a final flush at exit. A process killed during a pump can lose
that pump's unflushed changes. Field capture uses a fresh in-memory image.
When a checksum-valid Pak ID is available, a valid copy must agree with the
image's bank count for the shell to mount it.

A game that the player picks on the shelf or drops on a window starts with the
Controller Pak if its cartridge uses one, including games that also support
the Rumble Pak. Other games and unlisted cartridges start with the Rumble Pak.
A saved `controller-pak` choice wins either way. Choose `false` for rumble,
including to resume a state made with the Rumble Pak, or `true` for storage.
Changing the default leaves existing pak files alone.

The app marks a player launch with `--players-game`. A bare `--rom` launch,
netplay, scripted input, field capture and field dumps keep the setting's plain
default. The isolated play recorder uses the cartridge rule unless given an
explicit pak choice. The accessory flags come from
ares (ISC), in `crates/fn64-shell/data/cartridge-accessories.txt`, keyed by a
hash of the cartridge code and generated by
`scripts/gen-cartridge-accessories.py`. The desktop packages carry its notice as
`LICENSE-ares`. A netplay room sends the host's pak only if `controller-pak = true`
is saved for that game.

If the pak file cannot be used, an offline game starts without it, whether the
player or the app chose the pak. The window says why for as long as the game
runs, and the log names the file. A match that needs the pak does not start, and
prints the path and the reason. A file that cannot be used is one that is locked
by another fn64, a link, a file with a second name (a hard link), read-only,
empty, or not a whole number of banks. None of them is changed. Only a missing
file is a new pak, and its first image gets the name complete and synced,
without replacing anything.

The app makes the saves folder when it starts, and so does a session started by
hand. Opening a pak never does: a folder that is gone by then may be on a disk
that went away, and a new one would start a second, blank history. Such a game
plays without the pak and without save states, and says so.

A session opens the saves folder once and does everything through that handle:
reading, writing, the copies, their cleanup and the backup before a load. Every
write goes to a file of its own that no other write can name, and only that file
is published. While the game runs, every replacement of the pak file first
checks that the lock in the folder is the one this session holds and that the
file is, by identity and contents, the one it opened or last wrote. If the folder
was moved, or another program changed, replaced or removed the file, fn64 stops
writing and keeps the changes in memory. The file keeps its permission bits.
Windows has neither folder handles nor file identities here, so there the paths
and contents decide. The Stage D runner uses the same file code.

Two gaps are accepted. A program that ignores the lock and replaces the pak file
in the instant between the last check and the rename loses its version, because
the rename does not look at what it replaces. And the lock is a file: if someone
deletes or replaces it by hand while a game runs, a second session can start on
the same pak. The first one notices before its next write to the pak or a copy,
except in that same instant.

A warning stays in the window, above the passing messages, for as long as its
cause does: the pak file or the cartridge save file refuses the game's changes,
the cartridge save has no file and is memory-only, the game plays without its
pak, or a load, Undo or Redo put a save in the game that the save files do not
hold yet. When a file takes the changes again, the warning goes and one message
says so.

Closing the window, a restart and a dropped ROM are decided by the emulation
thread between two fields. It stores the pak and the cartridge save once more,
and the game ends only if that worked or the player has read that it did not. So
a write that fails in the very last field is not missed, nor a FlashRAM page the
game wrote and never looked at again. A cartridge save that has no file keeps
the player in the same way, as soon as the game has stored something in it;
there is no copy of it. A restart that has to wait does not happen later by
itself.

A cartridge save file that cannot be created, written or synced does not end the
game (`cartridge_file.rs`). What it refuses stays in memory, the game goes on
with it, and every later save, and every request to leave, tries again. fn64
never replaces that file. It creates one only if there is none, never over one
that another program made meanwhile, and otherwise writes the changed bytes in
place; if that fails half way, it puts the old bytes back, which works unless
the disk refuses that too. A retry writes only what was refused, or what a
failed sync left in doubt. If another program has changed any of those bytes in
the meantime, the retry writes nothing: the file keeps that program's save, this
game keeps its own in memory, and the warning stays until the game itself saves
to the same place again. That is a best effort: a change that comes between the
check and the write, or that puts back exactly the old bytes, is not noticed.

Two windows of fn64 never write one cartridge save (`save_lock.rs`). A game
locks `<save>.lock` before it reads or creates the save, and holds that lock
until its process ends, however it ends. The lock file is beside the save
itself, with all links followed, so two profiles whose links lead to one save
share it. If the save has moved once the lock is there, the game locks it where
it is then. A linked game that migrates an old `<stem>.sav` first locks that
too, or the save it links to. A second window waits up to three seconds for each
lock, for one that is closing or restarting, and then does not start: "This game
is already open in another window." The library, a ROM dropped on a running game
and the host of a match ask first and say so in the window that is already open;
a game started by hand says it in the terminal, and one that loses the save
between the question and its start, only in the log. If the lock cannot be made,
as in a read-only folder or on a file system without locks, the game plays with
an empty save in memory, and says so, even if there is a save that could be
read. The same goes for a game picked in the app, and for the host of a match,
whose saves folder is gone. Two hard links to one save, a lock file that someone
deletes during play, versions of fn64 before this one and the Stage D runner's
`--save-dir` are not kept apart. Match guests and the trial of a native build
use a save folder of their own.

Links in the path of the save are followed once, when the game starts, and the
save stays at that place. A link that is changed later does not move it. If that
place itself leads elsewhere later, or its folder is gone, nothing is written
until it is back. If a link leads to a folder that is not there when the game
starts, the game plays with a save in memory, and says so.

"Has read" means that exactly this message was on screen for a second when the
player asked (`leave.rs`). Time while the window is minimized or covered does not
count, and the second starts again after it. So a double click is one request,
and one made before the message could be drawn does not count. If something else
is at stake by then, for example because no copy of the pak can be made any
more, the player is asked again. To show the message, the window closes the
settings, opens if it was minimized, and draws the drawer over black if the game
has no picture yet.

If the pak still cannot be saved when the player closes the window, fn64 writes
it, with the unsaved changes, to
`<sha256>.p1.unsaved-<unix-seconds>.mpk` in `<profile>/recovered`, or else in
`fn64-recovered` in the system's folder for temporary files. The window stays
open and says where the copy is; closing it after that quits. The copy is
brought up to date as the session ends. If the copy is no longer at that path, or
something other than a plain save file is there, fn64 leaves that alone and makes
another copy. To use the copy, quit fn64 and copy it over the pak file.

Known gaps in telling the player, all tracked in #1112: quitting from the macOS
menu makes the same copy but can only name it in the log; the message is part of
the drawer, so it may be behind the settings until the player leaves, and in a
window without the drawer it is only in the log; and a copy made as
the session ends can be at another path than the one that was shown, which only
the log says.

One gap loses a save, though two rare things have to come together: if the
display is lost for good, or the graphics driver reports an error, while such a
warning is up, the game ends at once and nobody is asked. What is only in memory
by then is gone, except for the copy of the pak.

Accepted as rare: another program replaces a file in the middle of a save with a
different file of exactly the same bytes, which fn64 then replaces, though no
contents are lost; it rewrites a `.kept-<n>` file during the load that made that
file; or the recovery folder is moved, or swapped for a link, between or during
two recovery copies, so a copy goes there or is not where the message says. After
repeated disk failures `.kept-<n>` files pile up until someone deletes them. On a
volume that renumbers files when they are renamed, one can be left behind by a
load that went well.

The shell keeps copies of the pak image in `<profile-saves>/<sha256>.p1.copies/`:
the last five session-start images that differ, the image from before the
latest burst of writes, and the image from before the previous session's latest
burst. A new pak is stored as it was formatted first, so that image is kept too.
A burst ends after two seconds of emulated time in which the game changed
nothing and the disk took every change; that value is fn64's choice. Each copy is
synced, read back and compared before the pak file or an older copy is replaced,
and a copy that fails leaves the pak file unchanged and is reported in the
window. The next session finishes a cleanup that was interrupted. Session copies
are named `session-<number>.mpk` with at least eight digits. Only names that fn64
would give are counted or removed; any other file in the folder stays. Where the
disk takes upper and lower case for the same name, a new session copy skips a
number that is taken, and a file with one of the two fixed names in capitals
stops the write instead of being replaced. So does a file that appeared or
changed under one of those names while the copy was being written. That is at
most seven copies, and one more while it is being written: 256 KiB for a standard
pak. The pak, its unfinished replacement and the `.pre-load.bak` of a save state
are one image each on top of that. The read-back can be served from the host's
file cache, so it does not prove what the disk holds after a power loss.

The same settings table accepts `flash-handle-vram` as an optional, aligned
32-bit KSEG0 or KSEG1 guest BSS address for FlashRAM titles. In cold-lane
shell builds, `FN64_SAVE_TYPE` defaults to `FlashRam` automatically when
FlashRAM host bindings are discovered (explicit `FN64_SAVE_TYPE` still takes
precedence), and `extract_flash_handle_vram` supplies a fallback
`OSPiHandle` base address from `osFlashInit` when `flash-handle-vram` is not
explicitly set in `fn64.toml` and `save_chip == FlashRam`. Explicit
`flash-handle-vram` always takes precedence over the discovered address. Title boot can proceed without a handle key; a guest call to `osFlashInit`
requires the registered address and validates it against RDRAM and the full
116-byte cartridge handle span. When a title executes its own guest-native
`osFlashInit` (no host handle address registered), `osFlash*` shims, direct
`PI_DOM2_ADDR2` (`0x0800_0000` / `0x0801_0000`) accesses, `osEPiReadIo`/`osEPiWriteIo`,
and `DEVICE_TYPE_FLASH` (`8`) PI DMAs share the same timed FlashRAM command
sequencer (`ReadArray`, `Status`, `SiliconId`, `LoadBytePage`, timed erase and
page program; unknown live CIR opcodes leave the sequencer unchanged).

VR4300 COP0 registers `PRId` (`15`, read-only `0x0000_0B22`), `Config` (`16`,
fixed bits `0x7006_6460` preserved across `MTC0`), `TagLo` (`28`), and `TagHi`
(`29`, hardwired zero) are modeled across both interpreter and codegen lanes
alongside the Rambus RDRAM chip register bank (`0x03F0_0000..=0x03FF_FFFF`).

Release evidence separately records typed committed save operations at the
authoritative storage boundary: raw and high-level EEPROM reads plus matured
programming commits, completed 32-KiB domain-2 SRAM DMA, FlashRAM read/write/
erase, and high-level or raw Controller Pak data read/write. It does not count
probes, requests that return before touching storage, Flash staging, pending
programs or erases, or Controller Pak upper-half reads and bank-latch writes.
A Flash program that returns an error after clearing bits still records the
commit. EEPROM events are owned by PiDma,
where both Joybus paths converge; raw Controller Pak events are emitted only
after a lower-half block operation succeeds against the typed Pak image.
Timed SRAM events are likewise recorded by PiDma at the exact PI commit cycle,
so a multi-device advance cannot reorder them around an SI callback.

Release evidence also records successful controller/accessory operations at
the authoritative high-level or raw Joybus boundary. Standard input reads,
Rumble motor controls, Transfer Pak reads/writes, and Voice reads/writes/
controls map to distinct closure paths; Controller Pak behavior remains bound
to the save/PFS operation path. Port configuration, identity queries, probes,
failed operations, and Rumble probe reads do not count. Raw PIF observations
retain wire order and are appended by the same device-fabric callback that
commits the command, while high-level adapters record only after their typed
operation succeeds. Installing a ROM clears this historical evidence so a
later release scenario cannot inherit an earlier device operation.
Representative-matrix verification requires the matching positive path for
every declared controller/accessory, rejects paths for undeclared devices, and
retains the exact canonical closure ledger in the verified-matrix v7 wire so a
saved result can revalidate those feature-specific facts without the source
reports.

Release schema v13 also retains every reached executable destination at the
authoritative entry boundary. Prepared native bodies record cycle plus stable
section/offset/link-VRAM identity; the Rust block lane records bank-qualified
PC plus the immutable runner-artifact identity. The report binds exact order,
a canonical unique set with counts, and separate digests for both views. The
verified-matrix v7 wire carries and independently revalidates that evidence.
Lookup probes and failed destinations are excluded, while unidentified or
cross-lane program evidence fails closed.

Voice now has one typed initialization and recognition-state authority across
the nine high-level shims, raw Joybus Info, raw `0x09` result and `0x0B`
status, the captured five-write `0x0D` initialization sequence, and captured
`0x0C` initialization/clear/start/stop controls. Info returns the captured
`00 01` device identifier and changes its readiness byte only after
`osVoiceInit`; `0x0B 00 00` reports the captured pre-initialization `01 00`
status pair and then the same READY/START/CANCEL/BUSY/END status as the
high-level handle, with the public Joybus CRC. The exact `0x0C` payloads
`00 00 01 00`, `02 00 nn 00`, `00 00 06 00`, and `05 00 00 00` finalize
initialization, clear the dictionary, start, and stop, respectively, and return
the captured payload CRC. A result-ready `0x09` read serializes host-injected
`VoiceData` into the captured 36-byte little-endian envelope and consumes the
same pending result as `osVoiceGetReadData`. Guest polling observes all five
documented lifecycle states, including `VOICE_STATUS_BUSY`, while host result
injection outside an active recognition request traps. The public
[Voice Recognition System manual](https://ultra64.ca/files/documentation/online-manuals/man/pro-man/pro26/26-08.html)
defines the lifecycle, and the public
[hardware summary](https://sites.google.com/site/consoleprotocols/home/nintendo-joy-bus-documentation/n64-specific/voice-recognition-unit),
[command notes](https://pastebin.com/raw/TcsfwpSM),
[communication trace](https://pastebin.com/raw/6UiErk5h), and public
[US](https://pastebin.com/raw/5Fr9G36N) and
[Japanese](https://pastebin.com/raw/rNe7CQNf) captures are the source for the
wire identifier, readiness/status bytes, byte order, control forms, ordered
initialization writes, result envelope, and CRC vectors.

This does not yet close SI accuracy: the DMA latency remains a deterministic
policy, the EEPROM's 15 ms compatibility deadline is not a measured
chip-revision timing model, and raw Voice is still partially closed. A `0x09`
read without a host-injected result has no established error response; `0x0A`
dictionary transfer lacks a proven region-independent staging/error contract;
`0x0D` power/gain writes remain unidentified beyond the exact initialization
sequence; and the captured `0x0C` dictionary-transfer mode lacks established
state/error semantics. Each of those paths records command-specific typed
unsupported evidence and traps rather than accepting a fabricated no-op.
Those are behavioral gaps even
though their public high-level shims are mechanically present below.

The ABI also exports public adapters outside the fixed N64ModernRuntime
inventory below. `osPfsIsPlug_recomp` now probes the shared typed PIF port
identities, honors `osContSetCh`'s active controller prefix, and synchronously
crosses the timed SI/event-queue boundary before writing its result. Its typed
in-flight transaction binds the private queue/message, caller thread,
registered-RDRAM destination, and latched bitmap in both pending and
posted-before-resume release evidence. A pre-existing blocked receiver is
rejected before SI starts rather than being allowed to steal the completion.
Its C ABI shape is link-checked without invoking a blocking shim outside a guest
coroutine, while spawned-thread tests cover completion order, shared-queue
rejection, evidence phase transitions, bitmap digest separation, and
busy/no-write behavior. This additional export does not change the canonical 116-symbol
denominator. Channel-count-dependent hardware timing and the documented
libultra-version conflict over failure value `1` versus `-1` remain explicit
residuals.

## Live surface

<!-- BEGIN GENERATED NMR SURFACE -->
_Generated by `scripts/check-nmr-surface.py` from `crates/fn64-abi/nmr-surface.json` and the live ABI source. Do not edit this block by hand._

Status meanings: **implemented** has no `unimplemented!` path in the shim; **partial** has a real path plus a loud unimplemented branch; **trap** immediately traps; **absent** has no exported `_recomp` definition. These are source-shape classifications, not claims of hardware-exact behavior.

Live headline: **116/116 canonical shims are exported** — 116 implemented, 0 partial, 0 immediate traps, and 0 absent.

| Subsystem | Total | Implemented | Partial | Trap | Absent |
|---|---:|---:|---:|---:|---:|
| core/OS | 28 | 28 | 0 | 0 | 0 |
| thread scheduler | 7 | 7 | 0 | 0 | 0 |
| message queue | 5 | 5 | 0 | 0 | 0 |
| timer | 4 | 4 | 0 | 0 | 0 |
| PI/ROM DMA | 8 | 8 | 0 | 0 | 0 |
| SI/controller | 6 | 6 | 0 | 0 | 0 |
| EEPROM | 5 | 5 | 0 | 0 | 0 |
| Flash | 13 | 13 | 0 | 0 | 0 |
| Controller Pak/PFS | 7 | 7 | 0 | 0 | 0 |
| Rumble Pak | 4 | 4 | 0 | 0 | 0 |
| AI/audio | 4 | 4 | 0 | 0 | 0 |
| VI/DP | 11 | 11 | 0 | 0 | 0 |
| RSP/SP | 5 | 5 | 0 | 0 | 0 |
| Voice/ISV | 9 | 9 | 0 | 0 | 0 |
| **Total** | **116** | **116** | **0** | **0** | **0** |

### Per-shim matrix

| Subsystem | Shim | Status | Evidence |
|---|---|---|---|
| core/OS | `__osInitialize_common_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:56` |
| core/OS | `osInitialize_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:69` |
| core/OS | `osGetMemSize_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:97` |
| core/OS | `osSetIntMask_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:11` |
| core/OS | `__osDisableInt_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:111` |
| core/OS | `__osRestoreInt_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:127` |
| core/OS | `osVirtualToPhysical_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1853` |
| core/OS | `osGetCount_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:169` |
| core/OS | `osSetCount_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:190` |
| core/OS | `__osSetFpcCsr_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:207` |
| core/OS | `osInvalDCache_recomp` | **implemented** | `crates/fn64-abi/src/cache.rs:16` |
| core/OS | `osInvalICache_recomp` | **implemented** | `crates/fn64-abi/src/cache.rs:29` |
| core/OS | `osWritebackDCache_recomp` | **implemented** | `crates/fn64-abi/src/cache.rs:40` |
| core/OS | `osWritebackDCacheAll_recomp` | **implemented** | `crates/fn64-abi/src/cache.rs:53` |
| core/OS | `is_proutSyncPrintf_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:89` |
| core/OS | `__checkHardware_msp_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:133` |
| core/OS | `__checkHardware_kmc_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:144` |
| core/OS | `__checkHardware_isv_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:155` |
| core/OS | `__osInitialize_msp_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:171` |
| core/OS | `__osInitialize_kmc_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:182` |
| core/OS | `__osInitialize_isv_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:193` |
| core/OS | `__osRdbSend_recomp` | **implemented** | `crates/fn64-abi/src/debug.rs:112` |
| core/OS | `__ull_div_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:89` |
| core/OS | `__ll_div_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:40` |
| core/OS | `__ll_mul_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:70` |
| core/OS | `__ull_rem_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:116` |
| core/OS | `__ull_to_d_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:137` |
| core/OS | `__ull_to_f_recomp` | **implemented** | `crates/fn64-abi/src/softmath.rs:153` |
| thread scheduler | `osCreateThread_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:112` |
| thread scheduler | `osStartThread_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:238` |
| thread scheduler | `osStopThread_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:398` |
| thread scheduler | `osDestroyThread_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:382` |
| thread scheduler | `osSetThreadPri_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:282` |
| thread scheduler | `osGetThreadPri_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:305` |
| thread scheduler | `osGetThreadId_recomp` | **implemented** | `crates/fn64-abi/src/thread.rs:359` |
| message queue | `osCreateMesgQueue_recomp` | **implemented** | `crates/fn64-abi/src/mesgqueue.rs:14` |
| message queue | `osRecvMesg_recomp` | **implemented** | `crates/fn64-abi/src/mesgqueue.rs:117` |
| message queue | `osSendMesg_recomp` | **implemented** | `crates/fn64-abi/src/mesgqueue.rs:35` |
| message queue | `osJamMesg_recomp` | **implemented** | `crates/fn64-abi/src/mesgqueue.rs:247` |
| message queue | `osSetEventMesg_recomp` | **implemented** | `crates/fn64-abi/src/mesgqueue.rs:210` |
| timer | `osGetTime_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:146` |
| timer | `osSetTime_recomp` | **implemented** | `crates/fn64-abi/src/system.rs:224` |
| timer | `osSetTimer_recomp` | **implemented** | `crates/fn64-abi/src/timer.rs:29` |
| timer | `osStopTimer_recomp` | **implemented** | `crates/fn64-abi/src/timer.rs:105` |
| PI/ROM DMA | `osCartRomInit_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1595` |
| PI/ROM DMA | `osCreatePiManager_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1880` |
| PI/ROM DMA | `osPiReadIo_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:2040` |
| PI/ROM DMA | `osPiStartDma_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:2070` |
| PI/ROM DMA | `osEPiStartDma_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1671` |
| PI/ROM DMA | `osPiGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:2110` |
| PI/ROM DMA | `osEPiRawStartDma_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1812` |
| PI/ROM DMA | `osEPiReadIo_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1934` |
| SI/controller | `osContInit_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2292` |
| SI/controller | `osContStartReadData_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2415` |
| SI/controller | `osContGetReadData_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2238` |
| SI/controller | `osContStartQuery_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2385` |
| SI/controller | `osContGetQuery_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2172` |
| SI/controller | `osContSetCh_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2365` |
| EEPROM | `osEepromProbe_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:749` |
| EEPROM | `osEepromWrite_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:903` |
| EEPROM | `osEepromLongWrite_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:934` |
| EEPROM | `osEepromRead_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:888` |
| EEPROM | `osEepromLongRead_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:919` |
| Flash | `osFlashInit_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1145` |
| Flash | `osFlashReadStatus_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1186` |
| Flash | `osFlashReadId_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1203` |
| Flash | `osFlashClearStatus_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1230` |
| Flash | `osFlashAllErase_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1242` |
| Flash | `osFlashAllEraseThrough_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1260` |
| Flash | `osFlashSectorErase_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1277` |
| Flash | `osFlashSectorEraseThrough_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1297` |
| Flash | `osFlashCheckEraseEnd_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1314` |
| Flash | `osFlashWriteBuffer_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1339` |
| Flash | `osFlashWriteArray_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1360` |
| Flash | `osFlashReadArray_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1384` |
| Flash | `osFlashChange_recomp` | **implemented** | `crates/fn64-abi/src/save.rs:1434` |
| Controller Pak/PFS | `osPfsInitPak_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:296` |
| Controller Pak/PFS | `osPfsFreeBlocks_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:327` |
| Controller Pak/PFS | `osPfsAllocateFile_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:348` |
| Controller Pak/PFS | `osPfsDeleteFile_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:373` |
| Controller Pak/PFS | `osPfsFileState_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:414` |
| Controller Pak/PFS | `osPfsFindFile_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:390` |
| Controller Pak/PFS | `osPfsReadWriteFile_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:458` |
| Rumble Pak | `__osMotorAccess_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2525` |
| Rumble Pak | `osMotorInit_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2462` |
| Rumble Pak | `osMotorStart_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2539` |
| Rumble Pak | `osMotorStop_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:2554` |
| AI/audio | `osAiGetLength_recomp` | **implemented** | `crates/fn64-abi/src/ai.rs:148` |
| AI/audio | `osAiGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/ai.rs:120` |
| AI/audio | `osAiSetFrequency_recomp` | **implemented** | `crates/fn64-abi/src/ai.rs:47` |
| AI/audio | `osAiSetNextBuffer_recomp` | **implemented** | `crates/fn64-abi/src/ai.rs:192` |
| VI/DP | `osViSetXScale_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:153` |
| VI/DP | `osViSetYScale_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:135` |
| VI/DP | `osCreateViManager_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:33` |
| VI/DP | `osViBlack_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:190` |
| VI/DP | `osViSetSpecialFeatures_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:117` |
| VI/DP | `osViGetCurrentFramebuffer_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:614` |
| VI/DP | `osViGetNextFramebuffer_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:643` |
| VI/DP | `osViSwapBuffer_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:173` |
| VI/DP | `osViSetMode_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:70` |
| VI/DP | `osViSetEvent_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:50` |
| VI/DP | `osDpSetNextBuffer_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:67` |
| RSP/SP | `osSpTaskLoad_recomp` | **implemented** | `crates/fn64-abi/src/task_dispatch/lifecycle.rs:3958` |
| RSP/SP | `osSpTaskStartGo_recomp` | **implemented** | `crates/fn64-abi/src/task_dispatch/lifecycle.rs:4071` |
| RSP/SP | `osSpTaskYield_recomp` | **implemented** | `crates/fn64-abi/src/task_dispatch/lifecycle.rs:5020` |
| RSP/SP | `osSpTaskYielded_recomp` | **implemented** | `crates/fn64-abi/src/task_dispatch/rsp_commit/audio_task.rs:243` |
| RSP/SP | `__osSpSetPc_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:12` |
| Voice/ISV | `osVoiceSetWord_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:250` |
| Voice/ISV | `osVoiceCheckWord_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:213` |
| Voice/ISV | `osVoiceStopReadData_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:336` |
| Voice/ISV | `osVoiceInit_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:167` |
| Voice/ISV | `osVoiceMaskDictionary_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:271` |
| Voice/ISV | `osVoiceStartReadData_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:312` |
| Voice/ISV | `osVoiceControlGain_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:292` |
| Voice/ISV | `osVoiceGetReadData_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:361` |
| Voice/ISV | `osVoiceClearDictionary_recomp` | **implemented** | `crates/fn64-abi/src/voice.rs:226` |

### Adjacent exports outside the 116

These low-level or title-specific helpers are real ABI exports but are not part of N64Recomp's canonical 116-name `reimplemented_funcs` denominator:

| Shim | Status | Evidence |
|---|---|---|
| `__osPiGetAccess_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1904` |
| `__osPiRelAccess_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:1916` |
| `__osSiDeviceBusy_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:1159` |
| `__osSiRawStartDma_recomp` | **implemented** | `crates/fn64-abi/src/si/mod.rs:1233` |
| `__osSpGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:124` |
| `__osSpSetStatus_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:32` |
| `osDpGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:136` |
| `osDpSetStatus_recomp` | **implemented** | `crates/fn64-abi/src/sp_dp.rs:50` |
| `osEPiWriteIo_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:2127` |
| `osGbpakCheckConnector_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:367` |
| `osGbpakGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:241` |
| `osGbpakInit_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:184` |
| `osGbpakPower_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:219` |
| `osGbpakReadId_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:322` |
| `osGbpakReadWrite_recomp` | **implemented** | `crates/fn64-abi/src/gbpak.rs:261` |
| `osLeoDiskInit_recomp` | **implemented** | `crates/fn64-abi/src/pi/timing.rs:2194` |
| `osPfsIsPlug_recomp` | **implemented** | `crates/fn64-abi/src/pfs.rs:185` |
| `osViFade_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:205` |
| `osViGetCurrentField_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:675` |
| `osViGetCurrentLine_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:659` |
| `osViGetCurrentMode_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:704` |
| `osViGetStatus_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:687` |
| `osViRepeatLine_recomp` | **implemented** | `crates/fn64-abi/src/vi.rs:220` |
<!-- END GENERATED NMR SURFACE -->

## How to read the result

`implemented` is deliberately narrow: the exported function exists and its
body has no `unimplemented!` branch. It may still be a justified no-op or a
target-game approximation. Examples include cache operations over fn64's flat
coherent RDRAM model, synchronous peripheral completion, and VI state that does
not yet model every hardware distinction. The universal behavioral gaps and
their acceptance gates live in `docs/UNIVERSAL-RUNTIME-PLAN.md`.

`partial` means at least one real path exists but another path still traps.
`trap` means the shim immediately refuses to fabricate behavior. `absent`
means no matching exported definition exists anywhere under
`crates/fn64-abi/src/`.

Surface parity is therefore necessary but not sufficient for feature parity.
Behavior known only from N64ModernRuntime must be established by a black-box
differential experiment, never by reading GPL implementation bodies. This repo
does not have an end-to-end reference-runtime differential; see `AGENTS.md` and
`crates/fn64-diff/src/lib.rs` before making a behavioral parity claim.

What it does have, since cleanup-plan task 5.6, is a per-shim black-box
observation harness. A GPL driver outside this repo executes a scenario script
against the reference runtime and prints the observable tuple per call;
`crates/fn64-abi/tests/blackbox/` holds those scripts and the recorded tuples
with their provenance, and `crates/fn64-abi/src/blackbox_replay.rs` replays the
same scripts through fn64's shims. Each tuple is `match`,
`deliberate-divergence` (carrying the public libultra manual citation that
justifies fn64), `not-observed`, `not-compared`, or `unexplained`; only
`unexplained` fails. Current counts: 18 match, 8 deliberate-divergence,
2 not-observed, 0 not-compared, 0 unexplained, pinned in the test itself.

`not-compared` exists so a tuple that verified nothing can never be counted as
a match: a recorded value the script does not observe, or a recording and a
script that both name nothing, are reported rather than passing silently. Three
`osCreateMesgQueue` tuples were vacuous under an earlier revision of this
harness and are now real comparisons of the mirrored `OSMesgQueue` header.

Its scope is narrow and should not be cited as more. It covers the message
queue, the interrupt-mask trio, and `osAiSetFrequency`; it drives one guest
thread, so no multi-waiter ordering is observed. `osSetTimer` and
`osPiStartDma` are recorded `not-observed` because the reference traps from a
bare context, which means fn64's timer arming and PI completion ordering remain
unverified against the reference.

## Product gates are separate

Three completion questions must remain distinct:

1. **Target-game replacement:** every shim and device path reached by the
   supported game/input corpus works, with framebuffer, audio, input, save, and
   timing evidence.
2. **NMR surface parity:** the strict 116/116 gate above passes.
3. **Universal runtime closure:** CPU, device, dynamic-code, RSP, and RDP
   behavior reaches the zero-unsupported gates in
   `docs/UNIVERSAL-RUNTIME-PLAN.md`.

A game can boot before NMR surface parity, and 116/116 surface parity can pass
before universal behavioral closure. None of those facts may be reported as
one of the others.
