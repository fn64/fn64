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
from collections.abc import Iterable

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


# Absolute paths inside a message (a panic header, an error naming a file).
# A Rust source location (a space-free path ending in .rs, then :<line>[:<col>]
# and a delimiter: whitespace, end, or `,` `)` `]`) is kept repo-relative, or as its file name outside the repo
# (generated code), so the text after it still tells failures apart. Any other
# absolute path may be a ROM file, whose name can hold spaces, quotes, colons,
# brackets and even ".rs" or an OS error phrase: it is scrubbed through to an
# OS error that ends the line, else to the end of the line.
_SOURCE_PATH = re.compile(r"(?<![\w.~-])/(?:[\w.@+-]+/)*[\w.@+-]+\.rs(?=:\d+(?::\d+)?(?::?(?:\s|$)|[,)\]]))")
_ABS_START = re.compile(r"(?<![\w.~-])/(?=[^\s/])")
_OS_ERROR_TAIL = re.compile(r"(?:(?::\s*|\s+-\s+)(?:no such file or directory|permission denied|is a directory|not a directory|"
                            r"file exists|operation not permitted|invalid argument)(?:\s*\(os error \d+\))?|\s*\(os error \d+\))\s*$",
                            re.I)


def scrub_paths(text: str) -> str:
    """Absolute paths in a message become a repo-relative source path, a
    source file name, or `<path>`, so a signature carries no host path, user
    name, worktree or ROM file name and reads the same from every checkout."""
    def source(m: re.Match) -> str:
        rel = _LOCATION_ROOTS.match(m.group(0))
        return next(g for g in rel.groups() if g) if rel else m.group(0).rsplit("/", 1)[-1]
    text = _SOURCE_PATH.sub(source, text)
    m = _ABS_START.search(text)
    if m is None:
        return text
    tail = _OS_ERROR_TAIL.search(text, m.start())
    return text[:m.start()] + "<path>" + (tail.group(0) if tail else "")


def _normalize_message(message: str) -> str:
    message = re.sub(r"\b[0-9a-f]{32,}\b", "H", message)
    message = re.sub(r"0x[0-9a-fA-F]+", "0xN", message)
    return re.sub(r"\d+", "N", message)


def panic_site(location: str, *, crate_relative: bool = False) -> str:
    """File and line, without column: `crates/x/y.rs:10`."""
    return re.sub(r"(:\d+):\d+$", r"\1", normalize_location(location or "", crate_relative=crate_relative))


# fn64-abi's CpuFaultKind::UnsupportedInstruction: a guest word the recompiled CPU cannot run. Its word and PC tell
# one missing instruction from another, so they stay in the signature instead of collapsing to N.
_UNSUPPORTED = re.compile(r"pc: GuestPc\((\d+)\) \}, kind: UnsupportedInstruction \{ word: (\d+) \}")
_MAJOR_OPCODE = {0x01: "REGIMM", 0x10: "COP0", 0x11: "COP1", 0x12: "COP2", 0x13: "COP3", 0x1C: "SPECIAL2", 0x1F: "SPECIAL3"}


def unsupported_instruction_signature(message: str) -> str | None:
    """`cpu:unsupported-instruction COP2 word=0x4b1e7273 pc=0x80096f60`, or None for any other message."""
    if not (m := _UNSUPPORTED.search(message or "")):
        return None
    pc, word = int(m.group(1)), int(m.group(2))
    op = _MAJOR_OPCODE.get(word >> 26, f"op=0x{word >> 26:02x}")
    return f"cpu:unsupported-instruction {op} word=0x{word:08x} pc=0x{pc & 0xFFFFFFFF:08x}"


def panic_signature(location: str, message: str, *, crate_relative: bool = False) -> str:
    """The reel's crash signature: site without column, first message line with
    hashes and numbers collapsed, cut at 160 characters. Ledger rows
    (`crate_relative`) also scrub absolute paths from the message; the reel's
    issue keys stay byte for byte. An unsupported guest instruction is
    `cpu:unsupported-instruction ...` with its word and PC."""
    if cpu := unsupported_instruction_signature(message):
        return cpu
    first = message.splitlines()[0] if message else ""
    if crate_relative:
        first = scrub_paths(first)
    return f"{panic_site(location, crate_relative=crate_relative)} | {_normalize_message(first)[:160]}"


# fn64-render-wgpu's raw-DPC command errors print the command's stream
# position, then why the command was refused (`{location}: {detail}`, e.g.
# `state-invalid command: <reason>`). The position is per-ROM (content hashes,
# offsets); the detail is what tells failures at one panic site apart.
_RAW_DPC_LOCATION = re.compile(r"workload [0-9a-fA-F]+ stream [0-9a-fA-F]+ \(index \d+\) chunk \d+ source byte offset "
                               r"0x[0-9a-fA-F]+ stream byte offset 0x[0-9a-fA-F]+ wire opcode 0x[0-9a-fA-F]+: ")
# The same position after _normalize_message, as a signature carries it.
_SIGNED_LOCATION = re.compile(r"workload (?:H|[0-9a-fA-F]+) stream")
REASON_UNKNOWN = "(reason unknown)"


def raw_dpc_detail(text: str) -> str | None:
    """The detail after a raw-DPC command location in `text`, to the end of its line."""
    m = _RAW_DPC_LOCATION.search(text or "")
    if m is None:
        return None
    detail = text[m.end():].splitlines()[0].strip() if text[m.end():].strip() else ""
    return detail or None


