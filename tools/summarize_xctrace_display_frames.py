#!/usr/bin/env python3
"""Per-frame display timestamps for one process from a Metal System Trace.

The timestamps come from the OS display pipeline as Instruments records it
(Core Animation client present requests, the display dependency chain, and
display-surface swaps), not from the traced engine. Each app present request is
linked through `metal-visual-highlight-chain-display` to a display block whose
in/out times are the swap that put the frame on screen and the swap that
replaced it.

Instruments drops kdebug events under load, and a lost display swap silently
stretches the neighbouring chain block and reattributes later frames to it.
Swap ids are consecutive per display, so a jump in `display-surface-swap`
swap ids marks a loss window; any frame whose request-to-replacement span
touches one, or whose display block is shared with another frame, is reported
as unverified instead of displayed.

A chain block is only emitted once its frame is replaced on screen, so the
final frame before the trace ends reports `no_display_link` even when shown.
Timestamps are per present: a present that repeats the previous image is still
a distinct displayed frame here, and pixel-level duplicates need a separate
content check.

Direct links join the request's `cmdbuffer-id` to the chain `root-id`. A
renderer that presents from its own present-only command buffer (wgpu) never
matches directly, so a request with no direct link may take an inferred link:
the unique chain root strictly between the previous same-pid request's command
buffer and this one (so the first request in the trace is never inferred), submitted by the same pid per
`metal-application-command-buffer-submissions`. A window holding two same-pid
roots, or any root with no recorded submitter, is ambiguous. An inferred link
reports `displayed` only when exactly one same-pid `ca-client-presented-handler`
row, used by no other linked block, has a presented time within
HANDLER_MATCH_NS of the block's in-time and a callback no earlier than it.
Handler `at-time` is the presented host time in ns re-encoded as if it were
mach ticks: host_ns = at_time * denom / numer + mabs_epoch. Handlers are
matched by that time, never by row order: an attached trace opens with
handler rows for presents requested before recording began.

Display blocks carry no layer identity (`track-id` is the same constant in
every trace measured, across processes), so inferred links are attributed to
a process, not to a CAMetalLayer. Two same-pid presents shown on the same
vsync give their blocks equal in-times and both fail the one-handler rule.
"""

from __future__ import annotations

import argparse
import bisect
import csv
import json
import pathlib
import statistics
import subprocess
import sys
import xml.etree.ElementTree as ET
from collections import Counter
from dataclasses import asdict, dataclass, replace

SCHEMAS = (
    "time-info",
    "ca-client-present-request",
    "metal-visual-highlight-chain-display",
    "metal-object-dependency-chain-display",
    "display-surface-swap",
    "display-vsyncs-interval",
)
INFERENCE_SCHEMAS = (
    "ca-client-presented-handler",
    "metal-application-command-buffer-submissions",
)
HANDLER_MATCH_NS = 1_000
HANDLER_PRESENTED_STATUS = "2"

Row = dict[str, tuple[str, str]]


def parse_table(xml_text: str) -> list[Row]:
    """Rows of one exported table as {mnemonic: (text, fmt)} with id/ref resolved."""
    root = ET.fromstring(xml_text)
    node = root.find("node")
    if node is None:
        return []
    schema = node.find("schema")
    if schema is None:
        raise ValueError("xctrace table export has no schema")
    columns = [col.findtext("mnemonic") or "" for col in schema.findall("col")]
    ids: dict[str, tuple[str, str]] = {}

    def resolve(element: ET.Element) -> tuple[str, str]:
        reference = element.get("ref")
        if reference is not None:
            try:
                return ids[reference]
            except KeyError as error:
                raise ValueError(f"xctrace XML references missing id {reference!r}") from error
        value = (element.text or "", element.get("fmt", ""))
        if (identifier := element.get("id")) is not None:
            ids[identifier] = value
        for child in element:
            resolve(child)
        return value

    return [dict(zip(columns, map(resolve, list(row)))) for row in node.findall("row")]


def export_trace(trace: pathlib.Path) -> dict[str, list[Row]]:
    tables = {}
    for schema in SCHEMAS + INFERENCE_SCHEMAS:
        xpath = f'/trace-toc/run[1]/data/table[@schema="{schema}"]'
        result = subprocess.run(
            ["xcrun", "xctrace", "export", "--input", str(trace), "--xpath", xpath],
            check=True,
            capture_output=True,
            text=True,
        )
        tables[schema] = parse_table(result.stdout)
    return tables


def load_export_dir(directory: pathlib.Path) -> dict[str, list[Row]]:
    tables = {
        schema: parse_table((directory / f"{schema}.xml").read_text())
        for schema in SCHEMAS
    }
    for schema in INFERENCE_SCHEMAS:
        path = directory / f"{schema}.xml"
        if path.exists():
            tables[schema] = parse_table(path.read_text())
    return tables


