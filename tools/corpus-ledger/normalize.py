"""Turn lane outputs (sweep/census/gate/boot-capture/discover JSONL, reel and
Stage D directories) into ledger Results. Stage fields are filled only where
the run kind measures them; everything a lane wrote is kept in `raw`."""
from __future__ import annotations

import hashlib
import json
import os
import re
from collections.abc import Callable, Iterable, Iterator
from fnmatch import fnmatchcase
from pathlib import Path, PurePosixPath

import signature as sig
import store
from store import Result

RUNTIME_KINDS = {"sweep-60f", "sweep-180f", "census-600f", "census-1800f", "aot-60f", "aot-600f", "reel", "diag"}
HEX64 = re.compile(r"[0-9a-f]{64}")
# libultra OS_EVENT_* numbering (public libultra headers), used to name what a blocked queue waits for.
OS_EVENTS = {0: "SW1", 1: "SW2", 2: "CART", 3: "COUNTER", 4: "SP", 5: "SI", 6: "AI", 7: "VI", 8: "PI", 9: "DP",
             10: "CPU_BREAK", 11: "SP_BREAK", 12: "FAULT", 13: "THREADSTATUS", 14: "PRENMI"}
RAW_DROP = ("census", "heartbeats", "summary", "closure", "report", "bank_info", "top_hot")


_CHANGED = "{path} changed while it was read; record it again once the lane has finished writing"


def _stamp_of(st: os.stat_result) -> tuple[int, int, int, int, int]:
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns


def _stamp(path: Path) -> tuple[int, int, int, int, int]:
    return _stamp_of(path.stat())


def _read_stamped(path: Path, stamp: tuple, source: Path) -> bytes:
    fd = os.open(path, os.O_RDONLY)
    try:
        if _stamp_of(os.fstat(fd)) != stamp:
            raise SourceError(_CHANGED.format(path=source))
        with os.fdopen(os.dup(fd), "rb") as handle:
            data = handle.read()
        if _stamp_of(os.fstat(fd)) != stamp:
            raise SourceError(_CHANGED.format(path=source))
        return data
    finally:
        os.close(fd)


class SourceError(Exception):
    """A lane output the ledger refuses to guess about."""


class Snapshot:
    """Every byte a source contributes, read once, so the digest that names the
    run and the rows parsed into it come from the same bytes even if a lane
    rewrites the source meanwhile. The digest covers the per-ROM measurement
    files (a JSONL's bytes; a reel's play records; Stage D's verdicts.json)
    and is defined exactly as it was before snapshots, so earlier runs still
    match; sidecars (signatures.json, Stage D run.json) ride along unhashed."""

    IDENTITY = ("roms/*/play/record.json", "verdicts.json")
    SIDECARS = ("signatures.json", "runs/*/driven/run.json")

    def __init__(self, root: Path, files: dict[str, bytes], single: bool, mtime_ns: int | None = None):
        self.root, self.files, self.single, self.mtime_ns = root, files, single, mtime_ns

    @classmethod
    def read(cls, path: Path, kind: str) -> "Snapshot":
        """One generation of a source, or SourceError. Every file is stamped
        (device, inode, size, mtime, ctime) first, read through a descriptor
        whose fstat must match its stamp before and after the read, and the
        file set, the stamps and the source directory's own stamp must all be
        unchanged at the end. A write, a rename or a swapped directory during
        the read changes one of them (a rewrite that restores the mtime still
        moves the ctime). Not detected: a writer that finished before the first
        stat and left a half-written file, so record after the lane finishes."""
        if path.is_file():
            if kind == "reel":
                raise SourceError("--kind reel takes a corpus-reel full-<commit> directory, not a file")
            if kind == "stage-d":
                if path.name != "verdicts.json":
                    raise SourceError(f"a stage-d source is its output directory or that directory's verdicts.json, not {path.name}")
                path = path.parent
        if path.is_file():
            names, single = {path.name: path}, True
        elif path.is_dir():
            names, single = cls._members(path), False
        else:
            raise SourceError(f"{path} does not exist")
        root = None if single else _stamp(path)
        before = {n: _stamp(f) for n, f in names.items()}
        files = {n: _read_stamped(f, before[n], path) for n, f in names.items()}
        after_names = names if single else cls._members(path)
        if (after_names.keys() != names.keys() or any(_stamp(f) != before[n] for n, f in names.items())
                or (root is not None and _stamp(path) != root)):
            raise SourceError(_CHANGED.format(path=path))
        if single:
            anchor = before[path.name]
        else:
            anchor = before["verdicts.json"] if "verdicts.json" in names else root
        return cls(path, files, single, anchor[3])

    @classmethod
    def _members(cls, path: Path) -> dict[str, Path]:
        out = {}
        for pattern in cls.IDENTITY + cls.SIDECARS:
            for f in path.glob(pattern):
                if f.is_file():
                    out[f.relative_to(path).as_posix()] = f
        return out

    def digest(self) -> str:
        h = hashlib.sha256()
        if self.single:
            h.update(next(iter(self.files.values())))
            return h.hexdigest()
        names = sorted(self.glob(self.IDENTITY[0]), key=lambda n: PurePosixPath(n).parts) + self.glob(self.IDENTITY[1])
        for name in names:
            h.update(name.encode())
            h.update(self.files[name])
        return h.hexdigest()

    def glob(self, pattern: str) -> list[str]:
        return sorted(n for n in self.files if fnmatchcase(n, pattern) and n.count("/") == pattern.count("/"))

    def has(self, name: str) -> bool:
        return name in self.files

    def text(self, name: str) -> str:
        return self.files[name].decode("utf-8")

    def json(self, name: str):
        try:
            return json.loads(self.text(name))
        except (ValueError, UnicodeDecodeError) as err:
            raise SourceError(f"{name}: not JSON ({err})") from None


