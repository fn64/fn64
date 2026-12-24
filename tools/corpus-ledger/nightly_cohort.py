"""The nightly `cohort` job: the playable cohorts' automated checks at the night's main sha.

Each ROM of an approved cohort (fn64.corpus-cohort.v1 files in the cohort dir) gets:

- a driven fn64-stage-d run of PLAY_S emulated seconds on the Stage D policy, a snapshot every
  SNAP_S seconds: boots, play_10min (no crash, no cap, every field, no STALL_S window without a
  frame change anywhere in the run) and the audio proxy (audio_correct can fail, never pass: no
  tool logs the guest's AI rate yet);
- a no-input control run of CONTROL_S seconds, snapshots alike: in_game passes when at least
  IN_GAME_SNAPS lit snapshots after the policy's menu phase sit more than DHASH_FAR bits (of 64)
  from every lit snapshot of the control run and of the driven run's menu phase. A heuristic:
  the control holds the title and attract loop, the menu phase the menus;
- the driven run's input replayed for SPEED_FIELDS fields on the perf-aot build (the night's AOT
  K10 at the perf job's preset and run environment; the release dynamic K10 when Stage A refuses
  the ROM). Bare pad arrays provide only diagnostic CPU measurements. Scoring full_speed
  requires a stamped script;
- saves_persist from the play run's save files (`--save-dir`): when the private save-chip table
  (SAVE_CHIPS, sha-keyed, from what each guest was seen to access) names a cartridge device other
  than the one the boot's neutral profile chose, it fails as SAVE_UNDETECTED, since nothing saved
  there persists. Otherwise, when the play run wrote save data, a RELOAD_S run against the same
  files passes the check if it boots with that data and reads it back. A Controller Pak is attached
  only when the table says the cart saves to one.

A failed check carries a signature (check_signatures); ledger impact ranks it by corpus reach.
Rows go to <night>/<job>/cohort.jsonl and the measured fields into the cohort files, not the ledger.
"""
from __future__ import annotations

import concurrent.futures as cf
import json
import os
import re
import shutil
import statistics
import subprocess
import threading
import time
import tomllib
from datetime import datetime, timezone
from pathlib import Path

import impact
import nightly as N
import nightly_perf
import signature

FPS = 60
PLAY_S = 600
CONTROL_S = 300
SNAP_S = 10
STALL_S = 30
CAP_SECS = 3600
SPEED_FIELDS = 9000
IN_GAME_SNAPS = 2
DHASH_FAR = 12
SILENCE_GAP_S = 5
AI_STARVED_S = 2
SPEED_TIMEOUT_S = 1800
NEAR_MISS = 0.95
CHECKS = ("boots", "in_game", "play_10min", "full_speed", "audio_correct", "saves_persist")
TITLE_ONLY = "cohort:in_game:title-menu-only"
SILENCE_GAP = "cohort:audio:silence-gap"
AI_STARVED = "cohort:audio:ai-starved"
# ROM header byte 0x3E, the destination code (n64brew wiki, "ROM Header"): PAL countries run 50 Hz.
PAL_CODES = frozenset("DFHIPSUWXY")
NTSC_CODES = frozenset("7ABCEGJKN")
RELOAD_S = 60
SAVE_UNDETECTED = "harness:save-device-undetected"
SAVE_NOT_READ = "cohort:saves:not-read-back"
SAVE_CHIPS = Path(os.environ.get("FN64_SAVE_CHIPS", N.PM_STATE / "fn64-corpus-audit/save-chips/save-chips.json"))
# save-chips.json save_type -> fn64_runtime::SaveType's Debug name, as fn64-stage-d's run.json save.save_type prints it.
CHIP_DEVICES = {"sram": "SramBanked", "eeprom4k": "Eeprom4k", "eeprom16k": "Eeprom16k", "flash": "FlashRam"}


def utc_now() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


# -- pure checks (tested on synthetic runs) --

def save_chips() -> dict[str, dict]:
    """sha256 -> entry of the private save-chip table; {} when there is none."""
    return json.loads(SAVE_CHIPS.read_text())["carts"] if SAVE_CHIPS.exists() else {}