@dataclass(frozen=True)
class Frame:
    seq: int
    request_ns: int
    cmdbuffer_id: str
    status: str
    display_on_ns: int | None
    display_off_ns: int | None
    display_on_host_s: float | None
    link: str
    handler_error_ns: float | None


@dataclass(frozen=True)
class HostClock:
    mabs_epoch: int
    numer: int
    denom: int

    def trace_ns_to_host_s(self, trace_ns: int) -> float:
        return (trace_ns + self.mabs_epoch * self.numer / self.denom) / 1e9

    def host_s_to_trace_ns(self, host_s: float) -> float:
        return host_s * 1e9 - self.mabs_epoch * self.numer / self.denom

    def handler_at_time_to_trace_ns(self, at_time: int) -> float:
        host_ns = at_time * self.denom / self.numer + self.mabs_epoch
        return host_ns - self.mabs_epoch * self.numer / self.denom


def _int(row: Row, key: str) -> int:
    text = row[key][0]
    if not text:
        raise ValueError(f"row has empty {key!r}")
    return int(text)


def host_clock(tables: dict[str, list[Row]]) -> HostClock:
    rows = tables["time-info"]
    if len(rows) != 1:
        raise ValueError(f"expected one time-info row, found {len(rows)}")
    numer, denom = map(int, rows[0]["timebase-info"][1].split("/"))
    return HostClock(_int(rows[0], "mabs-epoch"), numer, denom)


def swap_loss_windows(tables: dict[str, list[Row]]) -> tuple[list[tuple[int, int]], int]:
    swaps = sorted((_int(r, "timestamp"), _int(r, "swap-id")) for r in tables["display-surface-swap"])
    windows, missing = [], 0
    for (t0, id0), (t1, id1) in zip(swaps, swaps[1:]):
        if id1 != id0 + 1:
            windows.append((t0, t1))
            missing += id1 - id0 - 1
    return windows, missing


def _owned_by(row: Row, pid: int) -> bool:
    return row["process"][1].endswith(f"({pid})")


@dataclass(frozen=True)
class Handler:
    presented_ns: float
    callback_ns: int


def presented_handlers(
    tables: dict[str, list[Row]], pid: int, clock: HostClock
) -> tuple[list[Handler], list[tuple[int, int]], dict[str, int]]:
    """Usable handlers by presented time, plus callback-time windows where handler rows are missing.

    `drawable-id` advances by one per handler row even across dropped presents
    (calibration run1: 42 drops, no id gaps), so a gap is lost trace rows. A
    row whose status or time is unusable is a window of its own.
    """
    rows = sorted((r for r in tables["ca-client-presented-handler"] if _owned_by(r, pid)),
                  key=lambda r: _int(r, "drawable-id"))
    def is_usable(r: Row) -> bool:
        return r["status"][0] == HANDLER_PRESENTED_STATUS and bool(r["at-time"][0])

    usable = [r for r in rows if is_usable(r)]
    loss = [
        tuple(sorted((_int(a, "timestamp"), _int(b, "timestamp"))))
        for a, b in zip(rows, rows[1:])
        if _int(b, "drawable-id") != _int(a, "drawable-id") + 1
    ]
    gaps = len(loss)
    loss += [(_int(r, "timestamp"), _int(r, "timestamp")) for r in rows if not is_usable(r)]
    handlers = sorted(
        (Handler(clock.handler_at_time_to_trace_ns(_int(r, "at-time")), _int(r, "timestamp")) for r in usable),
        key=lambda h: h.presented_ns,
    )
    return handlers, loss, {
        "rows": len(rows),
        "unusable_status_or_time": len(rows) - len(usable),
        "drawable_id_gaps": gaps,
    }


