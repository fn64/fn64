import copy
import io
import json
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import field_scripts
import script_from_flight as flight

ROM = "a" * 64
WIRE = Path(__file__).resolve().parents[2]/"crates/fn64-runtime/src/multiplayer/wire.rs"
PROTOCOL, = re.findall(r"^pub const SIMULATION_PROTOCOL_VERSION: u16 = ([0-9]+);$", WIRE.read_text(), re.M)
STAMP = dict(protocol=int(PROTOCOL), timing_revision="block", policy_digest="b"*64, raw_file_key=ROM[:12])
HEADER = dict(schema="fn64.play.v1", engine_revision="c"*40, engine="dynamic",
              rom_sha256=ROM, timing_stamp=STAMP, field_clock="stage-d", vi_edge_blanking=False,
              power_on=dict(save_type="SramBanked", accessory="rumble", save="blank"))
NEUTRAL = [0,0,0]
HELD = [65535,-128,127]
TRACE = [HEADER,
         dict(field=0, vi_begin=0, vi_end=0, pad=NEUTRAL, reads=[], frame=""),
         dict(field=1, vi_begin=0, vi_end=3, pad=HELD, reads=[HELD,HELD], frame="e"*16),
         dict(field=4, vi_begin=3, vi_end=4, pad=NEUTRAL, reads=[NEUTRAL], frame="e"*16),
         dict(end="complete", fields=5)]


for i, row in enumerate(TRACE[1:-1]):
    row["state"] = dict(sim_time=i+1, rdram_sha256="f"*64)


def read(records):
    return flight.read(io.BytesIO(b"".join(json.dumps(r).encode()+b"\n" for r in records)))


