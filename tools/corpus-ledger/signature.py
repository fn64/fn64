"""Failure signatures shared by the corpus ledger and the corpus reel.

A signature names why a ROM stopped where it did, in a form that groups ROMs
failing the same way and never carries a host path, ROM hash or title:

    <site> | <message>        panic (the reel's GitHub-issue key; unchanged)
    signal:<NAME>             killed by a signal with no panic record
    refuse:<reason>           Stage A gate refusal
    boot-capture:<reason>     boot capture failed before the gate
    discover:<reason>         discover failed
    stall:<class>[ waits:<q>] ran without crashing but stopped short of rendering
    timeout:<cap>             a CPU or wall cap ended the run
    stage-d:<blocker>         Stage D verdict blocker with no crash record
"""
from __future__ import annotations

import re
import signal as _signal

_LOCATION_ROOTS = re.compile(
    r"^.*?(?:^|/)((?:crates|tools|vendor|examples)/.*)$|^.*?/\.cargo/registry/src/[^/]+/(.*)$|^.*?/rustc/[0-9a-f]+/(.*)$"
)
# Sweep probes print locations relative to crates/ ("fn64-abi/src/x.rs:1:2").
_CRATE_RELATIVE = re.compile(r"^(fn64-[\w-]+/(?:src|tests|benches)/.*)$")


def normalize_location(location: str, *, crate_relative: bool = False) -> str:
    """Repo-relative panic location; never leaves a host path in a record.
    The default is the reel's issue-key behavior, byte for byte: a filed
    issue's key must not move. `crate_relative` (ledger rows only) reads a
    sweep's crates/-relative location as `crates/...` instead of its basename."""
    loc = (location or "").replace("\\", "/")
    m = _LOCATION_ROOTS.match(loc)
    if m:
        return next(g for g in m.groups() if g)
    if crate_relative:
        m = _CRATE_RELATIVE.match(loc)
        if m:
            return f"crates/{m.group(1)}"
    return loc.rsplit("/", 1)[-1] if "/" in loc else loc


# An absolute path inside a message: a panic header ("panicked at /home/...")
# or an error naming a file. ROM file names hold spaces, brackets and commas,
# so a path runs to a ":<space or digit>", a quote or the end of the line,
# erring toward scrubbing too much. "a/b" and "3/4" are not absolute.
_ABS_PATH = re.compile(r"""(?<![\w.~-])/[^\s/:'"][^:'"\n]*?(?=:\s|:\d|:$|['"]|$)""")


def scrub_paths(text: str) -> str:
    """Absolute paths in a message become repo-relative (crates/..., as in a
    location) or `<path>`, so a signature carries no host path, user name or
    worktree and reads the same from every checkout."""
    def repo_relative(m: re.Match) -> str:
        rel = _LOCATION_ROOTS.match(m.group(0))
        return next(g for g in rel.groups() if g) if rel else "<path>"
    return _ABS_PATH.sub(repo_relative, text)


def _normalize_message(message: str) -> str:
    message = re.sub(r"\b[0-9a-f]{32,}\b", "H", message)
    message = re.sub(r"0x[0-9a-fA-F]+", "0xN", message)
    return re.sub(r"\d+", "N", message)


def panic_site(location: str, *, crate_relative: bool = False) -> str:
    """File and line, without column: `crates/x/y.rs:10`."""
    return re.sub(r"(:\d+):\d+$", r"\1", normalize_location(location or "", crate_relative=crate_relative))


def panic_signature(location: str, message: str, *, crate_relative: bool = False) -> str:
    """The reel's crash signature: site without column, first message line with
    hashes and numbers collapsed, cut at 160 characters. Ledger rows
    (`crate_relative`) also scrub absolute paths from the message; the reel's
    issue keys stay byte for byte."""
    first = message.splitlines()[0] if message else ""
    if crate_relative:
        first = scrub_paths(first)
    return f"{panic_site(location, crate_relative=crate_relative)} | {_normalize_message(first)[:160]}"


def _reason(text: str, limit: int = 120) -> str:
    first = (text or "").strip().splitlines()[0] if (text or "").strip() else ""
    first = scrub_paths(first)
    first = re.sub(r"\b[0-9A-Fa-f]{12,}\b", "H", first)
    return _normalize_message(first)[:limit].strip()


def refusal_signature(reason: str) -> str:
    reason = re.sub(r"^gate_rom_recompile: FAILED: ", "", (reason or "").strip())
    return f"refuse:{_reason(reason) or 'unknown'}"


def boot_capture_signature(err: str) -> str:
    err = re.sub(r"^boot-capture: ", "", (err or "").strip())
    err = re.sub(r"\s*\(bank:[^)]*\)", "", err)
    return f"boot-capture:{_reason(err, 100) or 'unknown'}"


def discover_signature(err: str) -> str:
    return f"discover:{_reason(err) or 'unknown'}"


def signal_signature(rc: int) -> str:
    """Process killed by a signal (negative rc) or exiting nonzero without a panic record."""
    if rc < 0:
        try:
            return f"signal:{_signal.Signals(-rc).name}"
        except ValueError:
            return f"signal:{-rc}"
    return f"exit:{rc}"


# The lane-2C census vocabulary for a run that stays uniform with rc 0.
def stall_class(vi_irqs: int, gfx_tasks: int, audio_tasks: int, pi_dma: int | None, rcp_started: int | None) -> str:
    if vi_irqs == 0:
        if pi_dma is None:
            return "stall:no-vi"
        return "stall:no-vi/no-pi" if pi_dma == 0 else "stall:no-vi/pi"
    if gfx_tasks > 0:
        return "stall:gfx-uniform"
    if (rcp_started or 0) > 0 or audio_tasks > 0:
        return "stall:audio-no-gfx"
    if pi_dma is None:
        return "stall:vi-no-rsp-task"
    return "stall:no-pi" if pi_dma == 0 else "stall:pi-no-rsp-task"


def spin_signature(pc: str) -> str:
    return f"stall:spin@{pc.lower()}"


def timeout_signature(cap: str) -> str:
    return f"timeout:{cap}"


def signature_class(sig: str | None) -> str | None:
    if not sig:
        return None
    for prefix in ("signal:", "exit:", "refuse:", "boot-capture:", "discover:", "stall:", "timeout:", "stage-d:"):
        if sig.startswith(prefix):
            return prefix[:-1]
    return "panic"