def frames_for_pid(tables: dict[str, list[Row]], pid: int) -> tuple[list[Frame], dict[str, object]]:
    clock = host_clock(tables)
    requests = sorted(
        (r for r in tables["ca-client-present-request"] if _owned_by(r, pid)),
        key=lambda r: _int(r, "timestamp"),
    )
    all_request_cbs = {_int(r, "cmdbuffer-id") for r in tables["ca-client-present-request"]}
    blocks_by_root: dict[int, set[str]] = {}
    for r in tables["metal-visual-highlight-chain-display"]:
        blocks_by_root.setdefault(_int(r, "root-id"), set()).add(r["block-id"][0])
    intervals = {
        r["block-id"][0]: (_int(r, "in-time"), _int(r, "out-time"))
        for r in tables["metal-object-dependency-chain-display"]
    }

    missing = [s for s in INFERENCE_SCHEMAS if s not in tables]
    inference: dict[str, object] = {"available": not missing, "missing_schemas": missing}
    submitters: dict[int, set[str]] = {}
    if not missing:
        for r in tables["metal-application-command-buffer-submissions"]:
            submitters.setdefault(_int(r, "cmdbuffer-id"), set()).add(r["process"][1])
    pid_tag = f"({pid})"
    candidate_roots = sorted(root for root in blocks_by_root if root not in all_request_cbs)

    links: list[tuple[str, int | None]] = []
    unattributed = foreign = 0
    previous_cb: int | None = None
    for r in requests:
        cb = _int(r, "cmdbuffer-id")
        if cb in blocks_by_root:
            links.append(("direct", cb))
        elif missing or previous_cb is None:
            links.append(("none", None))
        elif cb <= previous_cb:
            links.append(("ambiguous", None))
        else:
            lo = bisect.bisect_right(candidate_roots, previous_cb)
            window = candidate_roots[lo:bisect.bisect_left(candidate_roots, cb)]
            own = [x for x in window if submitters.get(x) and all(p.endswith(pid_tag) for p in submitters[x])]
            unknown = [x for x in window if not submitters.get(x) or (x not in own and any(p.endswith(pid_tag) for p in submitters[x]))]
            unattributed += len(unknown)
            foreign += len(window) - len(own) - len(unknown)
            if len(own) == 1 and not unknown:
                links.append(("inferred", own[0]))
            elif own or unknown:
                links.append(("ambiguous", None))
            else:
                links.append(("none", None))
        previous_cb = cb

    linked_blocks = [
        [b for b in blocks_by_root.get(root, ()) if b in intervals] if root is not None else []
        for _, root in links
    ]
    block_owners = Counter(b for blocks in linked_blocks for b in blocks)
    root_owners = Counter(root for _, root in links if root is not None)
    windows, _ = swap_loss_windows(tables)

    handlers: list[Handler] = []
    handler_loss: list[tuple[int, int]] = []
    if not missing:
        handlers, handler_loss, handler_stats = presented_handlers(tables, pid, clock)
        inference.update(handler_stats)
    presented = [h.presented_ns for h in handlers]

    def handler_matches(t_ns: int) -> list[int]:
        lo = bisect.bisect_left(presented, t_ns - HANDLER_MATCH_NS)
        hi = bisect.bisect_right(presented, t_ns + HANDLER_MATCH_NS)
        return list(range(lo, hi))

    linked_on = {b: intervals[b][0] for b in block_owners}
    handler_uses = Counter(i for on in linked_on.values() for i in handler_matches(on))
    orphans = [h.presented_ns for i, h in enumerate(handlers) if handler_uses[i] == 0]

    def handler_evidence_of_loss(on: int, off: int) -> bool:
        """A same-pid present inside an inferred frame's on-screen interval means its block is stretched."""
        inside = any(on + HANDLER_MATCH_NS < p < off - HANDLER_MATCH_NS for p in orphans)
        return inside or any(t0 <= off and t1 >= on for t0, t1 in handler_loss)

    def corroboration(on: int) -> float | None:
        matches = handler_matches(on)
        if len(matches) != 1 or handler_uses[matches[0]] != 1:
            return None
        handler = handlers[matches[0]]
        if handler.callback_ns < on:
            return None
        return abs(handler.presented_ns - on)

    frames = []
    for seq, (r, (kind, root), linked) in enumerate(zip(requests, links, linked_blocks)):
        request_ns = _int(r, "timestamp")
        cb = r["cmdbuffer-id"][0]
        on = off = error = None
        if kind == "ambiguous":
            status = "unverified_ambiguous_link"
        elif not linked:
            status = "no_display_link"
        else:
            on, off = min(intervals[b] for b in linked)
            error = corroboration(on) if handlers else None
            touches_loss = any(t0 < off and t1 > request_ns for t0, t1 in windows)
            if len(linked) > 1 or any(block_owners[b] > 1 for b in linked) or root_owners[root] > 1:
                status = "unverified_shared_link"
            elif touches_loss:
                status = "unverified_trace_loss"
            elif kind == "direct":
                status = "displayed"
            elif handler_evidence_of_loss(on, off):
                status = "unverified_trace_loss"
            elif on <= request_ns:
                status = "unverified_ambiguous_link"
            elif error is None:
                status = "unverified_uncorroborated"
            else:
                status = "displayed"
        frames.append(
            Frame(seq, request_ns, cb, status, on, off,
                  None if on is None else clock.trace_ns_to_host_s(on),
                  kind if linked or kind == "ambiguous" else "none", error)
        )

    last_on = None
    for i, frame in enumerate(frames):
        if frame.display_on_ns is None:
            continue
        if (last_on is not None and frame.display_on_ns <= last_on and frame.link == "inferred"
                and frame.status in ("displayed", "unverified_uncorroborated")):
            frames[i] = replace(frame, status="unverified_ambiguous_link")
        last_on = frame.display_on_ns if last_on is None else max(last_on, frame.display_on_ns)

    corroborated = [f.handler_error_ns for f in frames if f.handler_error_ns is not None]
    inference.update({
        "unattributed_roots_in_windows": unattributed,
        "foreign_roots_in_windows": foreign,
        "handler_match_ns": HANDLER_MATCH_NS,
        "corroborated_direct": sum(f.link == "direct" and f.handler_error_ns is not None for f in frames),
        "corroborated_inferred": sum(f.link == "inferred" and f.handler_error_ns is not None for f in frames),
        "handler_abs_error_ns_max": max(corroborated) if corroborated else None,
        "handlers_matching_no_linked_block": sum(1 for i in range(len(handlers)) if handler_uses[i] == 0),
    })
    return frames, inference