RomResolver = Callable[[dict], str]


def make_resolver(index_shas: Iterable[str], idx_map: dict[int, str] | None = None) -> RomResolver:
    """Rows name ROMs by full sha256, a unique hex prefix of one, or (legacy
    boot-capture lanes only) an index into the 98-ROM list. Every name must be
    a ROM the ledger knows (an index key or the normalized key one aliases to)."""
    shas = sorted(set(index_shas))
    known = set(shas)

    def by_prefix(prefix: str) -> str:
        prefix = prefix.lower()
        if HEX64.fullmatch(prefix):
            if prefix not in known:
                raise SourceError(f"ROM {prefix[:12]} is not in the ROM index")
            return prefix
        hits = [s for s in shas if s.startswith(prefix)] if len(prefix) >= 8 else []
        if len(hits) != 1:
            raise SourceError(f"ROM prefix {prefix[:12]!r} matches {len(hits)} index entries")
        return hits[0]

    def resolve(row: dict) -> str:
        return _resolve(row)

    def _resolve(row: dict) -> str:
        for key in ("sha256", "rom_sha256", "normalized_rom_sha256", "rom", "sha256_prefix"):
            value = row.get(key)
            if isinstance(value, str) and value:
                return by_prefix(value)
        if idx_map is not None and isinstance(row.get("idx"), int):
            if row["idx"] not in idx_map:
                raise SourceError(f"idx {row['idx']} is not in the idx map")
            return idx_map[row["idx"]]
        raise SourceError("row names no ROM (sha256, rom_sha256, rom or sha256_prefix)")

    resolve.known = frozenset(known)
    return resolve


def _int(value) -> int | None:
    if value is None or isinstance(value, bool):
        return None if value is None else int(value)
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def diag_counters(row: dict, key: str = "diag") -> dict[str, int]:
    text = row.get(key)
    lines = text if isinstance(text, list) else [text] if isinstance(text, str) else []
    out: dict[str, int] = {}
    for line in lines:
        for key, value in re.findall(r"(\w+)=(0x[0-9a-fA-F]+|\d+)", line or ""):
            out.setdefault(key, int(value, 0))
    return out


def blocked_on(row: dict) -> list[str]:
    """Event sources feeding the queues that game threads (id < 0xf0000000) block on."""
    census = row.get("census")
    if not isinstance(census, list):
        return []
    feeds: dict[int, list[str]] = {}
    for line in census:
        if line.startswith("census.events:"):
            for ev, addr in re.findall(r"\((\d+), RdramAddr\((\d+)\)\)", line):
                feeds.setdefault(int(addr), []).append(OS_EVENTS.get(int(ev), ev))
    out = set()
    for line in census:
        if not line.startswith("census.blocked_queue:"):
            continue
        m = re.search(r"addr=RdramAddr\((\d+)\)", line)
        ids = [int(x) for x in re.findall(r"id: (\d+)", line)]
        if m and any(i < 0xF0000000 for i in ids):
            out.add("+".join(sorted(feeds.get(int(m.group(1)), []))) or "unfed")
    return sorted(out)