def wrote_save(save: dict) -> bool:
    return bool(save.get("written_at_end") or (save.get("pak") or {}).get("written_at_end"))


def wrong_device(save: dict, chip: dict | None) -> str | None:
    """The table's device for this cart when the boot chose another one."""
    want = CHIP_DEVICES.get((chip or {}).get("save_type"))
    return want if want and want != save["save_type"] else None


def needs_reload(play: dict, chip: dict | None) -> bool:
    save = play.get("save")
    return bool(save) and wrote_save(save) and wrong_device(save, chip) is None


def saves_check(play: dict, chip: dict | None, reload: dict | None) -> tuple[bool | None, str | None, str]:
    """saves_persist from the play run's `save` record, the cart's save-chip entry and the reload run
    (None when the play run wrote nothing, so none was taken)."""
    save = play.get("save")
    if not save:
        return None, None, "unmeasured: the play run kept no save files (no save record)"
    device = save["save_type"]
    if want := wrong_device(save, chip):
        return False, SAVE_UNDETECTED, (f"the cart saves to {want} ({chip['reason']}); the boot's neutral profile "
                                        f"chose {device}, so nothing it saves persists")
    if not wrote_save(save):
        return None, None, f"unmeasured: the play run wrote no save data to its {device} file or a Controller Pak"
    if reload is None or not reload.get("save"):
        return None, None, "unmeasured: the reload run kept no save record"
    back = reload["save"]
    pak = back.get("pak") or {}
    if back.get("written_at_start") and back.get("reads", 0) > 0:
        return True, None, f"the reload run booted with the play run's {device} data and read it {back['reads']} time(s)"
    if pak.get("written_at_start") and (save.get("pak") or {}).get("written_at_end"):
        return True, None, "the reload run booted with the play run's Controller Pak image"
    return False, SAVE_NOT_READ, (f"the play run wrote save data, but the reload run read none of it "
                                  f"({device}: written at start {back.get('written_at_start')}, reads {back.get('reads', 0)})")


def region_hz(header: bytes) -> tuple[str | None, int | None]:
    """The destination code and VI rate from a ROM's first 64 bytes, in any of the three byte orders."""
    magic = header[:4]
    if magic == b"\x80\x37\x12\x40":
        z64 = header
    elif magic == b"\x37\x80\x40\x12":
        z64 = bytes(b for i in range(0, 64, 2) for b in (header[i + 1], header[i]))
    elif magic == b"\x40\x12\x37\x80":
        z64 = bytes(b for i in range(0, 64, 4) for b in header[i:i + 4][::-1])
    else:
        return None, None
    code = chr(z64[0x3E])
    return code, 50 if code in PAL_CODES else 60 if code in NTSC_CODES else None


def pads_from_holds(holds: list[dict], fields: int) -> list[list[int]]:
    """A K10 field replay ([buttons, stick x, stick y] per field) of the driver's holds."""
    pads = [[0, 0, 0] for _ in range(fields)]
    for h in holds:
        for f in range(max(0, h["from"]), min(fields, h["to"])):
            pads[f] = [h["buttons"], h["stick"][0], h["stick"][1]]
    return pads


def play_check(run: dict, target_fields: int) -> tuple[bool, str | None, str]:
    if crash := run.get("crash"):
        loc = crash.get("location") or ""
        if exit_sig := signature.exit_crash_signature(loc, crash.get("message") or ""):
            return False, exit_sig, f"the run ended {loc} with no panic record"
        texts = [json.dumps(crash)]
        sig = signature.selector_signature(signature.command_signature(signature.panic_signature(
            crash.get("location") or "", crash.get("message") or "", crate_relative=True), texts), texts)
        return False, sig, f"crashed at field {crash.get('field')}"
    if run.get("timed_out"):
        return False, f"timeout:{run.get('cap_kind') or 'wall'}", f"cap reached at field {run.get('vi_fields')}"
    flags = run["trace"]["flags"]
    if len(flags) < target_fields:
        return False, "stage-d:short_run", f"{len(flags)} of {target_fields} fields"
    window, last_change = STALL_S * FPS, -1
    for f, bits in enumerate(flags):
        if bits & 1:
            last_change = f
        elif f - last_change >= window:
            black = not bits & 2
            return False, "stage-d:stalled_black" if black else "stage-d:stalled", \
                f"no frame change for {STALL_S} s from second {(last_change + 1) // FPS}{' (black)' if black else ''}"
    return True, None, f"{len(flags)} fields, no crash, no {STALL_S} s stall"


