#!/usr/bin/env python3
"""Link the standalone Rust shell with synthetic inputs and exercise its refusals."""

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


def fixture(root, variant="control"):
    # Synthetic OSThread field stores from host_bindings/tests.rs.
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
    words[39] = 0x0C000000 | (((BASE + 0x1100) >> 2) & 0x03FFFFFF)
    words[41] = 0x03E00008
    if variant == "missing":
        words[14] ^= 1  # Misplaced OSId.
    rom = bytearray(0x1800)
    struct.pack_into(">III", rom, 0, 0x80371240, 0, BASE)
    rom[0x3E] = 69
    struct.pack_into(">I", rom, 0x1000, 0x03E00008)
    struct.pack_into(">42I", rom, 0x1100, *words)
    struct.pack_into(">9I", rom, 0x1500, 0x3C028123, 0x24424560, 0xAC820000,
                     0xAC820004, 0xAC800008, 0xAC80000C, 0xAC860010, 0x03E00008, 0xAC850014)
    if variant == "ambiguous":
        struct.pack_into(">42I", rom, 0x1200, *words)
    if variant == "omitted":
        struct.pack_into(">I", rom, 0x1040, 0x0000000C)  # syscall without a host adapter
    (root / "image.z64").write_bytes(rom)
    (root / "boot.json").write_text(json.dumps({
        "schema": "fn64.boot-context.v1", "producer": "synthetic link test",
        "normalized_rom_sha256": hashlib.sha256(rom).hexdigest(),
        "cic": {"ipl3_sha256": hashlib.sha256(rom[64:4096]).hexdigest()},
        "region": {"destination_code": 69, "tv_standard": "ntsc"},
        "entry_pc": BASE, "gprs": [0] * 32, "hi": 0, "lo": 0,
        "cp0": {"registers": [0] * 32},
    }))
    (root / "config.toml").write_text(f"""[input]
entrypoint = {BASE}
rom_file_path = "image.z64"
symbols_file_path = "symbols.toml"
""")
    entry = f'[{{name="entry", vram={BASE}, size=8}}]'
    if variant == "omitted":
        entry = entry[:-1] + f', {{name="trap", vram={BASE + 64}, size=4}}]'
    sections = [(0, 256, entry), (256, 1024, "[]"), (1280, 256, "[]")]
    (root / "symbols.toml").write_text("".join(f"""[[section]]
name = "s{i}"
rom = {0x1000 + offset}
vram = {BASE + offset}
size = {size}
functions = {funcs}
""" for i, (offset, size, funcs) in enumerate(sections)))


def run(cmd, env, failure=None):
    result = subprocess.run(cmd, cwd=ROOT, env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if failure and result.returncode and failure in result.stdout:
        print("refused", failure, flush=True)
    elif failure or result.returncode:
        raise RuntimeError(f"{cmd} expected {failure or 'success'}\n{result.stdout[-3000:]}")


def check(root):
    # A sibling manifest keeps Cargo paths intact and never replaces a user's symlink.
    for name in ("Cargo.toml", "Cargo.lock", "build.rs", "cold.rs"):
        shutil.copyfile(SHELL / "rs" / name, root / name)
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("FN64_", "RECOMP_", "OOT_")) and k != "RECOMPILED_DIR"}
    env["CARGO_TARGET_DIR"] = str(ROOT / "target/cold-shell-test")
    emit = root / "recompiled"
    rom = root / "image.z64"
    driver = ["cargo", "run", "-q", "--locked", "-p", "fn64-cpu-runtime-codegen",
              "--bin", "recompile_rom", "--", "--config", root / "config.toml",
              "--rom", rom, "--out", emit]
    args = ["--locked", "--manifest-path", root / "Cargo.toml"]
    assisted = ["cargo", "build", *args]
    cold = [*assisted, "--features", "cold-host-lookup"]
    link = dict(env, FN64_RECOMP="rs", ROM=str(rom), FN64_BOOT_CONTEXT=str(root / "boot.json"))

    fixture(root)
    run([*driver, "--cold-shell"], env)
    run(cold, link)
    (root / "tests").mkdir()
    (root / "tests/lookup.rs").write_text("""
include!(concat!(env!("OUT_DIR"), "/host_lookup.rs"));
#[test]
fn host_first() {
    let pc = game_recompiled::RECOMPILED_SECTION_GEOMETRY[1].1;
    fn64_cpu_runtime::set_host_lookup(Some(recompiled_or_host_lookup));
    let expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_create_thread;
    assert!(std::ptr::fn_addr_eq(game_recompiled::lookup(pc), expected));
    let queue = game_recompiled::RECOMPILED_SECTION_GEOMETRY[2].1;
    let expected: fn64_cpu_runtime::RecompFunc = fn64_abi::recompiled::os_create_mesg_queue;
    assert!(std::ptr::fn_addr_eq(game_recompiled::lookup(queue), expected));
    assert!(recompiled_or_host_lookup(pc + 4).is_none());
    let _ = game_recompiled::lookup(game_recompiled::RECOMPILED_SECTION_GEOMETRY[0].1);
}
""")
    run(["cargo", "test", *args, "--features", "cold-host-lookup", "--test", "lookup"], link)
    print("linked synthetic shell and resolved osCreateThread and osCreateMesgQueue", flush=True)
    with (emit / "src/part_000.rs").open("a") as f:
        f.write("// hand edit\n")
    run(cold, link, "hand-edited patches")
    run([*driver, "--cold-shell"], env)
    run(cold, dict(link, FN64_ROM_TRANSFORM="ineligible"), "required transform")
    run(cold, dict(link, RECOMP_RS_HOST_LOOKUP="unused"), "assisted input")
    run(cold, {k: v for k, v in link.items() if k != "FN64_BOOT_CONTEXT"}, "missing boot data")
    run(assisted, link, "missing title-specific table")
    table = root / "assisted.rs"
    table.write_text("""//! Synthetic assisted table
pub fn exact_host_lookup(_: u32) -> Option<fn64_cpu_runtime::RecompFunc> { None }
pub use exact_host_lookup as recompiled_or_host_lookup;
""")
    run(assisted, dict(link, RECOMP_RS_HOST_LOOKUP=str(table)))
    print("linked separate assisted control", flush=True)
    fixture(root, "missing")
    run(cold, link, "wrong-image evidence")
    for variant in ("missing", "ambiguous"):
        fixture(root, variant)
        run([*driver, "--cold-shell"], env)
        run(cold, link, f"{variant} osCreateThread evidence")
    fixture(root, "omitted")
    run([*driver, "--cold-shell"], env)
    run(cold, link, "missing host evidence for omitted function")
    fixture(root)
    run(driver, env)
    run(cold, link, "missing cold image evidence")
    with (root / "config.toml").open("a") as f:
        f.write('[patches]\nstubs = ["entry"]\n')
    run([*driver, "--cold-shell"], env, "hand-edited patches")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=SHELL, prefix=".cold-link-") as directory:
        check(Path(directory))