def nu_ever(row: dict) -> bool | None:
    """Did the probe ever present a non-uniform frame? Its first_nonuniform_field
    (negative: never), from the `done:` line or the panic hook's line. None
    when the row does not carry it."""
    first = row.get("first_nonuniform_field")
    if isinstance(first, int) and not isinstance(first, bool):
        return first >= 0
    hook = row.get("panic_counters")
    for line in hook if isinstance(hook, list) else [hook] if isinstance(hook, str) else []:
        if m := re.search(r"\bfirst_nonuniform_field=(-?\d+)\b", line or ""):
            return int(m.group(1)) >= 0
    return None


def _non_uniform(row: dict) -> bool | None:
    """NU is ever reached (`nu_ever`). A row without first_nonuniform_field falls
    back to what it does carry: k10-probe's `blank` is whether the *last* frame
    was uniform, so a run that ends or crashes during a fade reads not-NU."""
    if (ever := nu_ever(row)) is not None:
        return ever
    if row.get("non_uniform") is not None:
        return bool(row["non_uniform"])
    if row.get("non_unif") is not None:
        return bool(row["non_unif"])
    if row.get("blank") is not None:
        return not row["blank"]
    outcome = str(row.get("outcome") or "")
    if outcome.startswith("live_vi_gfx"):
        return True
    if outcome in ("live_vi_uniform", "no_panic_no_vi"):
        return False
    # A probe that panicked before its `done:` line prints the same `blank=`
    # flag on its `panic_counters:` line.
    hook = row.get("panic_counters")
    for line in hook if isinstance(hook, list) else [hook] if isinstance(hook, str) else []:
        if m := re.search(r"\bblank=(true|false)\b", line or ""):
            return m.group(1) == "false"
    return None


def _panic(row: dict) -> tuple[str, str] | None:
    loc = row.get("panic_loc")
    if loc:
        return loc, row.get("panic_msg") or ""
    outcome = str(row.get("outcome") or "")
    if outcome.startswith("panic:") and len(outcome) > len("panic:"):
        return outcome[len("panic:"):], row.get("panic_msg") or ""
    line = row.get("panic_line") or row.get("panic") or ""
    m = re.search(r"panicked at ([^\s:]+:\d+:\d+):?\s*(.*)", line) if isinstance(line, str) else None
    if m:
        return m.group(1), m.group(2)
    return None


def _top_spin_pc(row: dict) -> str | None:
    spin = row.get("spin") or row.get("top_pcs") or ""
    m = re.search(r"top_pcs=\[?(0x[0-9a-fA-F]+)", spin) or re.match(r"(0x[0-9a-fA-F]+):", spin)
    return m.group(1) if m else None


def raw_kick_starts(record: dict) -> dict[str, int]:
    """`rsp_task_starts.raw_kick` of a census row or capture (#363), as Result
    fields; empty when the record predates the count."""
    starts = record.get("rsp_task_starts")
    if starts is None:
        return {}
    kick = starts.get("raw_kick") if isinstance(starts, dict) else None
    counts = {k: kick.get(k) for k in ("gfx", "audio", "other")} if isinstance(kick, dict) else {}
    if len(counts) != 3 or any(type(v) is not int or v < 0 for v in counts.values()):
        raise SourceError(f"rsp_task_starts needs raw_kick with gfx, audio and other counts; got {starts!r}")
    return {f"raw_kick_{k}": v for k, v in counts.items()}


# A probe field carrying the text after a raw-DPC command location, for rows
# whose panic_msg is cut before it.
RAW_DPC_DETAIL = "raw_dpc_detail"
# A probe field carrying a combiner admission refusal's selector
# (`color slot D selects Shade`, signature.combiner_selector), for rows whose
# panic_msg is cut before it.
COMBINER_SELECTOR = "combiner_selector"


def strings(obj) -> Iterator[str]:
    """Every string inside a decoded JSON value."""
    if isinstance(obj, str):
        yield obj
    elif isinstance(obj, dict):
        for v in obj.values():
            yield from strings(v)
    elif isinstance(obj, list):
        for v in obj:
            yield from strings(v)