def own_record(record: Path, role: dict) -> dict:
    """A run of this job: Stage D's own kind of record, for its role, and nothing that ended it early or
    played it but the generic player. Checks read only the trace, which other kinds of run have too."""
    run = json.loads(record.read_text())
    other = ("field_script", "stopped_by_reader", "stopped_at_divergence", "stopped_by")
    # A crash that could not be recorded in full has no trace, so it passes nothing.
    if not isinstance(run, dict) or run.get("schema") != N.STAGE_D_RUN_SCHEMA or any(run.get(k) is not None for k in other) \
            or ("trace" in run and any(run.get(k, "none") != v for k, v in role.items())):
        raise N.NightlyError(f"{'/'.join(record.parts[-3:])} is not a record of this job's own run, so nothing is measured from it")
    return run


def longest_flat(cumulative: list[int], start: int) -> tuple[int, int]:
    """Longest run of seconds from `start` whose counter did not grow, and the second it began."""
    best, at, run = 0, start, 0
    for s in range(max(start, 1), len(cumulative)):
        run = run + 1 if cumulative[s] <= cumulative[s - 1] else 0
        if run > best:
            best, at = run, s - run + 1
    return best, at


def audio_check(run: dict) -> tuple[bool | None, str | None, str]:
    t = run["trace"]
    nonzero, ai = t["audio_nonzero"], t["ai_buffers"]
    if not nonzero or nonzero[-1] == 0:
        return False, "stage-d:audio_silent", "proxy: no nonzero PCM in the whole run"
    first = next(s for s, n in enumerate(nonzero) if n > 0)
    gap, gap_at = longest_flat(nonzero, first + 1)
    first_ai = next((s for s, n in enumerate(ai) if n > 0), len(ai))
    starved, starved_at = longest_flat(ai, first_ai + 1)
    if starved >= AI_STARVED_S:
        return False, AI_STARVED, f"proxy: no AI buffer for {starved} s from second {starved_at}"
    if gap >= SILENCE_GAP_S:
        return False, SILENCE_GAP, f"proxy: no nonzero PCM for {gap} s from second {gap_at}"
    return None, None, (f"proxy: audible from second {first}, longest silence {gap} s, AI fed every second; "
                        "AI rate unmeasured, so no pass; needs a listen")


PANIC_RE = re.compile(r"panicked at (\S+):\n(.+)")


def replay_signature(log: str, rc: int, outcome: str | None) -> str:
    """Why a field replay ended early: its panic, else the signal that killed it, else its outcome or exit."""
    if m := PANIC_RE.search(log):
        return signature.panic_signature(m.group(1), m.group(2))
    if sig_name := signature.build_slot_signal(log, rc=rc):
        return signature.signal_signature(rc, sig_name)
    if rc != 0:
        return f"exit:{rc}"
    return f"perf:replay-{(outcome or 'no-record').replace(' ', '-')}"


def read_record(path: Path) -> dict:
    """A probe record, or {} when the probe died before writing one (it may leave the file empty)."""
    try:
        return json.loads(path.read_text())
    except FileNotFoundError:
        return {}
    except ValueError:
        return {} if not path.read_text().strip() else {"outcome": "an unreadable record"}


def idle_window(frame_hashes: list | None, from_field: int) -> str | None:
    """Why a replay's timing says nothing about the game: under one distinct delivered frame per emulated
    second after the menu phase, the window is an idle or frozen screen. None when it moved."""
    if frame_hashes is None:
        return "the record carries no frame hashes"
    window = frame_hashes[from_field:]
    distinct = len(set(window))
    if distinct < len(window) // FPS:
        return f"{distinct} distinct frame(s) over {len(window)} fields after the menu phase, an idle or frozen screen"
    return None


def near_miss(ok: bool | None, p95: float | None, hz: int | None) -> bool:
    """A passing full_speed whose p95 is within 5% of the VI period: watched, not blocking."""
    return ok is True and p95 is not None and hz is not None and p95 >= NEAR_MISS * 1000 / hz


