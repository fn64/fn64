"""Synthetic evidence for the private index projection and reporting."""
import contextlib
import json
import subprocess
import sys
import tempfile
import types
import unittest
from copy import deepcopy
from pathlib import Path

import impact
import ledger
import nightly
from nightly_stage_a import STAGE_A_POLICY, stage_a_identity
import store
import views
from unique_index import project_index


BIG, SWAPPED, NORMALIZED, RAW, SINGLE, SINGLE_NORMALIZED = (c * 64 for c in "123456")


def index_of(entries: list[dict]) -> dict:
    new_count = sum(e["is_new"] for e in entries)
    return {"total": len(entries), "prev_222": len(entries) - new_count, "newly_added": new_count,
            "entries": entries, "metadata": {"source": "fixture"}}


def entry(sha256: str, path: str, is_new: bool, **metadata) -> dict:
    return {"sha256": sha256, "path": path, "is_new": is_new, **metadata}


class UniqueIndexTests(unittest.TestCase):
    def setUp(self):
        self.index = index_of([
            entry(SWAPPED, "swapped.z64", False, in_compat_33=True),
            entry(NORMALIZED, "same.v64", False, in_compat_33=True),
            entry(SINGLE, "alone.n64", True),
            entry(BIG, "measured-big.n64", True, in_compat_33=False, extra={"number": 9}),
            entry(RAW, "same.v64", True),
        ])
        self.measurements = {
            BIG: (BIG, "z64"), SWAPPED: (BIG, "v64"),
            NORMALIZED: (NORMALIZED, "v64"), RAW: (NORMALIZED, "v64"),
            SINGLE: (SINGLE_NORMALIZED, "n64"),
        }

    def test_keeps_measured_big_endian_raw_spelling_and_singletons(self):
        original = deepcopy(self.index)
        active, groups = project_index(self.index, self.measurements)
        self.assertEqual(self.index, original)
        self.assertEqual(active, index_of([
            original["entries"][2],
            {**original["entries"][3], "is_new": False, "in_compat_33": True},
            {**original["entries"][4], "is_new": False, "in_compat_33": True},
        ]))
        self.assertEqual({key: group.selected_sha256 for key, group in groups.items()},
                         {BIG: BIG, NORMALIZED: RAW, SINGLE_NORMALIZED: SINGLE})
        members = sorted((member for group in groups.values() for member in group.members),
                         key=lambda member: member.position)
        self.assertEqual(index_of([member.entry for member in members]), original)
        self.assertEqual({member.entry["sha256"]: (key, member.order)
                          for key, group in groups.items() for member in group.members}, self.measurements)
        active["entries"][1]["extra"]["number"] = 0
        self.assertEqual(groups[BIG].members[1].entry["extra"]["number"], 9)
        self.assertEqual(self.index, original)

    def test_introduces_no_drops_and_is_idempotent(self):
        projected, _ = project_index(self.index, self.measurements)
        surviving = {e["sha256"]: self.measurements[e["sha256"]] for e in projected["entries"]}
        self.assertEqual({key for key, _ in surviving.values()},
                         {key for key, _ in self.measurements.values()})
        again, groups = project_index(projected, surviving)
        self.assertEqual(again, projected)
        self.assertTrue(all(len(group.members) == 1 for group in groups.values()))

    def test_suffix_breaks_a_measured_order_tie_then_sha_breaks_suffix_ties(self):
        rows = [entry(BIG, "first.v64", False), entry(SWAPPED, "first.Z64", False),
                entry(RAW, "second.z64", False)]
        measurements = {row["sha256"]: (SINGLE_NORMALIZED, "v64") for row in rows}
        for ordered in (rows, list(reversed(rows))):
            with self.subTest(reversed=ordered != rows):
                projected, _ = project_index(index_of(ordered), measurements)
                self.assertEqual(projected, index_of([rows[1]]))

    def test_refuses_missing_extra_malformed_or_conflicting_measurements(self):
        missing = {key: value for key, value in self.measurements.items() if key != SINGLE}
        cases = [
            (missing, "cover exactly"),
            ({**self.measurements, SINGLE_NORMALIZED: (SINGLE_NORMALIZED, "z64")}, "cover exactly"),
            ({**self.measurements, SINGLE: "n64"}, "expected a normalized"),
            ({**self.measurements, SINGLE: (SINGLE_NORMALIZED.upper() + "\n", "n64")}, "invalid normalized"),
            ({**self.measurements, SINGLE: (SINGLE_NORMALIZED, "maybe")}, "invalid normalized"),
            ({**self.measurements, BIG: (SINGLE_NORMALIZED, "z64")}, "big-endian"),
            ({**self.measurements, RAW: (SINGLE_NORMALIZED, "v64")}, "conflicting measurements"),
            ({**self.measurements, SINGLE: (SWAPPED, "n64")}, "must not alias elsewhere"),
        ]
        for measurements, reason in cases:
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                project_index(self.index, measurements)

    def test_refuses_duplicate_keys_bad_flags_and_inconsistent_counts(self):
        duplicate = index_of([*self.index["entries"], self.index["entries"][0]])
        bad_flags = deepcopy(self.index)
        bad_flags["entries"][0]["is_new"] = 0
        bad_compat = deepcopy(self.index)
        bad_compat["entries"][0]["in_compat_33"] = "yes"
        for index, reason in (
            (duplicate, "duplicate index sha256"), (bad_flags, "boolean is_new"),
            (bad_compat, "boolean in_compat_33"),
            ({**self.index, "total": 4}, "total does not match"),
            ({**self.index, "prev_222": -1}, "prev_222 does not match"),
            ({**self.index, "newly_added": 3.0}, "newly_added does not match"),
        ):
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                project_index(index, self.measurements)

    def test_projects_historical_twin_only_evidence_in_scoreboard_and_cli(self):
        active, _ = project_index(self.index, self.measurements)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            ldir = root / "ledger"
            with contextlib.closing(store.connect(ldir)) as conn:
                keys = set(self.measurements)
                aliases = {k: v[0] for k, v in self.measurements.items()}
                store.add_aliases(conn, aliases, keys, "fixture", "2026-01-01")
                for kind, row in (("sweep-60f", store.Result(SWAPPED, vi_irqs=8, rc=0)),
                                  ("stage-d", store.Result(NORMALIZED, d_tier="D2"))):
                    run = store.Run(None, "unknown", kind, "main", "fixture", "source", kind, "2026-01-01")
                    with store.write_txn(conn):
                        store.insert_run(conn, run, [row])
                revision = "a" * 40
                identity = stage_a_identity(revision)
                cold = store.Run(revision, "recorded", "aot-gate", "main", "fixture", "cold", "cold", "2026-01-01",
                                 exec_mode="aot", binary_sha256=BIG, flags="", policy=STAGE_A_POLICY, seed="none",
                                 identity=json.dumps(identity))
                proof = {"fn64_sha": revision, "gate_input": "cold", "rc": 0, "schema": identity["schema"],
                         "unsupported_destinations": 0, "rustc_compiles": True, "harness_runs": True,
                         "runner_sha256": BIG, "boot_capture_rsp_modeled_tasks": 0}
                with store.write_txn(conn):
                    store.insert_run(conn, cold, [
                        store.Result(SWAPPED, stage_a="pass", gate_input="cold", raw=json.dumps(proof)),
                        store.Result(RAW, stage_a="refuse", gate_input="cold", raw=json.dumps({**proof, "rc": 1})),
                        store.Result(SINGLE, stage_a="refuse", gate_input="cold", raw=json.dumps({**proof, "rc": 1})),
                    ])

                before = views.scoreboard(views.load_state(conn, keys), self.index["entries"])
                active_keys = [e["sha256"] for e in active["entries"]]
                active_state = views.load_state(conn, active_keys)
                after = views.scoreboard(active_state, active["entries"])
                self.assertEqual(before["distinct"], after["distinct"])
                self.assertEqual(after["distinct"], after["rows"])
                self.assertIn(SWAPPED, active_state.raw.results[1])
                self.assertIn(NORMALIZED, active_state.raw.results[2])
                self.assertFalse(active_state.unattributed)
                self.assertEqual(before["rows"]["total"], 5)
                self.assertEqual(before["rows"]["stage_a_passed"], 2)
                self.assertEqual(after["distinct"]["total"], 3)
                self.assertTrue(after["stage_a_reference"]["complete"])
                self.assertEqual(after["distinct"]["stage_a_passed"], 1)
                self.assertEqual(after["distinct"]["stage_b_live_vi"], 1)
                self.assertEqual(after["distinct"]["stage_d_playable"], 1)
                funnel = views.funnel_both(active_state, active["entries"])[-1]
                self.assertEqual((funnel["B"], funnel["rows"]["B"]), (1, 1))

            index_path = root / "index.json"

            def cli(*args):
                return subprocess.run([sys.executable, "-B", ledger.__file__, "--dir", str(ldir),
                                       "--index", str(index_path), *args], capture_output=True, text=True)

            for index, expected in [(self.index, "1 of 3   [1 of 5 rows]"), (active, "1 of 3")]:
                index_path.write_text(json.dumps(index))
                result = cli("--no-summary", "scoreboard")
                self.assertEqual(result.returncode, 0, result.stderr)
                row = next(line for line in result.stdout.splitlines() if "stage_d_playable" in line)
                self.assertEqual(row.split("stage_d_playable")[1].strip(), expected)
                result = cli("funnel")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual("[rows:" in result.stdout, index is self.index)
                self.assertEqual("[index rows" in result.stdout, index is self.index)

            result = cli("rom", SWAPPED[:12])
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("sweep-60f", result.stdout)
            summary = root / "summary.json"
            summary.write_text('{"stage_b_live_vi": 2}')
            result = cli("--summary", str(summary), "scoreboard")
            self.assertEqual(result.returncode, 2)
            self.assertIn("stage_b_live_vi 2 -> 1", result.stderr)
            self.assertEqual(json.loads(summary.read_text()), {"stage_b_live_vi": 2})

    def test_cohort_impact_uses_normalized_reach_and_preserves_writeback_key(self):
        state = views.State([], {}, {}, aliases={RAW: NORMALIZED})
        def queue(ref):
            member = {"rom": ref, "checks": {"full_speed": False}}
            return impact.build(state, [NORMALIZED], lambda sig: None, [{"name": "fixture", "roms": [member]}])

        reference = queue(NORMALIZED)
        for ref in (RAW, RAW[:12]):
            doc = queue(ref)
            self.assertEqual(doc["queue"], reference["queue"])
            self.assertEqual(impact.cohort_signatures(doc), {("fixture", RAW[:12]): [impact.SLOW]})
        self.assertEqual(queue(RAW[:12] + "f" * 52)["cohort"], [])
        state.aliases[RAW[:12] + "f" * 52] = SINGLE
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            impact.build(state, [NORMALIZED, SINGLE], lambda sig: None,
                         [{"name": "fixture", "roms": [{"rom": RAW[:12]}]}])

    def test_nightly_schedules_only_active_entries(self):
        active, _ = project_index(self.index, self.measurements)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            index_path = root / "index.json"
            index_path.write_text(json.dumps(active))
            census = root / "census"
            census.mkdir()
            (census / "census-600f.jsonl").write_text("\n".join(
                json.dumps({"sha256": e["sha256"], "gfx_tasks": int(e["sha256"] != SINGLE)})
                for e in active["entries"]
            ))
            night = types.SimpleNamespace(dir=root, roms_limit=None, index_path=lambda: index_path)
            night.index = lambda limit=True: nightly.Night.index(night, limit)
            entries = nightly.Night.census_entries(night, {})
            self.assertEqual([e["sha256"] for e in entries], [BIG, RAW, SINGLE])
            selected = nightly.Night.stage_c_roms(night, {"select_from": "census"})
            self.assertEqual([e["sha256"] for e in selected], [BIG, RAW])

    def test_nightly_d2_uses_full_index_and_retains_legacy_breakdown(self):
        before = {"distinct": {"total": 3, "stage_d_playable": 1, "stage_d_measured": 1},
                  "rows": {"total": 5, "stage_d_playable": 2, "stage_d_measured": 2}}
        distinct = {"total": 3, "stage_d_playable": 1, "stage_d_measured": 2}
        active = {"distinct": distinct, "rows": dict(distinct)}
        self.assertIn("| D2 | 1/3 [2/5] | 1/3 | +0 |", nightly.stage_count_lines(before, active))
        self.assertIn("| D2 | 1/3 | 1/3 [2/5] | +0 |", nightly.stage_count_lines(active, before))
        self.assertIn("| D2 | 1/3 [2/5] | 1/3 [2/5] | +0 [+0] |", nightly.stage_count_lines(before, before))
        self.assertIn("| D2 | 1/3 | 1/3 | +0 |", nightly.stage_count_lines(active, active))


if __name__ == "__main__":
    unittest.main()