def oracle_agreement(frames: list[Frame], clock: HostClock, oracle_csv: pathlib.Path) -> dict[str, object]:
    """Compare against a probe CSV (seq, presented_s) written from Metal presentedTime."""
    with oracle_csv.open(newline="") as source:
        presented = {int(r["seq"]): float(r["presented_s"]) for r in csv.DictReader(source)}
    errors_us, drops_agree, disagreements = [], 0, []
    for frame in frames:
        if frame.seq not in presented:
            continue
        p = presented[frame.seq]
        oracle_ns = clock.host_s_to_trace_ns(p) if p > 0 else None
        if frame.status == "displayed":
            if oracle_ns is None:
                disagreements.append({"seq": frame.seq, "kind": "oracle_not_presented"})
            else:
                errors_us.append(abs(frame.display_on_ns - oracle_ns) / 1e3)
        elif frame.status == "no_display_link" and oracle_ns is None:
            drops_agree += 1
        elif frame.status == "no_display_link":
            disagreements.append({"seq": frame.seq, "kind": "oracle_presented_no_link"})
    errors_us.sort()
    return {
        "oracle_rows": len(presented),
        "displayed_compared": len(errors_us),
        "abs_error_us_median": statistics.median(errors_us) if errors_us else None,
        "abs_error_us_max": errors_us[-1] if errors_us else None,
        "displayed_within_1ms": sum(e < 1000 for e in errors_us),
        "drops_agree": drops_agree,
        "disagreements": disagreements,
    }


def summarize(tables: dict[str, list[Row]], pid: int) -> tuple[dict[str, object], list[Frame]]:
    clock = host_clock(tables)
    frames, inference = frames_for_pid(tables, pid)
    windows, missing = swap_loss_windows(tables)
    vsyncs = sorted(_int(r, "timestamp") for r in tables["display-vsyncs-interval"])
    period = statistics.median(b - a for a, b in zip(vsyncs, vsyncs[1:])) if len(vsyncs) > 1 else None
    shown = sorted(f.display_on_ns for f in frames if f.status == "displayed")
    gaps: Counter[int] = Counter()
    if period:
        for a, b in zip(shown, shown[1:]):
            gaps[round((b - a) / period)] += 1
    return {
        "pid": pid,
        "present_requests": len(frames),
        "status_counts": dict(Counter(f.status for f in frames)),
        "link_counts": dict(Counter(f.link for f in frames)),
        "inference": inference,
        "display_swaps": len(tables["display-surface-swap"]),
        "swap_id_loss_windows": len(windows),
        "swap_ids_missing": missing,
        "vsync_rows": len(vsyncs),
        "vsync_period_ns_median": period,
        "displayed_on_gap_vsyncs": {str(k): v for k, v in sorted(gaps.items())},
        "duplicate_displayed_on_times": len(shown) - len(set(shown)),
        "host_timebase": f"{clock.numer}/{clock.denom}",
        "host_tick_ns": clock.numer / clock.denom,
    }, frames


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--trace", type=pathlib.Path, help="Metal System Trace .trace bundle")
    source.add_argument("--export-dir", type=pathlib.Path, help="directory of <schema>.xml table exports")
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--frames-csv", type=pathlib.Path, help="write per-frame rows here")
    parser.add_argument("--oracle-csv", type=pathlib.Path, help="probe CSV with seq,presented_s columns")
    args = parser.parse_args(argv)

    tables = export_trace(args.trace) if args.trace else load_export_dir(args.export_dir)
    summary, frames = summarize(tables, args.pid)
    if not frames:
        raise SystemExit(f"no ca-client-present-request rows for pid {args.pid}")
    if args.oracle_csv:
        summary["oracle"] = oracle_agreement(frames, host_clock(tables), args.oracle_csv)
    if args.frames_csv:
        with args.frames_csv.open("w", newline="") as handle:
            writer = csv.DictWriter(handle, fieldnames=list(asdict(frames[0])))
            writer.writeheader()
            writer.writerows(asdict(f) for f in frames)
    json.dump(summary, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