def hamming(a: int, b: int) -> int:
    return bin(a ^ b).count("1")


def in_game_check(driven: list[tuple[int, int]], cluster: list[int], menu_fields: int
                  ) -> tuple[bool | None, str | None, str]:
    """`driven`: (field, dHash) of the driven run's lit snapshots; `cluster`: dHashes of the control
    run's lit snapshots and of the driven run's menu phase."""
    late = [(f, h) for f, h in driven if f >= menu_fields]
    if not cluster:
        return None, None, "no lit snapshot in the control run or the menu phase: no title cluster"
    if not late:
        return None, None, "no lit snapshot after the menu phase"
    far = [f for f, h in late if min(hamming(h, c) for c in cluster) > DHASH_FAR]
    if len(far) >= IN_GAME_SNAPS:
        return True, None, f"heuristic: {len(far)} of {len(late)} snapshots after second {menu_fields // FPS} left " \
                           f"the title/menu cluster ({len(cluster)} snapshots), first at second {far[0] // FPS}"
    return False, TITLE_ONLY, f"heuristic: {len(far)} of {len(late)} snapshots after second {menu_fields // FPS} " \
                              f"left the title/menu cluster"


def speed_check(cpu_ns: list[int], from_field: int, hz: int) -> tuple[bool, float, float, str]:
    """Full speed: the p95 of AOT ms/VI (emulation-thread CPU per field) under one VI period, 1000/60 or
    1000/50 ms. Also the VI rate that p95 sustains, as a percentage of `hz`."""
    ms = sorted(ns / 1e6 for ns in cpu_ns[from_field:] if ns > 0)
    if not ms:
        raise ValueError("no timed field after the menu phase")
    p95 = ms[min(len(ms) - 1, round(0.95 * (len(ms) - 1)))]
    budget = 1000 / hz
    return p95 < budget, round(p95, 3), round(100 * budget / p95, 1), \
        f"p95 {p95:.2f} ms/VI (mean {statistics.mean(ms):.2f}) against {budget:.2f} ms at {hz} Hz over {len(ms)} fields"


# -- the job --

