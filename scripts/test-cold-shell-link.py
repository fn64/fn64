#!/usr/bin/env python3
"""Link the standalone Rust shell with synthetic inputs, exercise child-7 running-thread publication, and verify refusals."""

from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SHELL = ROOT / "crates/fn64-shell"
BASE = 0x80004000

NOP = 0x00000000
JR_RA = 0x03E00008


def addiu(rt: int, rs: int, imm16: int) -> int:
    return (0x09 << 26) | (rs << 21) | (rt << 16) | (imm16 & 0xFFFF)


def lui(rt: int, imm16: int) -> int:
    return (0x0F << 26) | (rt << 16) | (imm16 & 0xFFFF)


def lw(rt: int, offset: int, base: int) -> int:
    return (0x23 << 26) | (base << 21) | (rt << 16) | (offset & 0xFFFF)


def lhu(rt: int, offset: int, base: int) -> int:
    return (0x25 << 26) | (base << 21) | (rt << 16) | (offset & 0xFFFF)


def sw(rt: int, offset: int, base: int) -> int:
    return (0x2B << 26) | (base << 21) | (rt << 16) | (offset & 0xFFFF)


def sh(rt: int, offset: int, base: int) -> int:
    return (0x29 << 26) | (base << 21) | (rt << 16) | (offset & 0xFFFF)


def beq(rs: int, rt: int, offset: int) -> int:
    return (0x04 << 26) | (rs << 21) | (rt << 16) | (offset & 0xFFFF)


def bne(rs: int, rt: int, offset: int) -> int:
    return (0x05 << 26) | (rs << 21) | (rt << 16) | (offset & 0xFFFF)


def jal(target_vram: int) -> int:
    return (0x03 << 26) | ((target_vram >> 2) & 0x03FFFFFF)


def addu(rd: int, rs: int, rt: int) -> int:
    return (rs << 21) | (rt << 16) | (rd << 11) | 0x21


def split_hi_lo(addr: int) -> tuple[int, int]:
    lo = addr & 0xFFFF
    hi = ((addr >> 16) + (1 if lo & 0x8000 else 0)) & 0xFFFF
    return hi, lo


def create_thread_words(call_vram: int, corrupt_osid: bool = False) -> list[int]:
    # Synthetic OSThread field stores matching is_create_thread.
    words = [0] * 42
    words[0] = 0x27BDFFE8
    words[2] = 0x00809821
    words[7:9] = [0x24020001, 0x00E04825]
    words[10:26] = [
        0xAE620100, 0xAE630104, 0xAE620118, 0xAE620128,
        0xAE650014, 0xAE600000, 0xAE600008, 0xAE66011C,
        0xAE680038, 0xAE69003C, 0xAE64012C, 0xAE600018,
        0xA6620010, 0xA6600012, 0x8FA2002C, 0xAE620004,
    ]
    words[32] = 0x8FAB0028
    words[34:36] = [0xAE6A00F0, 0xAE6B00F4]
    words[38] = jal(call_vram)
    words[40] = JR_RA
    words[41] = 0
    if corrupt_osid:
        words[14] ^= 1
    return words


def create_mesg_queue_words() -> list[int]:
    return [
        0x3C028123, 0x24424560, 0xAC820000, 0xAC820004,
        0xAC800008, 0xAC80000C, 0xAC860010, JR_RA, 0xAC850014,
    ]


def start_thread_words(helper_vram: int) -> list[int]:
    return [
        addiu(29, 29, -0x18),
        sw(31, 0x14, 29),
        addu(16, 4, 0),
        sw(16, 0x10, 29),
        NOP,
        jal(helper_vram),
        NOP,
        lhu(3, 0x10, 16),
        NOP,
        addiu(2, 0, 1),
        beq(3, 2, 4),
        addiu(2, 0, 8),
        bne(3, 2, 2),
        addiu(2, 0, 2),
        sh(2, 0x10, 16),
        JR_RA,
        addiu(29, 29, 0x18),
    ]


def get_thread_pri_words(global_vram: int) -> list[int]:
    hi, lo = split_hi_lo(global_vram)
    return [
        bne(4, 0, 3),
        NOP,
        lui(4, hi),
        lw(4, lo, 4),
        JR_RA,
        lw(2, 4, 4),
    ]


