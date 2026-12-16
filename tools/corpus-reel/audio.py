"""Is the game making sound? Classify the audio of the captures the grid already has.

No capture work: the best capture per ROM is the same `video.mp4` the filmstrip frames come from, and it
carries an AAC track. ffmpeg decodes the track to a 16 kHz mono WAV in a private scratch directory, and
`audio.swift` (Apple's SoundAnalysis built-in classifier, on-device; compiled once with the system
`swiftc`) returns the half-second loudness and the classifier's top labels per 1.5 s window. Raw results
are cached in `<root>/analysis/audio.json`, keyed by the video's path, size and mtime.

Per window: silent when the loudest half-second inside it sits under ACTIVE_DB; music or speech when a
label of that group (`audio_classes.json`) scores at least its `min_confidence` and beats the other group;
sfx for any other audible window. Per ROM:
    audio_alive   at least ALIVE_SECONDS of audible half-seconds; None when the capture has no audio track
    audio_class   silence, or the audible class with the most windows (music, sfx or speech)
    audio_detail  seconds, audible seconds, and each class's share of the windows

Nothing here is calibrated against human labels: nobody has labelled the audio. The thresholds are sane
defaults checked by ear-free sanity runs, so treat `audio_alive` as a screen for the D2 audio criterion,
not as proof.
"""
from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import analysis  # noqa: E402
import library  # noqa: E402

HERE = Path(__file__).resolve().parent
AUDIO_SOURCE = HERE / "audio.swift"
CLASSES_PATH = HERE / "audio_classes.json"
SLOT_SECONDS = 0.5  # audio.swift's loudness step
WINDOW_SECONDS = 1.5  # the classifier's window; windows start every half window
ACTIVE_DB = -55.0  # a half-second at or above this RMS (dBFS) is audible; encoder noise on a silent game sits near -90
ALIVE_SECONDS = 2.0  # audible seconds a capture needs before the game counts as making sound
CLASSES = ("silence", "music", "sfx", "speech")
NO_TRACK = "no audio track"


@dataclass(frozen=True)
class AudioClasses:
    min_confidence: float
    groups: dict[str, frozenset[str]]  # class name -> classifier labels


def load_classes(path: Path = CLASSES_PATH) -> AudioClasses:
    data = json.loads(path.read_text())
    return AudioClasses(float(data["min_confidence"]), {name: frozenset(data[name]) for name in ("music", "speech")})


@dataclass(frozen=True)
class AudioResult:
    alive: bool | None  # None: the capture has no audio track
    audio_class: str | None  # one of CLASSES; None with no track
    detail: dict

    def to_dict(self) -> dict:
        return {"alive": self.alive, "class": self.audio_class, "detail": self.detail}


NO_AUDIO = AudioResult(None, None, {"why": NO_TRACK})


def window_class(window: dict, rms: list[float], classes: AudioClasses) -> str:
    first = int(window["t"] / SLOT_SECONDS + 1e-6)
    slots = rms[first:first + round(WINDOW_SECONDS / SLOT_SECONDS)]
    if not slots or max(slots) < ACTIVE_DB:
        return "silence"
    best = {name: max((conf for label, conf in window["top"] if label in labels), default=0.0) for name, labels in classes.groups.items()}
    name = max(best, key=lambda n: best[n])
    return name if best[name] >= classes.min_confidence else "sfx"


def summarize(raw: dict, classes: AudioClasses) -> AudioResult:
    """One capture's verdict from `audio.swift`'s record."""
    rms = raw["rms"]
    audible = sum(SLOT_SECONDS for db in rms if db >= ACTIVE_DB)
    kinds = [window_class(w, rms, classes) for w in raw["windows"]]
    counts = {name: kinds.count(name) for name in CLASSES}
    loud = {name: counts[name] for name in ("music", "sfx", "speech")}
    alive = audible >= ALIVE_SECONDS
    top = max(loud, key=lambda n: (loud[n], n == "music")) if alive and any(loud.values()) else "silence"
    total = max(1, len(kinds))
    return AudioResult(alive, top if alive else "silence",
                       {"seconds": round(raw["seconds"], 1), "audible_seconds": round(audible, 1), "mix": {n: round(counts[n] / total, 2) for n in CLASSES}})