def _detail_field(row: dict) -> str | None:
    detail = row.get(RAW_DPC_DETAIL)
    if detail is not None and (not isinstance(detail, str) or not detail.strip()):
        raise SourceError(f"{RAW_DPC_DETAIL} must be the text after the raw-DPC command location; got {detail!r}")
    return detail


def _selector_field(row: dict) -> str | None:
    selector = row.get(COMBINER_SELECTOR)
    if selector is not None and not (isinstance(selector, str) and sig.SELECTOR.fullmatch(selector)):
        raise SourceError(f"{COMBINER_SELECTOR} must read `<color|alpha> slot <A-D> selects <input>`; got {selector!r}")
    return selector


def panicked_without_site(row: dict) -> bool:
    """A panic hook ran (its message or counters are in the row) but no site was recorded."""
    return bool(row.get("panic_msg")) or row.get("counters_from") == "panic_hook"


SIGNAL_TEXT_FIELDS = ("stderr", "stderr_tail", "err_tail", "err", "tail", "message", "output", "log")


def build_slot_signal_from_row(row: dict, rc: int | None) -> str | None:
    """Extract a build-slot signal name matching `rc` from a row's output text fields."""
    if panicked_without_site(row):
        return None
    return sig.build_slot_signal((row.get(k) for k in SIGNAL_TEXT_FIELDS), rc=rc)


def _signal_name(row: dict, rc: int | None = None) -> str | None:
    """The signal build-slot named for a child it saw killed (`build-slot: child killed by
    signal:<NAME> (exit N)`), carried as `signal` or in the row's output text."""
    name = row.get("signal")
    if name is not None:
        if not (isinstance(name, str) and sig.SIGNAL_NAME.fullmatch(name)):
            raise SourceError(f"signal {name!r} is not a signal name (SIGSEGV, SIGABRT, ...)")
        return name
    return build_slot_signal_from_row(row, rc)


def runtime_result(rom: str, row: dict, kind: str) -> Result:
    d = diag_counters(row)
    counters_from = row.get("counters_from")
    if counters_from is not None and (not isinstance(counters_from, str) or not counters_from):
        raise SourceError(f"counters_from must name where the counters came from; got {counters_from!r}")
    hook = diag_counters(row, "panic_counters")
    vi = _int(row.get("vi_irqs", row.get("vi", row.get("new_vi"))))
    gfx = _int(row.get("gfx_tasks", row.get("gfx", row.get("new_gfx"))))
    audio = _int(row.get("audio_tasks", row.get("audio", row.get("new_aud"))))
    if vi is None:
        vi = d.get("vi_irqs", hook.get("vi_irqs"))
    if gfx is None:
        gfx = hook.get("gfx_tasks")
    if audio is None:
        audio = hook.get("audio_tasks")
    fields = _int(row.get("vi_fields"))
    secs = row.get("cpu", row.get("elapsed", row.get("elapsed_s", row.get("elapsed_secs", row.get("secs")))))
    secs = float(secs) if isinstance(secs, (int, float)) else None
    fps = row.get("fields_per_s", row.get("fields_per_wall_s", row.get("fields_per_second")))
    if fps is None and fields and secs:
        fps = round(fields / secs, 3)
    aud_nz = row.get("audio_nonzero", row.get("aud_nz"))
    rc = _int(row.get("rc", row.get("k10_rc")))
    timed_out = row.get("timeout", row.get("timed_out"))
    outcome = str(row.get("outcome") or "")
    # k10-probe's record.json (fn64.k10-probe.run.v1) says "completed" for a run that exited 0.
    if rc is None and (outcome.startswith(("live_vi", "no_panic")) or outcome == "completed"):
        rc = 0
    if counters_from == store.PANIC_HOOK and rc == 0:
        raise SourceError(f"{rom[:12]}: counters_from={store.PANIC_HOOK} on a row that exited 0")
    res = Result(
        rom_sha256=rom, rc=rc, timed_out=None if timed_out is None else bool(timed_out),
        vi_irqs=vi, counters_from=counters_from,
        vi_fields=fields, pi_dma=d.get("pi_dma"), gfx_tasks=gfx,
        audio_tasks=audio, audio_nonzero=None if aud_nz is None else bool(aud_nz),
        non_uniform=_non_uniform(row), fields_per_sec=fps, cpu_s=secs, **raw_kick_starts(row),
    )
    panic = _panic(row)
    if panic:
        res.signature = sig.selector_signature(
            sig.command_signature(sig.panic_signature(*panic, crate_relative=True), strings(row), _detail_field(row)),
            strings(row), _selector_field(row))
        res.panic_site = sig.panic_site(panic[0], crate_relative=True)
    elif outcome == "sigbus":
        res.signature = "signal:SIGBUS"
    elif res.timed_out:
        res.signature = sig.timeout_signature("wall")
    elif rc not in (0, None):
        res.signature = sig.signal_signature(rc, _signal_name(row, rc), panicked=panicked_without_site(row))
    elif kind == "diag" and _top_spin_pc(row) and not res.vi_irqs:
        res.signature = sig.spin_signature(_top_spin_pc(row))
    elif rc == 0 and res.non_uniform is False and res.vi_irqs is not None:
        res.signature = sig.stall_class(res.vi_irqs, gfx or 0, audio or 0, d.get("pi_dma"), d.get("rcp_started"))
        waits = blocked_on(row)
        if waits:
            res.signature += f" waits:{'/'.join(waits)}"
    return res


