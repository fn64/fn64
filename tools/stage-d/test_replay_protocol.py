import copy
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import field_scripts
import replay_protocol
import script_from_flight as flight
from test_script_from_flight import TRACE, HELD, STAMP, read

PROTOCOL = STAMP["protocol"]
EARLIER = PROTOCOL - 1


class ProtocolReplay(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.source = self.root/"source.jsonl"
        self.probe = self.root/"probe"
        self.probe.write_bytes(b"test only")
        self.target = self.root/"replayed.jsonl"
        self.record(EARLIER)

    def record(self, protocol):
        trace = copy.deepcopy(TRACE)
        trace[0]["timing_stamp"]["protocol"] = protocol
        trace[-1]["timing"] = {"elapsed_ns": 50}
        self.raw = b"".join(json.dumps(r).encode()+b"\n" for r in trace)
        self.source.write_bytes(self.raw)
        self.old = read(trace)
        self.stamps = []

    def run_probe(self, command, **kwargs):
        out = Path(command[command.index("--out-dir")+1])
        out.mkdir()
        table = field_scripts.Table(Path(command[command.index("--field-scripts")+1]).read_bytes())
        data = copy.deepcopy(self.old)
        diagnostic = "--diag-unchecked-stamp" in command
        if not diagnostic:
            data.header["timing_stamp"]["protocol"] = PROTOCOL
        self.stamps.append(flight.binding(data, table)["timing_stamp"]["protocol"])
        probe = dict(engine_revision="d"*40, probe_sha256=hashlib.sha256(self.probe.read_bytes()).hexdigest())
        run = dict(schema="fn64.stage-d.unchecked-stamp-run.v1" if diagnostic else flight.stage_d.RUN_SCHEMA,
                   policy="field-script+unchecked-stamp" if diagnostic else "field-script",
                   field_script=flight.binding(data, table), timed_out=False,
                   rom_sha256=data.header["rom_sha256"], power_on=data.header["power_on"],
                   timing_stamp=data.header["timing_stamp"] | {"protocol": PROTOCOL},
                   target_fields=data.fields, vi_fields=data.fields,
                   final_state=data.checks[-1]["state"].copy(),
                   trace=dict(frame=data.frame, polls=data.polls,
                              holds=[{"from": 1, "to": 4, "buttons": HELD[0], "stick": HELD[1:]}]))
        self.change(diagnostic, run, data.checks, probe)
        (out/"run.json").write_text(json.dumps(run))
        (out/"play-probe.json").write_text(json.dumps(probe))
        (out/"field-checks.jsonl").write_text("".join(json.dumps(c)+"\n" for c in data.checks))
        return subprocess.CompletedProcess(command, 0)

    def migrate(self, change=lambda *args: None):
        self.change = change
        with patch.object(subprocess, "run", self.run_probe):
            return replay_protocol.migrate(self.source, self.target, self.root/"input", self.probe)

    def test_diagnostic_then_normal_replay_prove_all_fields(self):
        self.assertEqual(self.migrate(), (5, PROTOCOL))
        self.assertEqual(self.stamps, [EARLIER, PROTOCOL])
        updated = self.target.read_bytes()
        self.assertEqual(updated.splitlines()[1:-1], self.raw.splitlines()[1:-1])
        self.assertNotIn(b"elapsed_ns", updated)
        with self.target.open("rb") as stream:
            data = flight.read(stream)
        self.assertEqual(data.header["timing_stamp"]["protocol"], PROTOCOL)
        self.assertEqual(data.header["engine_revision"], "d"*40)
        self.assertEqual(data.header["source_recording_sha256"], hashlib.sha256(self.raw).hexdigest())
        with self.assertRaises(flight.Refused):
            self.migrate()
        self.assertEqual(self.target.read_bytes(), updated)
        self.assertEqual(self.source.read_bytes(), self.raw)

    def test_a_recording_two_protocols_old_needs_the_same_proof(self):
        self.record(PROTOCOL - 2)
        self.assertEqual(self.migrate(), (5, PROTOCOL))
        self.assertEqual(self.stamps, [PROTOCOL - 2, PROTOCOL])

    def test_refuses_a_recording_that_is_not_from_an_earlier_protocol(self):
        for protocol in (PROTOCOL, PROTOCOL + 1):
            self.record(protocol)
            with self.assertRaisesRegex(flight.Refused, f"before protocol {PROTOCOL}"):
                self.migrate()
            self.assertEqual(self.stamps, [])
            self.assertFalse(self.target.exists())

    def test_the_protocol_must_have_one_readable_line(self):
        line = "pub const SIMULATION_PROTOCOL_VERSION: u16 = 41;\n"
        source = self.root/"wire.rs"
        source.write_text(line)
        self.assertEqual(replay_protocol.simulation_protocol(source), 41)
        for text in ("", line * 2, "// " + line):
            source.write_text(text)
            with self.assertRaisesRegex(flight.Refused, "protocol number"):
                replay_protocol.simulation_protocol(source)

    def test_either_pass_can_veto_the_new_file(self):
        for first in (True, False):
            for name, change in {
                "frame": lambda r, c, p: r["trace"]["frame"].__setitem__(4, "1"*16),
                "reads": lambda r, c, p: r["trace"]["polls"].__setitem__(1, 1),
                "stick": lambda r, c, p: r["trace"]["holds"][0].update(stick=[0,0]),
                "memory": lambda r, c, p: c[1]["state"].update(rdram_sha256="0"*64),
                "cycle": lambda r, c, p: c[1]["state"].update(sim_time=0),
                "final": lambda r, c, p: r["final_state"].update(sim_time=0),
                "stamp": lambda r, c, p: r["timing_stamp"].update(protocol=PROTOCOL+1),
                "policy": lambda r, c, p: r["timing_stamp"].update(policy_digest="0"*64),
                "probe": lambda r, c, p: p.update(probe_sha256="1"*64),
                "mode": lambda r, c, p: r.update(schema="other"),
            }.items():
                with self.subTest(name=name, first=first):
                    with self.assertRaises(ValueError):
                        self.migrate(lambda diagnostic, *args: change(*args) if diagnostic == first else None)
                    self.assertEqual(self.source.read_bytes(), self.raw)
                    self.assertFalse(self.target.exists())

    def test_rejects_truncated_and_clipped_bursts_before_running(self):
        trace = list(map(json.loads, self.raw.splitlines()))
        for footer in ("complete", "limit"):
            last = trace[2] | {"vi_end": field_scripts.MAX_FIELDS}
            count = field_scripts.MAX_FIELDS + int(footer == "complete")
            records = trace[:2] + [last, dict(end=footer, fields=count)]
            self.source.write_bytes(b"".join(json.dumps(r).encode()+b"\n" for r in records))
            with self.assertRaisesRegex(flight.Refused, "untruncated"):
                self.migrate()
            self.assertEqual(self.stamps, [])
            self.assertFalse(self.target.exists())

    def test_migrates_aot_recording_and_preserves_engine(self):
        trace = copy.deepcopy(TRACE)
        trace[0]["engine"] = "aot"
        trace[0]["timing_stamp"]["protocol"] = EARLIER
        self.raw = b"".join(json.dumps(r).encode()+b"\n" for r in trace)
        self.source.write_bytes(self.raw)
        self.old = read(trace)
        self.stamps = []
        self.assertEqual(self.migrate(), (5, PROTOCOL))
        with self.target.open("rb") as stream:
            migrated = flight.read(stream)
        self.assertEqual(migrated.header["engine"], "aot")
        self.assertEqual(migrated.header["timing_stamp"]["protocol"], PROTOCOL)