def compile_audio(root: Path, swiftc: str | None = None) -> Path:
    return analysis.compile_tool(root, AUDIO_SOURCE, "audio", swiftc)


def extract_wav(ffmpeg: str, video: Path, out: Path) -> bool:
    """Decode the video's audio track to `out`; False when the video has none."""
    run = subprocess.run(["nice", "-n", "10", ffmpeg, "-v", "error", "-y", "-i", str(video), "-vn", "-ac", "1", "-ar", "16000", str(out)],
                         capture_output=True, text=True, timeout=600)
    if run.returncode == 0:
        return True
    if "does not contain any stream" in run.stderr:
        return False
    raise RuntimeError(f"ffmpeg could not decode the audio of {video.parent.parent.parent.name}: {run.stderr.strip()[-200:]}")


def run_audio(binary: Path, paths: list[Path]) -> dict[str, dict]:
    run = subprocess.run(["nice", "-n", "10", str(binary)], input="\n".join(map(str, paths)) + "\n", capture_output=True, text=True, timeout=3600)
    if run.returncode != 0:
        raise RuntimeError(f"audio exited {run.returncode}: {run.stderr.strip()[-300:]}")
    out = {}
    for line in run.stdout.splitlines():
        record = json.loads(line)
        if "error" in record:
            raise RuntimeError(f"audio could not read {Path(record['path']).name}: {record['error']}")
        out[record["path"]] = record
    return out


def analyze_audio(reel: dict[str, library.ReelRun], root: Path, ffmpeg: str, binary: Path, log: Callable[[str], None] = print) -> dict[str, AudioResult]:
    """The audio verdict per ROM id (the 12-hex prefix `scan_reel` keys by) that has a capture. Raw classifier output is cached by the video's signature."""
    cache = analysis.Cache(root / "analysis" / "audio.json")
    classes = load_classes()
    todo = [(key, run.video) for key, run in reel.items() if cache.get(str(run.video), analysis.signature(run.video)) is None]
    if todo:
        log(f"classifying the audio of {len(todo)} captures")
        scratch = Path(tempfile.mkdtemp(prefix="reel-audio-", dir=library.store.private_dir(root / "analysis")))
        try:
            wavs: dict[str, Path] = {}
            for key, video in todo:
                library.wait_for_load()
                wav = scratch / f"{key}.wav"
                if extract_wav(ffmpeg, video, wav):
                    wavs[str(video)] = wav
                else:
                    cache.put(str(video), analysis.signature(video), none=True)
            raw = run_audio(binary, list(wavs.values())) if wavs else {}
            for video, wav in wavs.items():
                r = raw[str(wav)]
                cache.put(video, analysis.signature(Path(video)), seconds=r["seconds"], rms=r["rms"], windows=r["windows"])
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        cache.save()
    out = {}
    for key, run in reel.items():
        item = cache.data[str(run.video)]
        out[key] = NO_AUDIO if item.get("none") else summarize(item, classes)
    return out


def apply_audio(entries: list[library.LibraryEntry], results: dict[str, AudioResult]) -> list[library.LibraryEntry]:
    """The entries with the audio fields filled in. A ROM with no capture keeps the defaults (None)."""
    from dataclasses import replace
    out = []
    for e in entries:
        r = results.get(e.id)
        out.append(e if r is None else replace(e, audio_alive=r.alive, audio_class=r.audio_class, audio_detail=r.detail))
    return out


def report(entries: list[library.LibraryEntry]) -> dict:
    """How the captures sort: no one has labelled the audio, so this is a distribution and not a precision."""
    classes: dict[str, int] = {}
    for e in entries:
        key = "no audio capture" if e.audio_alive is None else e.audio_class or "?"
        classes[key] = classes.get(key, 0) + 1
    blips = sum(1 for e in entries if e.audio_alive is False and e.audio_detail.get("audible_seconds", 0) > 0)
    return {"classes": dict(sorted(classes.items(), key=lambda kv: -kv[1])), "silent_with_a_short_blip": blips}