def perf_result(rom: str, row: dict) -> Result:
    """A nightly perf row: the AOT build's refusal, or a field-replay run whose
    ms_per_vi is the mean host CPU per VI field over its timed trials."""
    if row.get("build") == "refused":
        return Result(rom_sha256=rom, signature=sig.refusal_signature(str(row.get("reason") or "AOT build refused")))
    res = runtime_result(rom, row, "perf-aot")
    ms = row.get("ms_per_vi")
    if res.rc == 0 and row.get("outcome") == "completed":
        if isinstance(ms, bool) or not isinstance(ms, (int, float)) or ms <= 0:
            raise SourceError(f"{rom[:12]}: a completed perf row needs ms_per_vi > 0; got {ms!r}")
        res.ms_per_vi = float(ms)
    elif ms is not None:
        raise SourceError(f"{rom[:12]}: ms_per_vi on a perf run that did not complete")
    return res


def gate_result(rom: str, row: dict) -> Result:
    report = row.get("report") or row.get("gate_report") or {}
    # Lane 7's modeled gate stores `report` as a path to report.json; the row
    # itself carries the counts, so only an inline report is read.
    report = report if isinstance(report, dict) else {}
    rc = _int(row.get("rc", row.get("gate_rc")))
    unsup = row.get("unsupported_destinations", row.get("unsupported", row.get("unsup", report.get("unsupported_destinations"))))
    timed_out = bool(row.get("timeout") or row.get("gate_timeout"))
    res = Result(rom_sha256=rom, rc=rc, timed_out=timed_out, cpu_s=row.get("secs", row.get("gate_secs")))
    if row.get("stage") == "capture":
        res.stage_a, res.stage_a_reason = "refuse", "boot capture failed before the gate"
        res.signature = "refuse:boot capture failed before the gate"
    elif rc == 0 and unsup in (0, None) and not timed_out:
        res.stage_a = "pass"
    else:
        reason = row.get("err_class") or row.get("gate_err_class")
        if timed_out or rc == -15 and reason in (None, "Timeout"):
            reason = "Timeout"
        if not reason or reason == "pass":
            tail = row.get("tail") or row.get("err_tail") or row.get("gate_err_tail") or ""
            reason = tail if isinstance(tail, str) and tail else f"rc={rc} unsupported={unsup}"
        res.stage_a = "refuse"
        res.signature = sig.refusal_signature(reason)
        res.stage_a_reason = res.signature[len("refuse:"):]
    return res


def boot_capture_result(rom: str, row: dict) -> Result:
    rc = _int(row.get("ladder_rc", row.get("rc", row.get("bc_rc"))))
    err = row.get("ladder_err") or row.get("err") or row.get("first_err") or row.get("bc_tail") or ""
    res = Result(rom_sha256=rom, rc=rc, timed_out=bool(row.get("to") or row.get("bc_to")), cpu_s=row.get("secs", row.get("bc_secs")))
    if rc not in (0, None):
        res.signature = sig.boot_capture_signature(err.split(": ", 1)[-1] if "every boot-capture ladder attempt failed" in err else err)
    return res


def discover_result(rom: str, row: dict) -> Result:
    rc = _int(row.get("rc", row.get("discover_rc")))
    res = Result(rom_sha256=rom, rc=rc, timed_out=bool(row.get("timeout") or row.get("discover_timeout")), cpu_s=row.get("secs"))
    if rc not in (0, None):
        res.signature = sig.discover_signature(row.get("err_tail") or row.get("stderr_tail") or f"rc={rc}")
    return res