def set_thread_pri_words(
    global_vram: int, helper_vram: int, detached: bool = False
) -> list[int]:
    hi, lo = split_hi_lo(global_vram)
    q_hi, q_lo = split_hi_lo(0x80000200)
    null_dest = 11 if detached else 16
    return [
        addiu(29, 29, -0x20),
        sw(31, 0x1C, 29),
        addu(16, 4, 0),
        addu(17, 5, 0),
        jal(helper_vram),
        NOP,
        bne(16, 0, 3),
        addu(18, 2, 0),
        lui(8, hi),
        lw(null_dest, lo, 8),
        lui(10, q_hi),
        lw(10, q_lo, 10),
        lw(9, 4, 16),
        beq(9, 17, 4),
        NOP,
        sw(17, 4, 16),
        NOP,
        lw(31, 0x1C, 29),
        JR_RA,
        addiu(29, 29, 0x20),
    ]


def write_boot_and_config(
    root: Path,
    rom: bytearray,
    sections: list[tuple[int, int, str]],
    initial_sp: int | None = None,
) -> None:
    (root / "image.z64").write_bytes(rom)
    gprs = [0] * 32
    if initial_sp is not None:
        gprs[29] = initial_sp
    (root / "boot.json").write_text(json.dumps({
        "schema": "fn64.boot-context.v1",
        "producer": "synthetic link test",
        "normalized_rom_sha256": hashlib.sha256(rom).hexdigest(),
        "cic": {"ipl3_sha256": hashlib.sha256(rom[64:4096]).hexdigest()},
        "region": {"destination_code": 69, "tv_standard": "ntsc"},
        "entry_pc": BASE,
        "gprs": gprs,
        "hi": 0,
        "lo": 0,
        "cp0": {"registers": [0] * 32},
    }))
    (root / "config.toml").write_text(f"""[input]
entrypoint = {BASE}
rom_file_path = "image.z64"
symbols_file_path = "symbols.toml"
""")
    (root / "symbols.toml").write_text("".join(f"""[[section]]
name = "s{i}"
rom = {0x1000 + offset}
vram = {BASE + offset}
size = {size}
functions = {funcs}
""" for i, (offset, size, funcs) in enumerate(sections)))


# Start the type-2 beam as in fn64-runtime device_b, with no active window.
VI_FIELDS = [lui(8, 0xA440), addiu(9, 0, 525), sw(9, 0x18, 8),
             addiu(9, 0, 3093), sw(9, 0x1C, 8), addiu(9, 0, 2), sw(9, 0, 8)]


def fixture(root: Path, variant: str = "control") -> None:
    words = create_thread_words(BASE + 0x100, corrupt_osid=(variant == "missing"))
    # Headless execution performs the full IPL3 DMA before entering the synthetic function.
    rom = bytearray(0x101000 if variant == "field-replay" else 0x1800)
    struct.pack_into(">III", rom, 0, 0x80371240, 0, BASE)
    rom[0x3E] = 69
    struct.pack_into(">I", rom, 0x1000, JR_RA)
    struct.pack_into(">42I", rom, 0x1100, *words)
    queue = create_mesg_queue_words()
    struct.pack_into(f">{len(queue)}I", rom, 0x1500, *queue)
    if variant == "ambiguous":
        struct.pack_into(">42I", rom, 0x1200, *words)
    if variant == "omitted":
        struct.pack_into(">I", rom, 0x1040, 0x0000000C)  # syscall without a host adapter
    entry = f'[{{name="entry", vram={BASE}, size=8}}]'
    if variant == "field-replay":
        program = [*VI_FIELDS, JR_RA, NOP]
        struct.pack_into(f">{len(program)}I", rom, 0x1000, *program)
        entry = f'[{{name="entry", vram={BASE}, size={4 * len(program)}}}]'
    if variant == "omitted":
        entry = entry[:-1] + f', {{name="trap", vram={BASE + 64}, size=4}}]'
    sections = [(0, 256, entry), (256, 1024, "[]"), (1280, 256, "[]")]
    write_boot_and_config(root, rom, sections)


CHILD_OFFSET = 0x080
CREATE_THREAD_OFFSET = 0x200
START_THREAD_OFFSET = 0x400
GET_THREAD_PRI_OFFSET = 0x600
SET_THREAD_PRI_OFFSET = 0x800
MESG_QUEUE_OFFSET = 0xC00