class TestFlight(unittest.TestCase):
    def test_boot_gap_and_multiple_edges(self):
        data = read(TRACE)
        self.assertEqual(data.pads, [NEUTRAL, HELD, HELD, HELD, NEUTRAL])
        self.assertEqual(data.polls, [0,2,0,0,1])
        self.assertEqual(data.frame, [""]+["e"*16]*4)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)/"scripts"
            flight.convert(data, out)
            table = field_scripts.Table((out/"table.json").read_bytes())
            table.check_files(ROM)
            self.assertEqual(table.scripts[ROM]["start"], dict(save_type="sram",save="blank",accessory="rumble"))
            self.assertEqual(table.scripts[ROM]["timing_stamp"], STAMP)
            self.assertEqual(json.loads((out/(ROM[:12]+".json")).read_bytes()), data.pads)
            with self.assertRaises(FileExistsError):
                flight.convert(data, out)

    def test_host_timing_cannot_change_the_replay(self):
        timed = copy.deepcopy(TRACE)
        timed[-1].update(timing=dict(elapsed_ns=50_000_000, full_speed_seconds=0,
                                    whole_seconds=0, worst_second_ratio=None,
                                    longest_gap_ns=21_000_000, new_pictures_per_second=20.0),
                         inserted_ns=3000, removed_ns=0)
        self.assertEqual(read(timed), read(TRACE))

    def test_close_and_boundaries(self):
        for i, change in [(0,dict(vi_edge_blanking=True)), (0,dict(engine="native")), (0,dict(field_clock="shell")),
                          (0,dict(engine_revision="unknown")), (0,dict(timing_stamp=None)),
                          (0,dict(power_on=HEADER["power_on"] | {"save":"old"})),
                          (1,dict(field=1)), (2,dict(vi_begin=1)), (2,dict(vi_end=-1)),
                          (2,dict(reads=[NEUTRAL])), (2,dict(pad=[0,0,128])),
                          (3,dict(field=2)), (4,dict(fields=4))]:
            data = copy.deepcopy(TRACE)
            data[i].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                read(data)
        for why in ["load","rewind","pak","second_controller","restart","video","error"]:
            with self.subTest(why=why), self.assertRaises(ValueError):
                read(TRACE[:-1]+[dict(end=why,fields=5)])
        for bad in (TRACE[:-1], TRACE+[TRACE[-1]], TRACE[:1]+[dict(end="complete",fields=0)]):
            with self.assertRaises(ValueError):
                read(bad)
        with self.assertRaises(ValueError):
            flight.read(io.BytesIO(json.dumps(HEADER).encode()+b'\n{"field":0'))

    def test_cut_inside_pump_keeps_raw_length(self):
        data = read([HEADER, TRACE[1],TRACE[2] | dict(vi_end=54001),
                     dict(end="complete", fields=54002)])
        self.assertEqual(data.fields, 54002)
        self.assertEqual(len(data.pads), 54000)
        self.assertEqual(data.pads[-1], HELD)
        self.assertEqual(sum(data.polls), 2)

    def test_compare_checks_first_difference(self):
        data = read(TRACE)
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)/"result"
            flight.convert(data,out)
            table = field_scripts.Table((out/"table.json").read_bytes())
            run = dict(schema="fn64.stage-d.run.v1", rom_sha256=ROM, timing_stamp=STAMP,
                       vi_fields=5, target_fields=5, timed_out=False, crash=None,
                       power_on=HEADER["power_on"], field_script=flight.binding(data, table),
                       trace=dict(frame=data.frame, polls=data.polls))
            flight.compare(data, table, run)
            raw = Path(tmp)/"play.jsonl"
            raw.write_text("".join(json.dumps(row)+"\n" for row in TRACE))
            for fault in ("build", "state", None):
                replay = Path(tmp)/str(fault)
                replay.mkdir()
                (replay/"run.json").write_text(json.dumps(run))
                revision = "d"*40 if fault == "build" else HEADER["engine_revision"]
                (replay/"play-probe.json").write_text(json.dumps(dict(engine_revision=revision, probe_sha256="b"*64)))
                checks = copy.deepcopy(data.checks)
                if fault == "state":
                    checks[1]["state"]["rdram_sha256"] = "d"*64
                (replay/"field-checks.jsonl").write_text("".join(json.dumps(row)+"\n" for row in checks))
                result = subprocess.run([sys.executable, "-B", flight.__file__, str(raw), "--out", str(out),
                                         "--compare", str(replay)], capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, fault is None, result.stderr)
                receipt = json.loads((replay/"play-comparison.json").read_text())
                self.assertEqual(receipt["status"], "unmatched" if fault else "matched")
            for k, bad in [("frame","0"*16), ("polls",100)]:
                changed = copy.deepcopy(run)
                changed["trace"][k][2] = bad
                with self.assertRaisesRegex(ValueError, "field 2"):
                    flight.compare(data, table, changed)
            for change in [dict(timed_out=True), dict(timing_stamp={}), dict(vi_fields=3),
                           dict(field_script={}), dict(mute_from=0), dict(schema="unchecked")]:
                with self.assertRaises(ValueError):
                    flight.compare(data, table, run | change)

    def test_limit_and_interrupted_prefix(self):
        clipped = [HEADER, TRACE[1], TRACE[2] | dict(vi_end=54001), dict(end="limit", fields=54000)]
        data = read(clipped)
        self.assertEqual(data.fields, 54000)
        self.assertEqual(data.checks[-1]["fields"], 53999)
        self.assertEqual(data.checks[-1]["vi_end"], 54001)
        with self.assertRaises(ValueError):
            read(TRACE[:-1] + [dict(end="limit", fields=5)])
        with self.assertRaises(ValueError):
            read([HEADER, TRACE[1], TRACE[3] | dict(field=1, vi_begin=0, vi_end=1),
                  dict(end="complete", fields=2)])
        prefix = b"".join(json.dumps(r).encode()+b"\n" for r in TRACE[:-1])
        for tail in (b"", b'{"field"', b'{"end":"complete","fields":5}', b'{"end":"save"}\n'):
            with self.assertRaises(flight.Refused):
                flight.read(io.BytesIO(prefix+tail))
            self.assertEqual(flight.prefix_length(io.BytesIO(prefix+tail)), 5)

    def test_sidecar_requires_each_boundary_and_memory_digest(self):
        data = read(TRACE)
        def check(rows):
            flight.compare_states(data, io.BytesIO(b"".join(json.dumps(r).encode()+b"\n" for r in rows)))
        check(data.checks)
        for bad in [dict(vi_end=4), dict(state=dict(sim_time=2, rdram_sha256="d"*64))]:
            with self.assertRaisesRegex(ValueError, "field 1"):
                check([data.checks[0], data.checks[1] | bad, data.checks[2]])
        for bad in [data.checks[:-1], data.checks * 2]:
            with self.assertRaises(ValueError):
                check(bad)

    def test_different_revision_cannot_count_as_a_match(self):
        data = read(TRACE)
        probe = dict(engine_revision=HEADER["engine_revision"], probe_sha256="b"*64)
        flight.check_build(data, probe)
        for changed in [dict(engine_revision="d"*40), dict(probe_sha256="")]:
            with self.assertRaisesRegex(ValueError, "menu script"):
                flight.check_build(data, probe | changed)

    def test_aot_engine_reads_converts_and_compares_identically(self):
        aot_trace = copy.deepcopy(TRACE)
        aot_trace[0]["engine"] = "aot"
        dyn_data = read(TRACE)
        aot_data = read(aot_trace)
        self.assertEqual(aot_data.header["engine"], "aot")
        self.assertEqual(aot_data.pads, dyn_data.pads)
        self.assertEqual(aot_data.polls, dyn_data.polls)
        self.assertEqual(aot_data.frame, dyn_data.frame)
        self.assertEqual(aot_data.checks, dyn_data.checks)
        self.assertEqual(aot_data.script(), dyn_data.script())
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)/"scripts"
            flight.convert(aot_data, out)
            table = field_scripts.Table((out/"table.json").read_bytes())
            table.check_files(ROM)
            run = dict(schema="fn64.stage-d.run.v1", rom_sha256=ROM, timing_stamp=STAMP,
                       vi_fields=5, target_fields=5, timed_out=False, crash=None,
                       power_on=HEADER["power_on"], field_script=flight.binding(aot_data, table),
                       trace=dict(frame=aot_data.frame, polls=aot_data.polls))
            flight.compare(aot_data, table, run)
            raw = Path(tmp)/"play-aot.jsonl"
            raw.write_text("".join(json.dumps(row)+"\n" for row in aot_trace))
            replay = Path(tmp)/"replay"
            replay.mkdir()
            (replay/"run.json").write_text(json.dumps(run))
            (replay/"play-probe.json").write_text(json.dumps(
                dict(engine_revision=HEADER["engine_revision"], probe_sha256="b"*64)))
            (replay/"field-checks.jsonl").write_text(
                "".join(json.dumps(row)+"\n" for row in aot_data.checks))
            result = subprocess.run([sys.executable, "-B", flight.__file__, str(raw), "--out", str(out),
                                     "--compare", str(replay)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            receipt = json.loads((replay/"play-comparison.json").read_text())
            self.assertEqual(receipt["status"], "matched")

    def test_save_free_flight_converts_and_compares_for_dynamic_and_aot(self):
        for engine in ("dynamic", "aot"):
            with self.subTest(engine=engine), tempfile.TemporaryDirectory() as tmp:
                trace = copy.deepcopy(TRACE)
                trace[0]["engine"] = engine
                trace[0]["power_on"] = dict(save_type="None", accessory="rumble", save="blank")
                data = read(trace)
                out = Path(tmp)/"scripts"
                flight.convert(data, out)
                table = field_scripts.Table((out/"table.json").read_bytes())
                table.check_files(ROM)
                self.assertEqual(
                    table.scripts[ROM]["start"],
                    dict(save_type="none", save="blank", accessory="rumble"),
                )
                run = dict(schema="fn64.stage-d.run.v1", rom_sha256=ROM, timing_stamp=STAMP,
                           vi_fields=5, target_fields=5, timed_out=False, crash=None,
                           power_on=trace[0]["power_on"], field_script=flight.binding(data, table),
                           trace=dict(frame=data.frame, polls=data.polls))
                flight.compare(data, table, run)
                mismatched = copy.deepcopy(run)
                mismatched["power_on"] = dict(save_type="SramBanked", accessory="rumble", save="blank")
                with self.assertRaisesRegex(ValueError, "replay started differently"):
                    flight.compare(data, table, mismatched)
