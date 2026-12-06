#!/usr/bin/env python3
"""Sample a captured WM2000 clip-space mesh at display timestamps without running the game."""

import argparse
import hashlib
import json
import sys
from fractions import Fraction
from pathlib import Path

# fn64-runtime/src/tv.rs, the timebase of vi_retrace_cycle.
CPU_CLOCK_HZ = 93_750_000


def display_ticks(start, end, rate, origin):
    """Display deadlines strictly within the pose interval, on a continuous clock."""
    if rate <= 0 or end <= start:
        raise ValueError("expected a positive display rate and increasing source times")
    period = Fraction(CPU_CLOCK_HZ, rate)
    first = (start - origin) // period + 1
    stop = -((origin - end) // period)
    if stop - first > 10000:
        raise ValueError("more than 10,000 samples in one pose interval")
    return [origin + tick * period for tick in range(first, stop)]


def projected_pose(first, second, weight):
    """Interpolate homogeneous coordinates before dividing by W."""
    if not 0 <= weight <= 1:
        raise ValueError("sample outside the source interval")
    projected = []
    for a, b in zip(first, second, strict=True):
        xyzw = [x * (weight.denominator - weight.numerator) + y * weight.numerator
                for x, y in zip(a, b, strict=True)]
        projected.append([str(Fraction(x, xyzw[3])) for x in xyzw[:3]])
    return projected


def measure(pair, rates, origin, observed_ticks=()):
    if pair["schema"] != "fn64.private.wm2000-clip-pair-v1":
        raise ValueError("unsupported clip-pair schema")
    a, b = pair["endpoints"]
    first, second = a["clip_xyzw_q16"], b["clip_xyzw_q16"]
    if not first or len(first) != len(second) or a["src_vertex_sha256"] != b["src_vertex_sha256"]:
        raise ValueError("expected two endpoints with matching mesh vertices")
    if any(len(v) != 4 or any(type(c) is not int for c in v) or v[3] <= 0 for v in first + second):
        raise ValueError("requires integer homogeneous coordinates entirely in front of the camera")
    triangles = pair["pre_cull_mesh"]["triangles"]
    if not triangles or any(len(t) != 3 or any(type(i) is not int or not 0 <= i < len(first)
                                               for i in t) for t in triangles):
        raise ValueError("invalid source mesh topology")
    if any(e["source_triangle_count"] != len(triangles) for e in (a, b)):
        raise ValueError("source triangle counts disagree with supplied topology")
    start, end = a["vi_retrace_cycle"], b["vi_retrace_cycle"]
    if not isinstance(start, int) or not isinstance(end, int) or start >= end:
        raise ValueError("invalid retrace interval")

    def sample(cycle):
        weight = Fraction(cycle - start, end - start)
        vertices = projected_pose(first, second, weight)
        encoded = json.dumps(vertices, separators=(",", ":")).encode()
        return {"cycle": str(cycle), "weight": str(weight),
                "projected_xyz_sha256": hashlib.sha256(encoded).hexdigest()}

    if any(t < start or t > end for t in observed_ticks) or any(
        a >= b for a, b in zip(observed_ticks, observed_ticks[1:])
    ):
        raise ValueError("observed display ticks must increase within the source interval")
    return {"scope": "projected mesh sampling from supplied endpoints",
            "cycles": [start, end], "display_origin_cycle": origin,
            "vertices": len(first), "triangles": len(triangles),
            "endpoints": [sample(start), sample(end)],
            "observed_samples": [sample(t) for t in observed_ticks],
            "refresh_samples": {str(rate): [sample(t) for t in display_ticks(start, end, rate, origin)]
                                for rate in rates}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("clip_pair", type=Path)
    parser.add_argument("--hz", nargs="+", default=["60", "120"], help="integer or fraction, e.g. 60000/1001")
    parser.add_argument("--origin-cycle", type=int, default=0,
                        help="display clock epoch in guest CPU cycles, shared across source pairs")
    parser.add_argument("--at-cycle", type=int, nargs="+", default=[],
                        help="additional irregular display times mapped to the source CPU clock")
    args = parser.parse_args()
    try:
        rates = [Fraction(v) for v in args.hz]
        capture = args.clip_pair.read_bytes()
        result = measure(json.loads(capture), rates, args.origin_cycle, args.at_cycle)
        result["clip_pair_sha256"] = hashlib.sha256(capture).hexdigest()
        print(json.dumps(result, indent=2, sort_keys=True))
    except (ValueError, OSError, KeyError, TypeError, ZeroDivisionError) as exc:
        parser.exit(1, f"motion sampling: {exc}\n")


if __name__ == "__main__":
    sys.exit(main())