class CohortJob:
    def __init__(self, night: "N.Night", job: dict):
        self.night, self.job = night, job
        self.perf = nightly_perf.PerfJob(night, job)
        self.jdir = N.private_dir(night.dir / job["id"])
        self.rows = self.jdir / "cohort.jsonl"
        self.parallel = int(job.get("parallel", 2))
        self.cohort_dir = N.COHORT_DIR
        self.ffmpeg = os.environ.get("FN64_STAGE_D_FFMPEG") or shutil.which("ffmpeg")
        if not self.ffmpeg:
            raise N.NightlyError(f"{job['id']}: snapshots need ffmpeg (set FN64_STAGE_D_FFMPEG)")

    def dhash(self, png: Path) -> int:
        p = subprocess.run([self.ffmpeg, "-v", "error", "-i", str(png), "-vf", "scale=9:8:flags=area,format=gray",
                            "-f", "rawvideo", "-"], capture_output=True, timeout=60)
        if p.returncode or len(p.stdout) != 72:
            raise N.NightlyError(f"{self.job['id']}: ffmpeg could not read {png}: {p.stderr.decode(errors='replace')[-200:]}")
        px = p.stdout
        return sum(1 << (r * 8 + c) for r in range(8) for c in range(8) if px[r * 9 + c] > px[r * 9 + c + 1])

    def lit_snaps(self, out: Path, run: dict) -> list[tuple[int, int]]:
        flags = run.get("trace", {}).get("flags", [])
        snaps = []
        for png in sorted(out.glob("snap-*.png")):
            field = int(png.stem.split("-")[1])
            if field < len(flags) and flags[field] & 2:
                snaps.append((field, self.dhash(png)))
        return snaps

    def capture(self, stage_d: Path, policy: Path, rom: Path, out: Path, seconds: int, muted: bool, src: Path,
                extra: list = ()) -> dict:
        record = out / "run.json"
        role = {"target_fields": seconds * FPS, "mute_from": 0 if muted else None}
        if record.exists():
            return own_record(record, role)
        N.private_dir(out)
        cmd = [stage_d, "--rom", rom, "--out-dir", out, "--policy", policy, "--seconds", str(seconds),
               "--timeout-secs", str(CAP_SECS), "--snap-every-s", str(SNAP_S), "--ffmpeg", self.ffmpeg]
        if muted:
            cmd += ["--mute-from-s", "0"]
        cmd += list(extra)
        self.night.admit()
        slotted = self.perf.slotted("run", f"cohort-{out.parent.name}-{out.name}", cmd, src)
        with (out / "stderr.log").open("wb") as err:
            try:
                rc = subprocess.run(slotted, stdout=subprocess.DEVNULL, stderr=err,
                                    timeout=CAP_SECS * 4 + nightly_perf.SLOT_WAIT_S).returncode
            except subprocess.TimeoutExpired:
                rc = "wall_timeout"
        if record.exists():
            return own_record(record, role)
        if rc == "wall_timeout":
            run = {"timed_out": True, "cap_kind": "wall", "crash": None, "trace": {"flags": []}}
        else:
            tail = (out / "stderr.log").read_text(errors="replace").replace(str(rom), "<rom>").strip().splitlines()[-3:]
            run = {"crash": {"location": f"exit:{rc}", "message": " | ".join(tail), "field": None}, "trace": {"flags": []}}
        run = {"schema": N.STAGE_D_RUN_SCHEMA} | role | run
        N.write_json(record, run)
        return run

    def replay(self, binary: Path, rom: Path, pads: Path, record: Path, label: str, src: Path
               ) -> tuple[dict, str | None, str]:
        """One field replay of the play run's input: its record, its failure signature (None when it
        completed every field) and how it ended."""
        record.unlink(missing_ok=True)
        self.night.admit()
        cmd = self.perf.slotted("run", label, [binary, "--rom", rom, "--fields", str(SPEED_FIELDS),
                                               "--timeout-secs", str(SPEED_TIMEOUT_S), "--field-replay", pads,
                                               "--record", record], src)
        p = subprocess.run(cmd, env=nightly_perf.clean_env(**nightly_perf.RUN_ENV), capture_output=True, text=True,
                           errors="replace", timeout=SPEED_TIMEOUT_S + 120 + nightly_perf.SLOT_WAIT_S)
        log = (p.stdout + p.stderr).replace(str(rom), "<rom>")
        record.with_suffix(".log").write_text(log)
        r = read_record(record)
        cpu = r.get("field_cpu_ns") or []
        if p.returncode == 0 and r.get("outcome") == "completed" and len(cpu) == SPEED_FIELDS:
            return r, None, "completed"
        m = N.BUILD_SLOT_SIGNAL_RE.search(log)
        how = f"{m.group(1)}, exit {p.returncode}" if m else f"exit {p.returncode}"
        return r, replay_signature(log, p.returncode, r.get("outcome")), \
            f"ended {r.get('outcome') or 'without a record'} ({how}) after {len(cpu)} fields"

    def speed(self, entry: dict, rom: Path, run: dict, hz: int, tools, src: Path
              ) -> tuple[bool | None, float | None, float | None, str, str | None]:
        """full_speed on the AOT build, else (Stage A refused the ROM) the release dynamic K10. A failed AOT
        replay is retried on the dynamic K10 with the same input: only AOT failing is `aot-replay:<sig>`,
        both failing is the dynamic replay's own signature."""
        sha12 = entry["sha256"][:12]
        d = N.private_dir(self.jdir / sha12 / "speed")
        pads = d / "pads.json"
        pads.write_text(json.dumps(pads_from_holds(run["trace"].get("holds", []), SPEED_FIELDS)))
        discover, k10_msgs = tools()
        case = {"rank": f"cohort-{sha12}"}
        b = self.perf.build(case, rom, discover, k10_msgs, src)
        dynamic = self.night.binary("k10-probe")
        menu = int(self.menu_s * FPS)

        def measured(r: dict, path: str):
            if (idle := idle_window(r.get("frame_hashes"), menu)) is not None:
                return None, None, None, f"unmeasured: {idle} in the {path} replay", None
            ok, p95, pct, text = speed_check(r["field_cpu_ns"], menu, hz)
            return ok, p95, pct, f"{text}, {path}, the play run's input replayed", impact.SLOW if ok is False else None

        if b["status"] != "built":
            r, sig, how = self.replay(dynamic, rom, pads, d / "record.json", f"cohort-speed-{sha12}", src)
            path = "release dynamic K10"
            if sig is not None:
                return False, None, None, f"the {path} replay (Stage A refused the ROM) {how}: {sig}", sig
            _, _, _, text, _ = measured(r, path)
            return None, None, None, f"unmeasured: Stage A refuses the ROM, so its AOT speed is unknown " \
                                     f"(the refusal is its blocker); {text}", None
        aot = self.perf.work / "bin" / self.night.sha[:12] / case["rank"]
        r, sig, how = self.replay(aot, rom, pads, d / "record.json", f"cohort-speed-{sha12}", src)
        if sig is None:
            return measured(r, f"AOT {self.perf.preset}")
        dr, dsig, dhow = self.replay(dynamic, rom, pads, d / "dynamic-record.json", f"cohort-speed-dyn-{sha12}", src)
        aot_text = f"the AOT {self.perf.preset} replay {how}: {sig}"
        if dsig is None:
            _, _, _, dtext, _ = measured(dr, "release dynamic K10")
            return False, None, None, f"{aot_text}; the release dynamic K10 replay of the same input completes ({dtext})", \
                f"aot-replay:{sig}"
        return False, None, None, f"{aot_text}; the release dynamic K10 replay {dhow} too: {dsig}", dsig

    def measure(self, entry: dict, stage_d: Path, policy: Path, tools, src: Path) -> dict:
        rom = Path(entry["path"])
        rdir = N.private_dir(self.jdir / entry["sha256"][:12])
        checks, evidence, sigs, basis = {}, {}, {}, {}

        def put(check: str, ok, sig, text: str) -> None:
            checks[check], evidence[check] = ok, text
            if ok is False and sig:
                sigs[check] = sig

        chip = save_chips().get(entry["sha256"])
        saves = ["--save-dir", N.private_dir(rdir / "saves")] + (["--controller-pak"] if (chip or {}).get("controller_pak") else [])
        play = self.capture(stage_d, policy, rom, rdir / "play", PLAY_S, False, src, saves)
        flags = play.get("trace", {}).get("flags", [])
        ok, sig, text = play_check(play, PLAY_S * FPS)
        lit = any(f & 2 for f in flags)
        put("boots", True if lit else False, None if lit else sig or "stage-d:stalled_black",
            "a lit frame in the play run" if lit else f"no lit frame ({text})")
        put("play_10min", ok, sig, text)
        if len(play.get("trace", {}).get("audio_nonzero", [])) >= 60:
            put("audio_correct", *audio_check(play))
        else:
            put("audio_correct", None, None, f"unmeasured: the play run ended before 60 s ({text})")
        basis["audio_correct"] = "proxy"
        control = self.capture(stage_d, policy, rom, rdir / "control", CONTROL_S, True, src)
        menu = int(self.menu_s * FPS)
        driven = self.lit_snaps(rdir / "play", play)
        cluster = [h for _, h in self.lit_snaps(rdir / "control", control)] + [h for f, h in driven if f < menu]
        late = sum(1 for f, _ in driven if f >= menu)
        if ok is False and late < IN_GAME_SNAPS:
            put("in_game", False, sig, f"the play run failed with {late} lit snapshot(s) after the menu phase ({text})")
        else:
            put("in_game", *in_game_check(driven, cluster, menu))
        basis["in_game"] = "heuristic"
        with rom.open("rb") as f:
            code, hz = region_hz(f.read(64))
        speed_pct = speed_p95 = None
        watch = {}
        if hz is None:
            put("full_speed", None, None, f"unmeasured: ROM destination code {code!r} names no VI rate")
        elif not flags:
            put("full_speed", None, None, "unmeasured: the play run presented no field")
        else:
            # speed() synthesizes a bare array from holds. Keep even a failed
            # replay diagnostic. Both impact and the reel infer a score from
            # vi_rate_pct when the explicit check is null.
            _, speed_p95, speed_pct, text, signature_id = self.speed(entry, rom, play, hz, tools, src)
            if signature_id and signature_id != impact.SLOW:
                watch["full_speed"] = signature_id
            put("full_speed", None, None, f"not scored: unstamped input. {text}")
        reload = self.capture(stage_d, policy, rom, rdir / "reload", RELOAD_S, False, src, saves) \
            if needs_reload(play, chip) else None
        put("saves_persist", *saves_check(play, chip, reload))
        basis["saves_persist"] = "save-reload"
        return {"sha256": entry["sha256"], "fn64_sha": self.night.sha, "night": self.night.dir.name,
                "measured_at": utc_now(), "region": code, "checks": checks, "evidence": evidence,
                "check_signatures": sigs, "watch_signatures": watch, "check_basis": basis, "vi_rate_pct": None,
                "diagnostic_vi_rate_pct": speed_pct, "ms_per_vi_p95": speed_p95,
                "policy_sha256": play.get("policy_sha256")}

    def roms(self) -> list[dict]:
        keys = {e["sha256"][:12]: e for e in self.night.index(limit=False)}
        out, seen = [], set()
        for doc in impact.read_cohorts(self.cohort_dir):
            if doc.get("status") != "approved":
                continue
            for c in doc["roms"]:
                e = keys.get(c["rom"][:12])
                if e is None:
                    raise N.NightlyError(f"{self.job['id']}: cohort {doc['name']} ROM {c['rom'][:12]} is not in the ROM index")
                if e["sha256"] not in seen:
                    seen.add(e["sha256"])
                    out.append(e)
        return out

    def write_back(self, rows: dict[str, dict]) -> int:
        """The measured fields into each cohort file, in place; curated fields are kept."""
        n = 0
        for path in sorted(self.cohort_dir.glob("cohort-*.json")):
            doc = json.loads(path.read_text())
            if doc.get("status") != "approved":
                continue
            for c in doc["roms"]:
                row = next((r for k, r in rows.items() if k.startswith(c["rom"])), None)
                if row is None:
                    continue
                c.update({k: row[k] for k in ("checks", "evidence", "check_signatures", "watch_signatures", "check_basis", "vi_rate_pct",
                                              "ms_per_vi_p95")})
                if "diagnostic_vi_rate_pct" in row:
                    c["diagnostic_vi_rate_pct"] = row["diagnostic_vi_rate_pct"]
                c["measured"] = {k: row[k] for k in ("fn64_sha", "night", "measured_at")}
                n += 1
            doc["generated_at"], doc["fn64_sha"] = utc_now(), self.night.sha
            N.write_json(path, doc)
        return n

    def run(self) -> list[Path]:
        src = self.perf.src()
        policy = src / "tools/stage-d/policy/explore.toml"
        self.menu_s = float(tomllib.loads(policy.read_text())["menu_until_s"])
        done = {json.loads(x)["sha256"]: json.loads(x) for x in self.rows.read_text().splitlines() if x.strip()} \
            if self.rows.exists() else {}
        todo = [e for e in self.roms() if e["sha256"] not in done]
        if self.night.roms_limit:
            todo = todo[:self.night.roms_limit]
        N.log(self.night.dir, f"{self.job['id']}: {len(todo)} cohort ROMs to measure, {len(done)} already done")
        stage_d = self.night.binary("stage-d") if todo else None
        built, build_lock = [], threading.Lock()

        def tools():
            with build_lock:
                if not built:
                    built.append(self.perf.tools(src))
                return built[0]

        stop = threading.Event()

        def one(entry: dict) -> None:
            if stop.is_set():
                return
            row = self.measure(entry, stage_d, policy, tools, src)
            with self.night.lock:
                N.append_jsonl(self.rows, row)
                done[entry["sha256"]] = row

        with cf.ThreadPoolExecutor(self.parallel) as ex:
            futures = [ex.submit(one, e) for e in todo]
            try:
                for f in cf.as_completed(futures):
                    f.result()
            except BaseException:
                stop.set()
                ex.shutdown(wait=False, cancel_futures=True)
                raise
        n = self.write_back(done)
        N.log(self.night.dir, f"{self.job['id']}: {n} cohort ROM entries updated in {self.cohort_dir}")
        return [self.rows]
