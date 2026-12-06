#!/usr/bin/env python3
"""Run a linked NWXE shell twice into a fresh private directory and check the same match pose."""

import argparse
import importlib.util
import json
import mmap
import os
from pathlib import Path
import plistlib
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
CHECK = Path(__file__).with_name("check-wm2000-widescreen.py")
spec = importlib.util.spec_from_file_location("wm2000_gate", CHECK)
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


def bundle_inputs(app):
    app = app.resolve(strict=True)
    contents = app / "Contents"
    try:
        with (contents / "Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
    except (OSError, plistlib.InvalidFileException) as error:
        raise ValueError(f"cannot read fn64 game bundle Info.plist at {app}") from error
    if (not isinstance(info, dict) or info.get("CFBundlePackageType") != "APPL"
            or info.get("CFBundleExecutable") != "Launch"
            or info.get("CFBundleIdentifier") != f"org.fn64.game.{gate.NWXE_SHA256}"):
        raise ValueError(f"expected an fn64 game bundle for the original NWXE ROM: {app}")
    name = info.get("FN64ROMFile")
    if not isinstance(name, str) or not name or name in (".", "..") or Path(name).name != name:
        raise ValueError(f"invalid FN64ROMFile basename in {app}")
    files = {"shell": contents / "MacOS/GameRuntime", "rom": contents / "Resources/rom" / name,
             "boot_context": contents / "Resources/boot-context.json"}
    for key, file in files.items():
        resolved = file.resolve(strict=True)
        if not resolved.is_relative_to(app) or not resolved.is_file():
            raise ValueError(f"invalid {key} resource in {app}: {file}")
        files[key] = resolved
    if not os.access(files["shell"], os.X_OK):
        raise ValueError(f"GameRuntime is not executable in {app}")
    return files


def require_capture_support(shell):
    # Earlier shells ignore this diagnostic environment variable and would open a normal play session.
    with shell.open("rb") as stream:
        if os.fstat(stream.fileno()).st_size:
            with mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as image:
                if image.find(b"FN64_WM2000_CAPTURE_DIR") >= 0:
                    return
    raise ValueError(f"linked runtime predates offscreen match capture: {shell}")


def field_rows(directory):
    with (directory / "fields.jsonl").open() as stream:
        return [json.loads(line) for line in stream]


def match_key(row):
    return row["read"], row["swaps"], row["origin"], row["following_128_bytes"]


def geometry(row):
    try:
        return gate.model_vertices(row)
    except gate.EvidenceError:
        return None


def select_pair(directory, baseline=None):
    if baseline is not None:
        selected = {}
        for side, mode in (("old", "4x3"), ("new", "16x9")):
            reference = baseline[side]
            if reference.get("mode") != mode:
                raise ValueError(f"baseline {side} field must identify the {mode} run")
            key = match_key(reference)
            model = gate.model_vertices(reference)
            for row in field_rows(directory / mode):
                if match_key(row) == key and geometry(row) == model:
                    selected[side] = dict(row, mode=mode)
                    break
            else:
                raise ValueError(f"{mode} did not reproduce baseline read {key[0]}, swap {key[1]}, "
                                 f"VI origin {key[2]:#x}, camera state and submitted model vertices")
        return selected
    # Select by controller, guest camera state, and model vertices before consulting any pixels.
    wides = {}
    for row in field_rows(directory / "16x9"):
        wides.setdefault(match_key(row), []).append(row)
    for original in field_rows(directory / "4x3"):
        model = geometry(original)
        if model is None:
            continue
        for wide in wides.get(match_key(original), ()):
            if model == geometry(wide):
                return {"old": dict(original, mode="4x3"), "new": dict(wide, mode="16x9")}
    raise ValueError("no same-read, same-swap native scene with matching model vertex payloads")


def record_inputs(directory, receipt, paths, expected, boundary):
    observed = {key: gate.file_hash(path) for key, path in paths.items()}
    receipt[boundary] = observed
    (directory / "inputs.json").write_text(json.dumps(receipt, indent=2) + "\n")
    changed = [key for key in paths if observed[key] != expected[key]]
    if changed:
        raise ValueError(f"inputs changed {boundary} {receipt['mode']} run: {', '.join(changed)}")


def prune_fields(root, selected, report):
    enhanced = report.get("render_geometry", {}).get("first_complete_fields", {})
    for row in selected.values():
        mode = row["mode"]
        retained = {row["tag"]}
        if mode in enhanced:
            retained.add(enhanced[mode]["field"])
        for field in (root / mode).iterdir():
            if (field.suffix in (".rgba", ".rgba16le") and field.stem != "geometry"
                    and field.stem not in retained):
                field.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, help="installed native NWXE game bundle made by fn64")
    parser.add_argument("--shell", type=Path, help="path to the native profile-linked NWXE executable")
    parser.add_argument("--rom", type=Path)
    parser.add_argument("--boot-context", type=Path)
    parser.add_argument("--controller-replay", type=Path, default=ROOT / "docs/tools/wm2000-controller-match.schedule")
    parser.add_argument("--out", required=True, type=Path, help="new private output directory outside the repository")
    parser.add_argument("--keep-all-fields", action="store_true", help="retain every captured pixel field after success")
    parser.add_argument("--render-scale", choices=("1x", "2x", "4x"),
                        help="request the native player's geometry scale and grade its first complete field")
    grading = parser.add_mutually_exclusive_group()
    grading.add_argument("--baseline", type=Path, help="reproduce the exact pose of an earlier full pair.json")
    grading.add_argument("--camera-only", action="store_true", help="check scene geometry without grading HUD bounds")
    args = parser.parse_args()
    try:
        baseline_path = args.baseline.resolve(strict=True) if args.baseline else None
        baseline_bytes = baseline_path.read_bytes() if baseline_path else None
        baseline = json.loads(baseline_bytes) if baseline_bytes is not None else None
        if baseline_path and (not isinstance(baseline, dict) or
                              any(not isinstance(baseline.get(k), dict) for k in ("old", "new"))):
            raise ValueError("baseline must contain the old and new native field records")
        out = args.out.resolve()
        if out.is_relative_to(ROOT):
            raise ValueError("choose an output directory outside the checkout")
        explicit = {key: getattr(args, key) for key in ("shell", "rom", "boot_context")}
        if args.app is not None:
            if any(explicit.values()):
                parser.error("use --app alone or supply --shell, --rom and --boot-context together")
            paths = bundle_inputs(args.app)
        else:
            if not all(explicit.values()):
                parser.error("supply --app or all of --shell, --rom and --boot-context")
            paths = {key: path.resolve(strict=True) for key, path in explicit.items()}
        paths["controller_replay"] = args.controller_replay.resolve(strict=True)
        require_capture_support(paths["shell"])
        hashes = {name: gate.file_hash(path) for name, path in paths.items()}
        if hashes["rom"] != gate.NWXE_SHA256:
            raise ValueError("original NWXE ROM SHA-256 mismatch")
        out.mkdir(mode=0o700, parents=True, exist_ok=False)
        inputs = {key: {"path": str(path), "sha256": hashes[key]} for key, path in paths.items()}
        (out / "inputs.json").write_text(json.dumps(inputs, indent=2) + "\n")
        for mode, camera in (("4x3", "original"), ("16x9", "widescreen")):
            target = out / mode
            target.mkdir(mode=0o700)
            env = {k: v for k, v in os.environ.items() if not k.startswith("FN64_")}
            env.update(FN64_ABSENT_N64DD="1", FN64_WM2000_CAPTURE_DIR=str(target))
            receipt = {"schema": "fn64.wm2000-capture-inputs.v1", "mode": mode, "inputs": inputs}
            if args.render_scale:
                receipt["render_scale"] = args.render_scale
            record_inputs(target, receipt, paths, hashes, "before")
            (target / "inputs.log").write_text("".join(f"{path}: OK\n" for path in paths.values()))
            try:
                with (target / "run.log").open("xb") as log:
                    subprocess.run([str(paths["shell"]), "--rom", str(paths["rom"]), "--boot-context",
                                    str(paths["boot_context"]), "--recomp", "rs", "--render", "wgpu", "--no-audio",
                                    "--controller-replay", str(paths["controller_replay"]), "--camera", camera,
                                    *(["--render-scale", args.render_scale] if args.render_scale else [])],
                                   cwd=target, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=300, env=env)
            finally:
                record_inputs(target, receipt, paths, hashes, "after")
        pair = out / "pair.json"
        selected = select_pair(out, baseline)
        pair.write_text(json.dumps(selected, indent=2) + "\n")
        command = [sys.executable, str(CHECK), str(pair)]
        if args.render_scale:
            command.extend(["--render-scale", args.render_scale])
        if baseline_path:
            if baseline_path.read_bytes() != baseline_bytes:
                raise ValueError("baseline pair.json changed during capture")
            command.extend(["--baseline", str(baseline_path)])
        if args.camera_only:
            command.append("--camera-only")
        checked = subprocess.run(command, check=True, capture_output=True, text=True)
        (out / "verified.json").write_text(checked.stdout)
        report = json.loads(checked.stdout)
        if not args.keep_all_fields:
            prune_fields(out, selected, report)
        print(f"Verified {report['scope']} at controller read {report['read']}, swap {report['swap']}. "
              f"Evidence in {out}")
        if 'render_geometry' in report:
            match = report['render_geometry']['same_guest_pose']
            print(f"Verified {args.render_scale} geometry in both modes. "
                  + ("Both first complete fields share a pose." if match else
                     "Each first complete field matched its own native checkpoint."))
    except subprocess.CalledProcessError as error:
        parser.exit(error.returncode if error.returncode > 0 else 1,
                    f"native capture failed: {error.stderr or error}; see {args.out}/\n")
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        parser.exit(1, f"native capture failed: {error}\n")


if __name__ == "__main__":
    main()
