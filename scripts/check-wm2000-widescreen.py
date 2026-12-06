#!/usr/bin/env python3
"""Verify a matched pair of linked WM2000 match captures, without running the game."""

import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import struct
import sys


NWXE_SHA256 = "cbd44033868d3747241f5028206056e64836d744c756b5c39dc7b3a446e8ce5b"
SHA256 = re.compile(r"[0-9a-f]{64}")
# 480 lines at equal display height. The central 640 columns are the 4:3 field.
DISPLAY_WIDTH, DISPLAY_HEIGHT, ORIGINAL_WIDTH = 854, 480, 640


class EvidenceError(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise EvidenceError(message)


def file_hash(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def native_inputs(directory, mode, rom, route):
    receipt = json.loads((directory / "inputs.json").read_text())
    require(receipt.get("schema") == "fn64.wm2000-capture-inputs.v1" and receipt.get("mode") == mode,
            f"{mode}: missing native capture input receipt")
    inputs = receipt["inputs"]
    hashes = {key: inputs[key]["sha256"] for key in ("shell", "rom", "boot_context", "controller_replay")}
    require(all(SHA256.fullmatch(digest) for digest in hashes.values())
            and hashes == receipt.get("before") == receipt.get("after"),
            f"{mode}: native inputs changed during capture")
    require(inputs["rom"]["path"] == str(rom) and hashes["rom"] == NWXE_SHA256,
            f"{mode}: original NWXE ROM does not match the native receipt")
    require(inputs["controller_replay"]["path"] == route[1] and hashes["controller_replay"] == route[2],
            f"{mode}: controller schedule does not match the native receipt")
    return hashes


def native_run(directory, mode, full):
    """Check against the executed shell's records independently of the pair selector."""
    log = (directory / "run.log").read_text()
    for line in (r"\[fn64-stack\] recompiler\s+: rs \(fn64-cpu-runtime\)",
                 r"\[fn64-stack\] game\s+: linked", r"\[fn64-stack\] renderer\s+: wgpu",
                 r"\[fn64-exit-diagnostic\] path=\S+ threads=\d+ .*"):
        require(re.search("^" + line + "$", log, re.M), f"{directory}: missing linked fn64 run evidence: {line}")
    rom = re.search(r"^\[fn64-shell\] loading ROM from (.+)$", log, re.M)
    route = re.search(r"^\[fn64-route\] schedule=(.+) sha256=([0-9a-f]{64}) phases=", log, re.M)
    require(rom and route, f"{directory}: missing ROM or controller schedule identity")
    path = Path(rom[1])
    require(str(path) + ": OK" in (directory / "inputs.log").read_text().splitlines(),
            f"{directory}: native input check did not verify the booted ROM")
    require(file_hash(Path(route[1])) == route[2], f"{directory}: controller schedule digest changed")
    if full:
        require(re.search(r"^\[fn64-exit-diagnostic\] path=wm2000-field-capture ", log, re.M),
                f"{mode}: missing ordinary shell capture completion")
        return path, native_inputs(directory, mode, path, route)
    return path, {"controller_replay": route[2]}


def capture(root, chosen, mode, full):
    require(chosen.get("mode") == mode, f"expected native {mode} capture")
    directory = root / mode
    tag = chosen["tag"]
    require(isinstance(tag, str) and re.fullmatch(r"\d+-\d+-\d+", tag), "invalid field tag")
    with (directory / "fields.jsonl").open() as stream:
        rows = [row for line in stream if (row := json.loads(line)).get("tag") == tag]
    require(len(rows) == 1, f"{mode}: selected field must occur once in the native field log")
    row = rows[0]
    require(all(row.get(k) == v for k, v in chosen.items() if k != "mode"),
            f"{mode}: pair descriptor disagrees with the native field log")
    require(tag == f"{row['read']}-{row['swaps']}-{row['pump']}" and row["generation"] > 0
            and row["tick"] > 0 and row["origin"] in (0x38FBC0, 0x3C7FC0),
            f"{mode}: invalid guest field identity")
    require((row["width"], row["height"]) == (640, 237),
            f"{mode}: expected a native 640x237 post-VI match field")
    pixels = (directory / (tag + ".rgba")).read_bytes()
    require(len(pixels) == 640 * 237 * 4, f"{mode}: truncated or oversized post-VI field")
    raw = (directory / (tag + ".rgba16le")).read_bytes()
    require(len(raw) == 480 * 237 * 2, f"{mode}: invalid guest VI source length")
    for key, data in (("rgba_sha256", pixels), ("rgba16le_sha256", raw)):
        if full or key in row:
            require(row.get(key) == hashlib.sha256(data).hexdigest(), f"{mode}: native {key} differs")
    error = samples = 0
    for y in range(1, 237, 4):
        for x in range(1, 640, 4):
            source_x = (2 * x + 1) * 480 // (2 * 640)
            # RDRAM's 32-bit native storage reverses the two logical halfwords.
            offset = 2 * ((y * 480 + source_x) ^ 1)
            word = struct.unpack_from("<H", raw, offset)[0]
            rgb5 = [(word >> shift) & 31 for shift in (11, 6, 1)]
            src = [(v << 3) | (v >> 2) for v in rgb5]
            delivered = 4 * (y * 640 + x)
            error += difference(src, pixels[delivered:delivered + 3])
            samples += 3
    require(error / samples < 12, f"{mode}: delivered pixels disagree with guest VI source")
    if full or "display_aspect" in row:
        expected = "Original" if mode == "4x3" else "Widescreen"
        require(row.get("display_aspect") == expected, f"{mode}: wrong delivered camera aspect")
    if full:
        require(row.get("requested_mode") == mode and row.get("match_active") is True,
                f"{mode}: missing active match or wrong requested camera")
    rom, inputs = native_run(directory, mode, full)
    return row, pixels, rom, inputs


def model_vertices(row):
    geometry = sorted((task["direct_vtx_loads"], task["direct_vtx_sha"])
                      for task in row["task_geometry"] if task and task["direct_vtx_loads"] > 0)
    require(geometry and all(SHA256.fullmatch(digest) for _, digest in geometry)
            and max(n for n, _ in geometry) > 5, "missing submitted model vertex data")
    return geometry


def check_pair(original, wide):
    require((original["read"], original["swaps"]) == (wide["read"], wide["swaps"]),
            "controller read or VI swap differs")
    require(original["origin"] == wide["origin"], "VI framebuffer bank differs")
    require(model_vertices(original) == model_vertices(wide), "submitted model vertex geometry differs")
    require(original["following_128_bytes"] == wide["following_128_bytes"]
            and SHA256.fullmatch(original["following_128_bytes"]), "adjacent camera state differs")
    old, new = original["matrix"], wide["matrix"]
    require(len(old) == len(new) == 16 and old[1:] == new[1:], "projection changed outside M00")
    def f32(word):
        return struct.unpack(">f", struct.pack(">I", word))[0]
    start, end, vertical = f32(old[0]), f32(new[0]), f32(old[5])
    require(all(math.isfinite(x) and x > 0 for x in (start, end, vertical))
            and math.isclose(start, vertical * 0.75, rel_tol=2e-7)
            and math.isclose(end, start * 0.75, rel_tol=2e-7),
            "projection must change from 4:3 to 16:9 by multiplying only M00 by 0.75")


def sample(field, x, y, width, height, scale=1):
    sx = (2 * x + 1) * 640 * scale // (2 * width)
    sy = (2 * y + 1) * 237 * scale // (2 * height)
    offset = 4 * (sy * 640 * scale + sx)
    return field[offset:offset + 3]


def difference(left, right):
    return sum(abs(a - b) for a, b in zip(left, right))


def camera_image(original, wide, scale=1):
    # At equal height the center retains its subjects. A horizontal stretch
    # instead preserves their relative positions across the whole viewport.
    center_error = stretch_error = count = 0
    for y in range(10, 200, 2):
        for x in range(7, 313, 2):
            old = sample(original, x, y, 320, 240, scale)
            center_error += difference(old, sample(wide, x + 53, y, 426, 240, scale))
            stretch_error += difference(old, sample(wide, x, y, 320, 240, scale))
            count += 3
    center, stretch = center_error / count, stretch_error / count
    require(center <= 12 and center + 5 < stretch * 0.65,
            f"scene center fails equal-height alignment: centered MAE {center:.2f}, stretch MAE {stretch:.2f}")
    sides = {}
    for name, start, boundary in (("left", 0, 53), ("right", 373, 373)):
        lit = mirror_error = extent_error = tile_error = samples = 0
        for y in range(12, 199, 2):
            for x in range(start, start + 53, 2):
                side = sample(wide, x, y, 426, 240, scale)
                lit += max(side) > 60
                mirror_error += difference(side, sample(wide, 2 * boundary - 1 - x, y, 426, 240, scale))
                extent_error += difference(side, sample(wide, boundary if start == 0 else boundary - 1,
                                                        y, 426, 240, scale))
                tile_error += difference(side, sample(wide, x + (53 if start == 0 else -53), y, 426, 240, scale))
                samples += 1
        sides[name] = round(lit / samples, 3)
        require(lit / samples > 0.05 and min(mirror_error, extent_error, tile_error) / (3 * samples) > 6,
                f"{name} side lacks distinct arena content")
    return {"center_mae": round(center, 3), "stretch_mae": round(stretch, 3), "lit_side_fraction": sides}


def hud_masks(field, width, scale=1):
    def green(r, g, b):
        return g > 155 and r < 179 and b < 99 and g > r * 1.5
    def white(r, g, b):
        return r > 165 and g > 165 and b > 150 and abs(r - g) < 33 and abs(g - b) < 42
    masks = {}
    pad = (DISPLAY_WIDTH - width) // 2
    for name, mask, rect in (("left health", green, (0, 414, 360, 436)),
                             ("right health", green, (485, 414, 854, 436)),
                             ("clock", white, (351, 417, 506, 454))):
        left, top, right, bottom = rect
        points = {(x, y) for y in range(top, bottom)
                  for x in range(max(left, pad), min(right, pad + width))
                  if mask(*sample(field, x - pad, y, width, DISPLAY_HEIGHT, scale))}
        require(len(points) >= 100, f"HUD: missing {name}")
        masks[name] = points
    return masks


def check_hud(original, wide, scale=1):
    old, new = hud_masks(original, ORIGINAL_WIDTH, scale), hud_masks(wide, DISPLAY_WIDTH, scale)
    def bounds(points):
        xs, ys = zip(*points)
        return min(xs), min(ys), max(xs), max(ys)
    failures = []
    for name, original_mask in old.items():
        original_box, wide_box = bounds(original_mask), bounds(new[name])
        if max(abs(a - b) for a, b in zip(original_box, wide_box)) > 3:
            failures.append(f"{name} geometry differs at equal height: {original_box} vs {wide_box}")
            continue
        # Window scaling and the game's integer edge positions can shift a glyph by a pixel.
        best = max(sum((x+dx, y+dy) in new[name] for x, y in original_mask)
                   for dx in range(-2, 3) for dy in range(-2, 3))
        if best / (len(original_mask) + len(new[name]) - best) < 0.65:
            failures.append(f"{name} pixel mask differs")
    require(not failures, "HUD: " + "\n  ".join(failures))
    return {name: bounds(points) for name, points in new.items()}


def subpixel_detail(native, enhanced, width, height, scale):
    """Check each native pixel against its complete block of enhanced samples."""
    require(scale in (2, 4) and len(native) == width * height * 4
            and len(enhanced) == len(native) * scale * scale, "wrong enhanced field size")
    # Use word views for fast equality. Shifts below select bytes in RGBA order on either host endian.
    native = memoryview(native).cast("I")
    enhanced = memoryview(enhanced).cast("I")
    shifts = (0, 8, 16, 24) if sys.byteorder == "little" else (24, 16, 8, 0)
    stride = width * scale
    count = scale * scale
    varied = max_sum_error = material_edge_cells = 0
    for y in range(height):
        row = y * width
        start = y * scale * stride
        phases = [enhanced[start + dy * stride + dx:start + (dy + 1) * stride:scale]
                  for dy in range(scale) for dx in range(scale)]
        for x, block in enumerate(zip(*phases)):
            base = native[row + x]
            if block.count(base) == count:
                continue
            if block.count(block[0]) != count:
                varied += 1
            require(all(((p ^ base) >> shifts[3]) & 255 == 0 for p in block),
                    f"enhanced alpha differs from native at ({x},{y})")
            neighbors = [native[ny * width + nx]
                         for ny in range(max(y-1, 0), min(y+2, height))
                         for nx in range(max(x-1, 0), min(x+2, width))]
            cell_error = 0
            contrast = 0
            for shift in shifts[:3]:
                values = [(p >> shift) & 255 for p in block]
                center = (base >> shift) & 255
                error = abs(sum(values) - count * center)
                cell_error = max(cell_error, error)
                channel = [(p >> shift) & 255 for p in neighbors]
                low, high = min(channel), max(channel)
                contrast = max(contrast, high - low)
                if values.count(center) != count:
                    require(min(values) >= low and max(values) <= high,
                            f"enhanced detail outside native color neighborhood at ({x},{y})")
            max_sum_error = max(max_sum_error, cell_error)
            if 2 * cell_error > count:
                rgb_mask = 0xffffffff ^ (255 << shifts[3])
                palette = {p & rgb_mask for p in neighbors}
                require(contrast >= 33 and all((p & rgb_mask) in palette for p in block),
                        f"enhanced cell average changed outside observed edge material colors at ({x},{y})")
                material_edge_cells += 1
    # Reject a replicated field with a token change. At this title's 640x237
    # match checkpoint, one percent requires detail in 1,517 native pixels.
    require(100 * varied >= width * height, "insufficient non-flat subpixel footprints (nearest resize or token detail)")
    return {"native_pixels": width * height, "nonflat_pixels": varied,
            "max_cell_mean_error": max_sum_error / count, "material_edge_cells": material_edge_cells}


def rope_edge(pixels, scale, threshold):
    """Fit the outer red rope in the locked 00:02 widescreen field, in native pixels."""
    left, centers = [], []
    for row in range(93 * scale, 116 * scale):
        previous = start = None
        for x in range(181 * scale, 220 * scale):
            offset = 4 * (row * 640 * scale + x)
            chroma = pixels[offset] - pixels[offset + 1]
            if previous is not None:
                if start is None and previous < threshold <= chroma:
                    start = (x - 0.5 + (threshold - previous) / (chroma - previous)) / scale
                elif start is not None and previous >= threshold > chroma:
                    end = (x - 0.5 + (threshold - previous) / (chroma - previous)) / scale
                    left.append(start)
                    centers.append((start + end) / 2)
                    break
            previous = chroma
        else:
            raise EvidenceError("outer ring rope missing in a measured scanline")
    yy = [(i + 0.5 - len(left) / 2) / scale for i in range(len(left))]
    def fit(edges):
        mid = sum(edges) / len(edges)
        slope = sum(y * (x - mid) for x, y in zip(edges, yy)) / sum(y*y for y in yy)
        return mid, slope
    x, slope = fit(left)
    residual = math.sqrt(sum((v - x - slope*y)**2 for v, y in zip(left, yy)) / len(left))
    mid, slope = fit(centers)
    return mid, slope, residual


def check_rope(native, enhanced, scale):
    measurements = []
    for threshold in (18, 24, 30):
        x, slope, before = rope_edge(native, 1, threshold)
        xx, ss, after = rope_edge(enhanced, scale, threshold)
        require(abs(x - xx) + 11.5 * abs(slope - ss) <= 1, "enhanced ring rope moved")
        max_ratio = {2: 0.80, 4: 0.65}[scale]
        require(after <= before * max_ratio, f"{scale}x ring rope missed its edge improvement budget")
        measurements.append({"red_minus_green": threshold, "native_rms_px": before, "enhanced_rms_px": after})
    return measurements


def enhanced_field(root, mode, scale):
    directory = root / mode
    receipt = json.loads((directory / "geometry.json").read_text())
    require(receipt["scale"] == scale, f"{mode}: wrong reported geometry scale")
    requested = json.loads((directory / "inputs.json").read_text()).get("render_scale")
    require(requested == f"{scale}x", f"{mode}: no evidence the capture requested {scale}x geometry")
    tag = receipt["field"]
    row, native, _, inputs = capture(root, {"mode": mode, "tag": tag}, mode, True)
    require(receipt["origin"] == row["origin"], f"{mode}: geometry VI origin differs from the tagged field")
    width, height = row["width"], row["height"]
    require((receipt["width"], receipt["height"]) == (width * scale, height * scale),
            f"{mode}: wrong geometry extent for the tagged field")
    enhanced = (directory / "geometry.rgba").read_bytes()
    require(hashlib.sha256(enhanced).hexdigest() == receipt["rgba_sha256"],
            f"{mode}: geometry bytes disagree with runtime receipt")
    metrics = subpixel_detail(native, enhanced, width, height, scale)
    if mode == "16x9" and row["rgba_sha256"] == "5538c782741688e0ca12ffd86bfb8e5cb2fa494ac1125e0ef15bb81c5a1b8c92":
        metrics["outer_rope"] = check_rope(native, enhanced, scale)
    info = {**receipt, "controller_read": row["read"], "swap": row["swaps"], "generation": row["generation"],
            "retrace_tick": row["tick"], "native_rgba_sha256": row["rgba_sha256"],
            "native_rgba16le_sha256": row["rgba16le_sha256"], "runtime_sha256": inputs["shell"], **metrics}
    return info, row, enhanced


def check_enhanced(root, scale, camera_only):
    old, original, old_pixels = enhanced_field(root, "4x3", scale)
    new, wide, new_pixels = enhanced_field(root, "16x9", scale)
    require(old["runtime_sha256"] == new["runtime_sha256"], "first geometry fields used different runtimes")
    def pose(row):
        return (row["read"], row["swaps"], row["origin"], row["following_128_bytes"], model_vertices(row))
    try:
        same_pose = pose(original) == pose(wide)
    except EvidenceError:  # An independent field without model loads cannot prove a paired pose.
        same_pose = False
    result = {"scale": scale, "first_complete_fields": {"4x3": old, "16x9": new},
              "same_guest_pose": same_pose}
    if same_pose:
        check_pair(original, wide)
        result["paired_camera"] = camera_image(old_pixels, new_pixels, scale)
        if not camera_only:
            result["paired_HUD"] = check_hud(old_pixels, new_pixels, scale)
    return result


def verify(pair_path, camera_only=False, render_scale=1):
    pair = json.loads(pair_path.read_text())
    old, original, old_rom, old_inputs = capture(pair_path.parent, pair["old"], "4x3", not camera_only)
    new, wide, new_rom, new_inputs = capture(pair_path.parent, pair["new"], "16x9", not camera_only)
    for name, digest in old_inputs.items():
        require(digest == new_inputs[name], f"native {name} differs between cameras")
    require(all(file_hash(p) == NWXE_SHA256 for p in {old_rom, new_rom}), "original NWXE ROM digest differs")
    check_pair(old, new)
    scene = camera_image(original, wide)
    hud = None if camera_only else check_hud(original, wide)
    report = {"scope": "camera-only" if camera_only else "camera-and-HUD", "read": old["read"],
              "swap": old["swaps"], "original": old["tag"], "wide": new["tag"], "camera": scene, "HUD": hud}
    if not camera_only:
        report["inputs"] = old_inputs
        report["fields"] = {mode: {**{key: row[key] for key in ("origin", "matrix", "following_128_bytes",
                                                                "rgba_sha256", "rgba16le_sha256")},
                                   "model_vertices": model_vertices(row)}
                            for mode, row in (("4x3", old), ("16x9", new))}
    if render_scale != 1:
        report["render_geometry"] = check_enhanced(pair_path.parent, render_scale, camera_only)
    return report


def compare_baseline(current, baseline):
    for key in ("rom", "boot_context", "controller_replay"):
        require(current["inputs"][key] == baseline["inputs"][key], f"baseline {key} differs")
    require((current["read"], current["swap"]) == (baseline["read"], baseline["swap"]),
            "baseline game checkpoint differs")
    for mode in ("4x3", "16x9"):
        field, previous = current["fields"][mode], baseline["fields"][mode]
        for key in ("origin", "matrix", "following_128_bytes", "model_vertices"):
            require(field[key] == previous[key], f"{mode}: baseline pose differs at {key}")
        for key, label in (("rgba16le_sha256", "guest VI source"), ("rgba_sha256", "delivered post-VI field")):
            require(field[key] == previous[key], f"{mode}: {label} differs from baseline")
    return {"scope": "byte-identical guest and post-VI fields in both modes", "shell": baseline["inputs"]["shell"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pair", type=Path, help="pair.json beside the native 4x3/ and 16x9/ run directories")
    parser.add_argument("--camera-only", action="store_true", help="verify the expanded scene without the HUD gate")
    parser.add_argument("--baseline", type=Path, help="also require identical fields at a previous native checkpoint")
    parser.add_argument("--render-scale", choices=("1x", "2x", "4x"), default="1x",
                        help="also grade each camera's first completed high-resolution field")
    args = parser.parse_args()
    if args.baseline and args.camera_only:
        parser.error("--baseline requires the full camera and HUD check")
    try:
        result = verify(args.pair, args.camera_only, int(args.render_scale[0]))
        if args.baseline:
            require(args.baseline.resolve() != args.pair.resolve(), "select an independently captured baseline")
            result["baseline"] = compare_baseline(result, verify(args.baseline))
    except (OSError, ValueError, KeyError, TypeError, struct.error) as error:
        parser.exit(1, f"widescreen gate failed: {error}\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