def child7_fixture(
    root: Path,
    get_global: int | None = 0x80000180,
    set_global: int | None = 0x80000180,
    detached_setter: bool = False,
    duplicate: str | None = None,
    idle: bool = False,
    blank: bool = False,
) -> None:
    """`idle` makes the child a priority-0 idle loop and starts VI fields."""
    child_vram = BASE + CHILD_OFFSET
    create_vram = BASE + CREATE_THREAD_OFFSET
    start_vram = BASE + START_THREAD_OFFSET
    get_pri_vram = BASE + GET_THREAD_PRI_OFFSET
    set_pri_vram = BASE + SET_THREAD_PRI_OFFSET

    child_hi, child_lo = split_hi_lo(child_vram)
    entry_words = [
        addiu(29, 29, -0x20),
        sw(31, 0x1C, 29),
        lui(8, 0x8000),
        addiu(8, 8, 0x0F00),
        sw(8, 0x10, 29),
        addiu(9, 0, 20),
        sw(9, 0x14, 29),
        lui(4, 0x8000),
        addiu(4, 4, 0x0300),
        addiu(5, 0, 7),
        lui(6, child_hi),
        addiu(6, 6, child_lo),
        jal(create_vram),
        addiu(7, 0, 0),
        lui(4, 0x8000),
        jal(start_vram),
        addiu(4, 4, 0x0300),
        lw(31, 0x1C, 29),
        JR_RA,
        addiu(29, 29, 0x20),
    ]
    if idle:
        entry_words[5:7] = [NOP, sw(0, 0x14, 29)]
        entry_words[2:2] = VI_FIELDS
    child_words = [beq(0, 0, -1), NOP] if idle else [
        addiu(29, 29, -0x18),
        sw(31, 0x14, 29),
        lui(8, 0x8000),
        lw(9, 0x0180, 8),
        sw(9, 0x0188, 8),
        lui(10, 0xA000),
        lw(11, 0x0180, 10),
        sw(11, 0x0190, 8),
        jal(get_pri_vram),
        addiu(4, 0, 0),
        lui(8, 0x8000),
        sw(2, 0x018C, 8),
        lw(31, 0x14, 29),
        JR_RA,
        addiu(29, 29, 0x18),
    ]

    if blank:
        assert idle
        # A linked self-branch yields before its delay slot. Stop VI in the
        # first turn and store type 2 on the next resume.
        child_words = [lui(8, 0xA440), sw(0, 0, 8), addiu(9, 0, 2),
                       beq(0, 0, -1), sw(9, 0, 8)]

    rom = bytearray(0x101000)
    struct.pack_into(">III", rom, 0, 0x80371240, 0, BASE)
    rom[0x3E] = 69
    struct.pack_into(f">{len(entry_words)}I", rom, 0x1000, *entry_words)
    struct.pack_into(f">{len(child_words)}I", rom, 0x1000 + CHILD_OFFSET, *child_words)

    ct = create_thread_words(create_vram)
    struct.pack_into(f">{len(ct)}I", rom, 0x1000 + CREATE_THREAD_OFFSET, *ct)
    if duplicate == "create_thread":
        struct.pack_into(f">{len(ct)}I", rom, 0x1000 + 0x900, *ct)

    st = start_thread_words(start_vram)
    struct.pack_into(f">{len(st)}I", rom, 0x1000 + START_THREAD_OFFSET, *st)

    if get_global is not None:
        gt = get_thread_pri_words(get_global)
        struct.pack_into(f">{len(gt)}I", rom, 0x1000 + GET_THREAD_PRI_OFFSET, *gt)
        if duplicate == "get_thread_pri":
            struct.pack_into(f">{len(gt)}I", rom, 0x1000 + 0x700, *gt)

    if set_global is not None:
        stp = set_thread_pri_words(set_global, set_pri_vram, detached=detached_setter)
        struct.pack_into(f">{len(stp)}I", rom, 0x1000 + SET_THREAD_PRI_OFFSET, *stp)
        if duplicate == "set_thread_pri":
            struct.pack_into(f">{len(stp)}I", rom, 0x1000 + 0xA00, *stp)

    mq = create_mesg_queue_words()
    struct.pack_into(f">{len(mq)}I", rom, 0x1000 + MESG_QUEUE_OFFSET, *mq)

    funcs = (
        f'[{{name="entry", vram={BASE}, size={len(entry_words) * 4}}}, '
        f'{{name="child", vram={child_vram}, size={len(child_words) * 4}}}]'
    )
    sections = [
        (0x000, 0x200, funcs),
        (0x200, 0xA00, "[]"),
        (0xC00, 0x400, "[]"),
    ]
    write_boot_and_config(root, rom, sections, initial_sp=0xFFFFFFFF80000E00)