def command_signature(signature: str, texts: Iterable[str], detail: str | None = None) -> str:
    """A panic signature whose message names a raw-DPC command location keeps
    the refusal detail instead of the location: from `detail` (a probe field
    carrying it), else from the first of `texts` that holds the full message.
    When every text was cut before the detail, the signature says
    REASON_UNKNOWN, so a truncated row never groups under one reason. Any
    other signature is returned unchanged."""
    if not signature or " | " not in signature:
        return signature
    site, message = signature.split(" | ", 1)
    m = _SIGNED_LOCATION.search(message)
    if m is None:
        return signature
    head = message[:m.start()].rstrip()
    if detail is None:
        detail = next((d for d in map(raw_dpc_detail, texts) if d), None)
    return f"{site} | {head} {_normalize_message(scrub_paths(detail))[:160].rstrip() if detail else REASON_UNKNOWN}"


# fn64-render-wgpu's combiner admission refusals name the refused selector at
# the end of a long message (`... ONE/ZERO color inputs (...); slot D selects
# Shade`, crates/fn64-render-wgpu/src/targets/fragment/errors.rs). Probes cut
# panic text before it, and the 160-character signature cut would drop it too.
_COMBINER = "combiner admission evaluates only "
_COMBINER_SELECTOR = re.compile(re.escape(_COMBINER) + r".*?\b(color|alpha) inputs\b.*?; slot ([ABCD]) selects (\w+)")
SELECTOR = re.compile(r"(color|alpha) slot [ABCD] selects \w+")


def combiner_selector(text: str) -> str | None:
    """`color slot D selects Shade` from a full combiner admission refusal in `text`."""
    m = _COMBINER_SELECTOR.search(text or "")
    return f"{m.group(1)} slot {m.group(2)} selects {m.group(3)}" if m else None


def selector_signature(signature: str, texts: Iterable[str], selector: str | None = None) -> str:
    """A combiner admission refusal's signature with the refused selector after
    its cut message: `<signature> [color slot D selects Shade]`. The selector
    comes from `selector` (a probe field carrying it), else from the first of
    `texts` that holds the full message. A row cut before the selector keeps
    the signature it had, which still links to the filed issue. Any other
    signature is returned unchanged."""
    message = signature.split(" | ", 1)[1] if signature and " | " in signature else ""
    if _COMBINER not in message or without_selector(message) != message:
        return signature
    if selector is None:
        selector = next((s for s in map(combiner_selector, texts) if s), None)
    return f"{signature} [{selector}]" if selector else signature


def without_selector(message: str) -> str:
    """A signature message without a selector_signature suffix."""
    m = re.search(r" \[" + SELECTOR.pattern + r"\]$", message)
    return message[:m.start()] if m else message


def line_free(signature: str) -> str:
    """The reel's issue key for a ledger panic signature: since f99d143d the
    reel keys a crash by panic file and message, without the line."""
    return re.sub(r"^(.*?):\d+ \| ", r"\1 | ", signature)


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


# Until pm 9d3c654a, build-slot exited 128 for a child killed by any signal and named none.
UNKNOWN_SIGNAL_RC = 128
SIGNAL_NAME = re.compile(r"SIG[A-Z0-9]+")
# The run-pool wrapper (build-slot, pm 9d3c654a and later) exits 128+signo for a child killed by a
# signal and names it on stderr.
BUILD_SLOT_SIGNAL_RE = re.compile(r"build-slot: child killed by signal:(SIG[A-Z0-9]+) \(exit (\d+)\)")


def build_slot_signal(texts, rc: int | None = None) -> str | None:
    """The signal name from a `build-slot: child killed by signal:<NAME> (exit N)` line.
    When `rc` is given, only a line whose exit N equals `rc` matches (and non-positive rc never matches)."""
    if rc is not None and rc <= 0:
        return None
    seq = (texts,) if isinstance(texts, str) else texts
    for text in seq:
        if not isinstance(text, str):
            continue
        for m in BUILD_SLOT_SIGNAL_RE.finditer(text):
            if rc is None or int(m.group(2)) == rc:
                return m.group(1)
    return None


def signal_signature(rc: int, name: str | None = None, panicked: bool = False) -> str:
    """Process killed by a signal (negative rc, or the signal build-slot named) or exiting nonzero
    without a panic site. A row that recorded a panic without its site (`panicked`) exited 128 by its
    own hook, not by a signal."""
    if name is not None:
        return f"signal:{name}"
    if rc == UNKNOWN_SIGNAL_RC and not panicked:
        return "signal:unknown"
    if rc < 0:
        try:
            return f"signal:{_signal.Signals(-rc).name}"
        except ValueError:
            return f"signal:{-rc}"
    return f"exit:{rc}"


def exit_crash_signature(loc: str, texts) -> str | None:
    """A crash record whose location is `exit:<rc>` (no panic site) signs as a signal or exit."""
    if not loc.startswith("exit:"):
        return None
    rc_str = loc.split(":", 1)[1]
    if re.fullmatch(r"-?\d+", rc_str):
        rc = int(rc_str)
        return signal_signature(rc, build_slot_signal(texts, rc=rc))
    return f"exit:{rc_str}"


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