def _raw(row: dict) -> str:
    return json.dumps({k: v for k, v in row.items() if k not in RAW_DROP}, sort_keys=True)


def from_rows(rows: list[dict], kind: str, resolve: RomResolver) -> list[Result]:
    out = []
    for n, row in enumerate(rows, 1):
        try:
            rom = resolve(row)
        except SourceError as err:
            raise SourceError(f"row {n}: {err}") from None
        if kind == "aot-gate":
            if (gate_input := row.get("gate_input")) is not None and gate_input not in store.GATE_INPUTS:
                raise SourceError(f"row {n}: gate_input {gate_input!r} is not one of {', '.join(store.GATE_INPUTS)}")
            res = gate_result(rom, row)
            res.gate_input = gate_input
        elif kind == "boot-capture":
            res = boot_capture_result(rom, row)
        elif kind == "discover":
            res = discover_result(rom, row)
        elif kind in store.PERF_KINDS:
            res = perf_result(rom, row)
        elif kind in RUNTIME_KINDS:
            mode = row.get("mode")
            # A capture's rc is the capture tool's: read as a runtime row, a failed
            # capture looks like a guest that crashed before any VI interrupt.
            if mode is not None and mode not in store.EXEC_MODES:
                raise SourceError(f"row {n}: mode {mode!r} is not a runtime exec mode ({', '.join(store.EXEC_MODES)}); "
                                  f"{kind} reads it as a runtime result. Record a capture-only row with --kind boot-capture")
            res = runtime_result(rom, row, kind)
        else:
            raise SourceError(f"kind {kind} does not take JSONL rows")
        res.signature_class = sig.signature_class(res.signature)
        res.raw = _raw(row)
        out.append(res)
    return out


def read_jsonl(path: Path) -> list[dict]:
    return parse_jsonl(path.name, path.read_text(encoding="utf-8"))


def parse_jsonl(name: str, text: str) -> list[dict]:
    """One JSON object per line, or a file holding one JSON value: an object
    (k10-probe's multiline record.json) or a list of objects."""
    try:
        whole = json.loads(text)
    except json.JSONDecodeError:
        whole = None
    if isinstance(whole, dict):
        return [whole]
    if isinstance(whole, list) and whole and all(isinstance(r, dict) for r in whole):
        return whole
    rows = []
    for n, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError as err:
            raise SourceError(f"{name}:{n}: not JSON ({err.msg})") from None
    if not rows:
        raise SourceError(f"{name}: no rows")
    return rows


def reel_results(snap: Snapshot) -> tuple[list[Result], set[str | None]]:
    """Play-variant records of a corpus-reel full run; returns results and the
    fn64 commits they name, None standing for a record that names none."""
    out, commits = [], set()
    for name in snap.glob("roms/*/play/record.json"):
        rec = snap.json(name)
        commits.add(rec.get("fn64_commit"))
        cap = rec.get("capture") or {}
        secs = cap.get("emulation_secs_used")
        crash = cap.get("crash")
        res = Result(
            rom_sha256=rec["rom_sha256"], timed_out=bool(cap.get("timed_out")),
            vi_irqs=cap.get("vi_interrupts", 0), vi_fields=cap.get("vi_fields", 0), gfx_tasks=cap.get("gfx_tasks", 0),
            audio_tasks=cap.get("audio_tasks", 0), audio_nonzero=cap.get("audio_nonzero_samples", 0) > 0,
            non_uniform=cap.get("non_black_frames", 0) > 0, cpu_s=secs,
            fields_per_sec=round(cap["vi_fields"] / secs, 3) if secs and cap.get("vi_fields") else None,
            **raw_kick_starts(cap),
        )
        if crash:
            # The reel's own key, byte for byte, so it matches the pass's signatures.json,
            # except that a raw-DPC command refusal keeps its reason (the reel's key cuts it).
            texts = list(strings([crash, rec.get("crash_reason")]))
            res.signature = sig.selector_signature(
                sig.command_signature(sig.panic_signature(crash.get("location") or "", crash.get("message") or ""), texts), texts)
            res.panic_site = sig.panic_site(crash.get("location") or "") or None
        elif res.timed_out:
            res.signature = sig.timeout_signature(cap.get("cap_kind") or "unknown")
        res.signature_class = sig.signature_class(res.signature)
        res.raw = json.dumps({k: v for k, v in rec.items() if k not in ("capture", "media", "bytes", "load")}
                             | {"capture": {k: v for k, v in cap.items() if not isinstance(v, (dict, list))}}, sort_keys=True)
        out.append(res)
    if not out:
        raise SourceError(f"{snap.root}: no roms/*/play/record.json")
    return out, commits