class Counts:
    def __init__(self) -> None:
        self.links = 0
        self.tests = 0
        self.refusals = 0


def run(cmd, env, counts: Counts, failure: str | None = None, expect_test: bool = False):
    str_cmd = [str(part) for part in cmd]
    result = subprocess.run(
        str_cmd,
        cwd=ROOT,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if failure and result.returncode and failure in result.stdout:
        counts.refusals += 1
        print(f"refused ({counts.refusals}): {failure}", flush=True)
        return
    if failure or result.returncode:
        raise RuntimeError(
            f"{str_cmd} expected {failure or 'success'} (rc={result.returncode})\n"
            f"{result.stdout[-4000:]}"
        )
    if expect_test:
        if "1 passed; 0 failed" not in result.stdout:
            raise RuntimeError(
                f"{str_cmd} did not execute exactly 1 passing test:\n{result.stdout[-4000:]}"
            )
        counts.tests += 1


def write_dev_tempfile_stub(root: Path) -> None:
    stub = root / "dev-tempfile"
    (stub / "src").mkdir(parents=True, exist_ok=True)
    (stub / "Cargo.toml").write_text(
        '[package]\nname = "tempfile"\nversion = "3.0.0"\nedition = "2021"\n'
    )
    (stub / "src/lib.rs").write_text("""use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn tempdir() -> std::io::Result<TempDir> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..256 {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("fn64-cold-test-{pid}-{seq}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(TempDir(dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "exhausted synthetic tempdir attempts",
    ))
}
""")


_BIN_TEST_LOCK_CACHE: str | None = None


@contextmanager
def bin_test_manifest(root: Path, env: dict[str, str]):
    """Supply std-only dev-dependency `tempfile` when rs/Cargo.toml omits [dev-dependencies].

    All `cargo build --locked`, `--test lookup`, and refusal checks run against
    the verbatim `crates/fn64-shell/rs/Cargo.toml` and `Cargo.lock`. Compiling
    `--bin fn64` under `cfg(test)` also compiles sibling `../src/*.rs` unit-test
    modules that call `tempfile::tempdir()`; if `rs/Cargo.toml` does not declare
    `[dev-dependencies]`, stage the local path stub for `--bin fn64` only, resolve
    only the workspace path member offline once, run `cargo test --locked`, and
    restore the verbatim manifest and lockfile immediately afterward.
    """
    global _BIN_TEST_LOCK_CACHE
    orig_toml = (SHELL / "rs/Cargo.toml").read_text()
    orig_lock = (SHELL / "rs/Cargo.lock").read_text()
    if "[dev-dependencies]" in orig_toml:
        yield
        return
    write_dev_tempfile_stub(root)
    patched_toml = orig_toml + '\n[dev-dependencies]\ntempfile = { path = "dev-tempfile" }\n'
    (root / "Cargo.toml").write_text(patched_toml)
    if _BIN_TEST_LOCK_CACHE is None:
        (root / "Cargo.lock").write_text(orig_lock)
        res = subprocess.run(
            ["cargo", "update", "--workspace", "--offline", "--manifest-path", str(root / "Cargo.toml")],
            cwd=ROOT,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        if res.returncode != 0:
            (root / "Cargo.toml").write_text(orig_toml)
            (root / "Cargo.lock").write_text(orig_lock)
            raise RuntimeError(f"offline workspace lock update failed:\n{res.stdout}")
        _BIN_TEST_LOCK_CACHE = (root / "Cargo.lock").read_text()
    else:
        (root / "Cargo.lock").write_text(_BIN_TEST_LOCK_CACHE)
    try:
        yield
    finally:
        (root / "Cargo.toml").write_text(orig_toml)
        (root / "Cargo.lock").write_text(orig_lock)


def write_lookup_test(root: Path, expected_global: str, full_child7: bool) -> None:
    extra = ""
    if full_child7:
        extra = f"""
    let start_expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_start_thread;
    assert!(std::ptr::fn_addr_eq(game_recompiled::lookup({BASE + START_THREAD_OFFSET:#010x}), start_expected));
    if let Some(shim) = recompiled_or_host_lookup({BASE + GET_THREAD_PRI_OFFSET:#010x}) {{
        let get_expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_get_thread_pri;
        assert!(std::ptr::fn_addr_eq(shim, get_expected));
    }}
    if let Some(shim) = recompiled_or_host_lookup({BASE + SET_THREAD_PRI_OFFSET:#010x}) {{
        let set_expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_set_thread_pri;
        assert!(std::ptr::fn_addr_eq(shim, set_expected));
    }}
"""
    create_vram = BASE + (CREATE_THREAD_OFFSET if full_child7 else 0x100)
    queue_vram = BASE + (MESG_QUEUE_OFFSET if full_child7 else 0x500)
    (root / "tests/lookup.rs").write_text(f"""
include!(concat!(env!("OUT_DIR"), "/host_lookup.rs"));
#[test]
fn host_first() {{
    fn64_cpu_runtime::set_host_lookup(Some(recompiled_or_host_lookup));
    let expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_create_thread;
    assert!(std::ptr::fn_addr_eq(game_recompiled::lookup({create_vram:#010x}), expected));
    let expected_q: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_create_mesg_queue;
    assert!(std::ptr::fn_addr_eq(game_recompiled::lookup({queue_vram:#010x}), expected_q));
    assert!(recompiled_or_host_lookup({create_vram + 4:#010x}).is_none());
    #[cfg(fn64_cold_host_lookup)]
    assert_eq!(GUEST_RUNNING_THREAD_GLOBAL.map(VerifiedRunningThreadGlobal::vram), {expected_global});
    let _ = game_recompiled::lookup(game_recompiled::RECOMPILED_SECTION_GEOMETRY[0].1);
{extra}}}
""")


def check(root: Path) -> None:
    counts = Counts()
    # A sibling manifest keeps Cargo paths intact and never replaces a user's symlink.
    for name in ("Cargo.toml", "Cargo.lock", "build.rs", "cold.rs"):
        shutil.copyfile(SHELL / "rs" / name, root / name)
    (root / "tests").mkdir()
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("FN64_", "RECOMP_", "OOT_")) and k != "RECOMPILED_DIR"
    }
    env["CARGO_TARGET_DIR"] = str(ROOT / "target/cold-shell-test")
    emit = root / "recompiled"
    rom = root / "image.z64"
    driver = [
        "cargo", "run", "-q", "--locked", "-p", "fn64-cpu-runtime-codegen",
        "--bin", "recompile_rom", "--", "--config", root / "config.toml",
        "--rom", rom, "--out", emit,
    ]
    args = ["--locked", "--manifest-path", root / "Cargo.toml"]
    assisted = ["cargo", "build", *args]
    cold = [*assisted, "--features", "cold-host-lookup"]
    cold_clippy = [
        "cargo", "clippy", *args, "--features", "cold-host-lookup", "--all-targets",
        "--", "-D", "warnings", "-A", "clippy::all",
    ]
    assisted_clippy = [
        "cargo", "clippy", *args, "--all-targets",
        "--", "-D", "warnings", "-A", "clippy::all",
    ]
    cold_lookup_test = ["cargo", "test", *args, "--features", "cold-host-lookup", "--test", "lookup"]
    cold_published_test = [
        "cargo", "test", *args, "--features", "cold-host-lookup", "--bin", "fn64",
        "--", "--ignored", "--exact",
        "cold_running_thread_tests::cold_boot_rs_session_publishes_running_thread_before_first_child_resume",
    ]
    cold_sentinel_test = [
        "cargo", "test", *args, "--features", "cold-host-lookup", "--bin", "fn64",
        "--", "--ignored", "--exact",
        "cold_running_thread_tests::boot_rs_session_without_verified_running_thread_global_preserves_sentinel",
    ]
    assisted_sentinel_test = [
        "cargo", "test", *args, "--bin", "fn64",
        "--", "--ignored", "--exact",
        "cold_running_thread_tests::boot_rs_session_without_verified_running_thread_global_preserves_sentinel",
    ]
    link = dict(env, FN64_RECOMP="rs", ROM=str(rom), FN64_BOOT_CONTEXT=str(root / "boot.json"))

    # 1. Link-only control (missing priority pair -> GUEST_RUNNING_THREAD_GLOBAL == None) and legacy refusals.
    fixture(root)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts)
    counts.links += 1
    write_lookup_test(root, "None", full_child7=False)
    run(cold_lookup_test, link, counts, expect_test=True)
    print(
        "linked synthetic link-only shell (GUEST_RUNNING_THREAD_GLOBAL=None) and resolved osCreateThread and osCreateMesgQueue",
        flush=True,
    )
    with (emit / "src/part_000.rs").open("a") as f:
        f.write("// hand edit\n")
    run(cold, link, counts, failure="hand-edited patches")
    run([*driver, "--cold-shell"], env, counts)
    run(cold, dict(link, FN64_ROM_TRANSFORM="ineligible"), counts, failure="required transform")
    run(cold, dict(link, RECOMP_RS_HOST_LOOKUP="unused"), counts, failure="assisted input")
    run(
        cold,
        {k: v for k, v in link.items() if k != "FN64_BOOT_CONTEXT"},
        counts,
        failure="missing boot data",
    )
    run(assisted, link, counts, failure="missing title-specific table")
    table = root / "assisted.rs"
    table.write_text("""//! Synthetic assisted table
pub fn exact_host_lookup(_: u32) -> Option<fn64_cpu_runtime::RecompFunc> { None }
pub use exact_host_lookup as recompiled_or_host_lookup;
""")
    run(assisted, dict(link, RECOMP_RS_HOST_LOOKUP=str(table)), counts)
    counts.links += 1
    print("linked minimal assisted control", flush=True)
    fixture(root, "missing")
    run(cold, link, counts, failure="wrong-image evidence")
    for variant in ("missing", "ambiguous"):
        fixture(root, variant)
        run([*driver, "--cold-shell"], env, counts)
        run(cold, link, counts, failure=f"{variant} osCreateThread evidence")
    fixture(root, "omitted")
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts, failure="missing host evidence for omitted function")
    fixture(root)
    run(driver, env, counts)
    run(cold, link, counts, failure="missing cold image evidence")
    with (root / "config.toml").open("a") as f:
        f.write('[patches]\nstubs = ["entry"]\n')
    run([*driver, "--cold-shell"], env, counts, failure="hand-edited patches")

    # 2. Child-7 synthetic cold fixture: KSEG0 running-thread global (0x8000_0180).
    child7_fixture(root, get_global=0x80000180, set_global=0x80000180)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts)
    write_lookup_test(root, "Some(0x8000_0180)", full_child7=True)
    run(cold_lookup_test, link, counts, expect_test=True)
    with bin_test_manifest(root, env):
        run(cold_clippy, link, counts)
        run(cold_published_test, link, counts, expect_test=True)
    counts.links += 1
    print("verified cold KSEG0 running-thread global (0x8000_0180) published before child 7 first resume", flush=True)

    # 3. Assisted control on the exact same child-7 ROM/crate leaves guest_running_thread_global == None.
    assisted_child7 = root / "assisted_child7.rs"
    assisted_child7.write_text(f"""//! Synthetic assisted table for child-7 control
pub fn exact_host_lookup(vram: u32) -> Option<fn64_cpu_runtime::RecompFunc> {{
    match vram {{
        {BASE + CREATE_THREAD_OFFSET:#010x} => Some(fn64_abi::recompiled::os_create_thread),
        {BASE + START_THREAD_OFFSET:#010x} => Some(fn64_abi::recompiled::os_start_thread),
        {BASE + GET_THREAD_PRI_OFFSET:#010x} => Some(fn64_abi::recompiled::os_get_thread_pri),
        {BASE + SET_THREAD_PRI_OFFSET:#010x} => Some(fn64_abi::recompiled::os_set_thread_pri),
        {BASE + MESG_QUEUE_OFFSET:#010x} => Some(fn64_abi::recompiled::os_create_mesg_queue),
        _ => None,
    }}
}}
pub use exact_host_lookup as recompiled_or_host_lookup;
""")
    assisted_child7_env = dict(link, RECOMP_RS_HOST_LOOKUP=str(assisted_child7))
    run(assisted, assisted_child7_env, counts)
    with bin_test_manifest(root, env):
        run(assisted_clippy, assisted_child7_env, counts)
        run(assisted_sentinel_test, assisted_child7_env, counts, expect_test=True)
    counts.links += 1
    print("verified assisted child-7 control leaves running-thread global uninstalled (sentinel 0x1bad_cafe)", flush=True)

    # 4. Wrong-image evidence when ROM global immediate mutates after --cold-shell emit.
    child7_fixture(root, get_global=0x80000184, set_global=0x80000184)
    run(cold, link, counts, failure="wrong-image evidence")

    # 5. Child-7 synthetic cold fixture: KSEG1 direct alias running-thread global (0xa000_0180).
    child7_fixture(root, get_global=0xA0000180, set_global=0xA0000180)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts)
    write_lookup_test(root, "Some(0xa000_0180)", full_child7=True)
    run(cold_lookup_test, link, counts, expect_test=True)
    with bin_test_manifest(root, env):
        run(cold_clippy, link, counts)
        run(cold_published_test, link, counts, expect_test=True)
    counts.links += 1
    print("verified cold KSEG1 running-thread global (0xa000_0180) published before child 7 first resume", flush=True)

    # 6. One-sided missing evidence: osGetThreadPri present without osSetThreadPri -> None + sentinel preserved.
    child7_fixture(root, get_global=0x80000180, set_global=None)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts)
    write_lookup_test(root, "None", full_child7=True)
    run(cold_lookup_test, link, counts, expect_test=True)
    with bin_test_manifest(root, env):
        run(cold_clippy, link, counts)
        run(cold_sentinel_test, link, counts, expect_test=True)
    counts.links += 1
    print("verified one-sided osGetThreadPri-only cold build emits None and preserves sentinel 0x1bad_cafe", flush=True)

    # 7. One-sided missing evidence: osSetThreadPri present without osGetThreadPri -> None.
    child7_fixture(root, get_global=None, set_global=0x80000180)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts)
    write_lookup_test(root, "None", full_child7=True)
    run(cold_lookup_test, link, counts, expect_test=True)
    counts.links += 1
    print("verified one-sided osSetThreadPri-only cold build emits None", flush=True)

    # 8. Conflicting evidence (different offset and KSEG0-vs-KSEG1 mismatch).
    for get_vram, set_vram, expected_msg in (
        (
            0x80000180,
            0x80000184,
            "conflicting running-thread globals: osGetThreadPri=0x80000180, osSetThreadPri=0x80000184",
        ),
        (
            0x80000180,
            0xA0000180,
            "conflicting running-thread globals: osGetThreadPri=0x80000180, osSetThreadPri=0xa0000180",
        ),
    ):
        child7_fixture(root, get_global=get_vram, set_global=set_vram)
        run([*driver, "--cold-shell"], env, counts)
        run(cold, link, counts, failure=expected_msg)

    # 9. Unprovable setter (ProbeFailed: detached null-path load).
    child7_fixture(root, get_global=0x80000180, set_global=0x80000180, detached_setter=True)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts, failure="running-thread global proof failed for OsSetThreadPri")

    # 10. Unaligned running-thread global.
    child7_fixture(root, get_global=0x80000182, set_global=0x80000182)
    run([*driver, "--cold-shell"], env, counts)
    run(cold, link, counts, failure="unaligned running-thread global 0x80000182")

    # 11. Out-of-range running-thread globals (KSEG0 past 8 MiB, KUSEG, KSEG2, KSEG1 past 8 MiB).
    for bad_vram in (0x80800000, 0x00000180, 0xC0000180, 0xA0800000):
        child7_fixture(root, get_global=bad_vram, set_global=bad_vram)
        run([*driver, "--cold-shell"], env, counts)
        run(cold, link, counts, failure=f"out-of-range running-thread global {bad_vram:#010x}")

    # 12. Duplicate evidence on child-7 fixture (osCreateThread, osGetThreadPri, osSetThreadPri).
    for dup, expected_msg in (
        ("create_thread", "ambiguous osCreateThread evidence"),
        ("get_thread_pri", "ambiguous OsGetThreadPri evidence for running-thread global"),
        ("set_thread_pri", "ambiguous OsSetThreadPri evidence for running-thread global"),
    ):
        child7_fixture(root, get_global=0x80000180, set_global=0x80000180, duplicate=dup)
        run([*driver, "--cold-shell"], env, counts)
        run(cold, link, counts, failure=expected_msg)

    print(
        f"cold-shell summary: {counts.links} clean links, {counts.tests} test runs passed, {counts.refusals} refusals verified",
        flush=True,
    )


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=SHELL, prefix=".cold-link-") as directory:
        check(Path(directory))
