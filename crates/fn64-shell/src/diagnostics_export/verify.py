"""Read the synthetic diagnostic report with an independent ZIP and JSON decoder."""

import json
import re
import sys
import zipfile
from pathlib import Path

path = Path(sys.argv[1])
assert re.fullmatch(r"fn64-diagnostics-\d+-\d+\.zip", path.name)
with zipfile.ZipFile(path) as report:
    assert report.testzip() is None
    assert not report.comment
    assert report.namelist() == ["build.json", "runtime.json", "controllers.json", "events.jsonl"]
    for entry in report.infolist():
        assert entry.compress_type == zipfile.ZIP_STORED
        assert not (entry.extra or entry.comment or entry.flag_bits)
        assert entry.date_time == (1980, 1, 1, 0, 0, 0)
    build, runtime, ports = (json.loads(report.read(name)) for name in report.namelist()[:3])
    events = list(map(json.loads, report.read("events.jsonl").splitlines()))

assert set(build) == {"schema_version", "version", "features", "os", "arch"}
assert build["schema_version"] == 1
assert len(build["version"]) == 3 and all(type(n) is int for n in build["version"])
assert isinstance(build["features"], list)
assert set(build["features"]) <= {"runtime-rom", "rt64", "play-recording"}
assert all(isinstance(build[key], str) for key in ("os", "arch"))
assert runtime == {
    "adapter": {"backend": "metal", "device_type": "integrated", "vendor": 42, "device": 77},
    "engine": "native", "renderer": "unavailable", "automatic_native": False,
    "crt": "scanlines", "display_filter": "sharp", "scale": 1,
    "hdr_active": True, "controller_family": "unavailable",
}
assert ports == [
    {"port": port, "gamepad_connected": True, "guest_connected": True,
     "guest_motor_active": False, "test_rumble_active": False, "host_haptic_support": "supported"}
    for port in range(1, 5)
]
assert events == [
    {"seconds_ago": 5, "severity": "info", "subsystem": "shell", "code": "startup", "count": 1},
    {"seconds_ago": 0, "severity": "warning", "subsystem": "intake", "code": "rom_rejected", "count": 1},
]