def stage_d_results(snap: Snapshot) -> list[Result]:
    verdicts = snap.json("verdicts.json")
    if not isinstance(verdicts, dict):
        raise SourceError("verdicts.json: expected an object of rom sha256 -> verdict")
    out = []
    for rom, v in sorted(verdicts.items()):
        tier = "D2" if v.get("d2") else "D1" if v.get("d1") else "D0" if v.get("d0") else "none"
        res = Result(rom_sha256=rom, d_tier=tier, d_blocker=v.get("blocker"), timed_out=bool(v.get("timed_out")), vi_fields=v.get("fields"))
        driven = f"runs/{rom[:12]}/driven/run.json"
        run = snap.json(driven) if snap.has(driven) else None
        if run is not None:
            res.cpu_s = run.get("emulation_secs")
            if res.cpu_s and run.get("vi_fields"):
                res.fields_per_sec = round(run["vi_fields"] / res.cpu_s, 3)
        crash = v.get("crash")
        if crash:
            loc = crash.get("site") or crash.get("location") or ""
            texts = list(strings([crash, run]))
            if exit_sig := sig.exit_crash_signature(loc, texts):
                res.signature = exit_sig
            else:
                res.signature = sig.selector_signature(sig.command_signature(
                    sig.panic_signature(loc, crash.get("message") or "", crate_relative=True),
                    texts), texts)
                res.panic_site = sig.panic_site(loc, crate_relative=True) or None
        elif v.get("blocker"):
            res.signature = f"stage-d:{v['blocker']}"
        res.signature_class = sig.signature_class(res.signature)
        res.raw = json.dumps({k: val for k, val in v.items() if k not in ("snaps",)}, sort_keys=True)
        out.append(res)
    return out


def source_policies(snap: Snapshot, kind: str) -> dict[str, str | None] | None:
    """The input policy each measured ROM's own record names (None where it
    names none): Stage D's runs/<rom[:12]>/driven/run.json policy_sha256 for
    each verdict other than no_record, a reel record's capture.input.sha256. Sidecars of ROMs the
    source did not measure are ignored. None for kinds that record no policy."""
    if kind == "stage-d":
        out = {}
        for rom, verdict in snap.json("verdicts.json").items():
            if isinstance(verdict, dict) and verdict.get("blocker") == "no_record":
                continue  # judged nothing: not a measured ROM, so not policy evidence
            name = f"runs/{rom[:12]}/driven/run.json"
            policy = snap.json(name).get("policy_sha256") if snap.has(name) else None
            out[rom] = str(policy) if policy else None
        return out
    if kind == "reel":
        out = {}
        for name in snap.glob("roms/*/play/record.json"):
            rec = snap.json(name)
            policy = ((rec.get("capture") or {}).get("input") or {}).get("sha256")
            out[rec.get("rom_sha256") or name] = str(policy) if policy else None
        return out
    return None


def load_source(snap: Snapshot, kind: str, resolve: RomResolver) -> tuple[list[Result], set[str]]:
    """Results plus any fn64 commits the source itself records. Every ROM
    named, whatever the source shape, must pass `resolve.known`."""
    if kind == "reel":
        if snap.single:
            raise SourceError("--kind reel takes a corpus-reel full-<commit> directory")
        results, commits = reel_results(snap)
    elif kind == "stage-d":
        if snap.single or not snap.has("verdicts.json"):
            raise SourceError("--kind stage-d takes a stage-d output directory (with verdicts.json)")
        results, commits = stage_d_results(snap), set()
    else:
        if not snap.single:
            raise SourceError(f"--kind {kind} takes a results file")
        results, commits = from_rows(parse_jsonl(snap.root.name, next(iter(snap.files.values())).decode("utf-8")), kind, resolve), set()
    unknown = sorted({r.rom_sha256 for r in results} - resolve.known)
    if unknown:
        raise SourceError(f"{len(unknown)} ROMs are not in the ROM index, e.g. {unknown[0][:12]}")
    return results, commits
