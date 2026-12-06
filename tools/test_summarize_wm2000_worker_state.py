"""ROM-free tests for the clock-bracketed raw-DPC worker trace join."""
from io import StringIO
import unittest

import summarize_wm2000_worker_state as worker

ARM = "[raw-dpc-slow-batch-armed] pid=5 thread_id=42 clock=CLOCK_MONOTONIC_RAW threshold_us=1 limit=128"
HEAD = "pid,thread_id,clock,before_ns,after_ns,run_state,current_priority,base_priority"


def span(ordinal=2, start=1000, finish=3000, cpu=120):
    return (f"[raw-dpc-slow-batch] ordinal={ordinal} thread_id=42 clock=CLOCK_MONOTONIC_RAW "
            f"start_ns={start} finish_ns={finish} wall_ns={finish-start} cpu_ns={cpu} members=5")


def probe(before, after, state="running", priority=31):
    return f"5,42,CLOCK_MONOTONIC_RAW,{before},{after},{state},{priority},30"


def analyze(spans, probes, limit=8):
    return worker.summarize(StringIO("\n".join(spans)), StringIO("\n".join([HEAD, *probes])), limit)


class WorkerJoin(unittest.TestCase):
    def test_delayed_capture_admits_only_batches_starting_at_or_after_the_cutoff(self):
        armed = ARM + " not_before_ns=1000"
        result = analyze([armed, span()], [probe(1100, 1101)])
        self.assertEqual(result["not_before_ns"], 1000)
        self.assertEqual(result["joined_probes"], 1)
        with self.assertRaisesRegex(ValueError, "before the capture window"):
            analyze([armed, span(start=999)], [probe(1100, 1101)])
        with self.assertRaisesRegex(ValueError, "not_before_ns"):
            analyze([ARM + " not_before_ns=-1"], [probe(1, 2)])
        self.assertEqual(analyze([ARM, span()], [probe(1, 2)])["not_before_ns"], 0)

    def test_bracket_containment_priorities_counts_and_gaps(self):
        probes = [probe(950, 1100), probe(1100, 1200), probe(1500, 2500, "waiting", 39),
                  probe(2900, 3100), probe(4000, 4001)]
        result = analyze(["noise", ARM, span()], probes)
        self.assertEqual((result["all_probes"], result["joined_probes"]), (5, 2))
        r = result["worst_by_worker_wall"][0]
        self.assertEqual(r["state_observations"], {"running": 1, "waiting": 1})
        self.assertEqual(r["largest_unsampled_gap_ns"], 500)
        self.assertEqual(r["largest_possible_observation_gap_ns"], 1500)
        self.assertEqual(r["largest_probe_bracket_ns"], 1000)
        self.assertEqual(r["priority_ranges"], {"current": (31, 39), "base": (30, 30)})
        self.assertEqual(r["cpu_wall_ratio"], .06)

    def test_touching_batches_and_instant_probe_at_boundary(self):
        result = analyze([ARM, span(), span(4, 3000, 4000, "unavailable")],
                         [probe(2990, 3000, "stopped"), probe(3000, 3000, "halted")])
        r, q = result["worst_by_worker_wall"]
        self.assertEqual(r["state_observations"], {"stopped": 1})
        self.assertEqual(q["state_observations"], {"halted": 1})
        self.assertIsNone(q["cpu_wall_ratio"])

    def test_crossing_probe_cannot_account_for_two_batches(self):
        result = analyze([ARM, span(), span(4, 3000, 4000)], [probe(1001, 3999)])
        self.assertEqual(result["batches_with_observations"], 0)
        self.assertEqual([r["largest_unsampled_gap_ns"] for r in result["worst_by_worker_wall"]], [2000, 1000])

    def test_threshold_arm_without_logged_slow_batches(self):
        result = analyze(["noise", ARM], [probe(0, 1)])
        self.assertEqual((result["slow_batches_logged"], result["all_probes"]), (0, 1))
        self.assertFalse(result["runtime_limit_reached"])

    def test_worst_row_limit_preserves_global_counts(self):
        result = analyze([ARM, span(), span(5, 9000, 14000)],
                         [probe(1300, 1320), probe(11111, 11120, "uninterruptible")], limit=1)
        self.assertEqual([r["ordinal"] for r in result["worst_by_worker_wall"]], [5])
        self.assertEqual(result["joined_probes"], 2)

    def test_state_filter_ranks_only_matching_batches_and_preserves_global_counts(self):
        spans = [ARM, span(1, 1000, 7000, 5990), span(2, 7000, 12000, 1200),
                 span(3, 12000, 16000, 5), span(4, 16000, 26000, "unavailable")]
        probes = [probe(1010, 1020), probe(7010, 7020, "waiting"),
                  probe(12010, 12020, "waiting"), probe(16010, 16020, "waiting")]
        result = worker.summarize(StringIO("\n".join(spans)),
                                  StringIO("\n".join([HEAD, *probes])), 1, state="waiting")
        self.assertEqual(result["joined_probes"], 4)
        self.assertEqual(result["batches_with_selected_state"], 3)
        self.assertEqual(result["batches_with_selected_state_and_cpu_time"], 2)
        self.assertEqual(result["selected_state"], "waiting")
        self.assertEqual(result["largest_observed_wall_minus_cpu"][0]["ordinal"], 3)
        self.assertEqual(result["largest_observed_wall_minus_cpu"][0]["wall_minus_cpu_ns"], 3995)
        self.assertEqual(result["worst_by_worker_wall"][0]["ordinal"], 4)

    def test_selected_state_preserves_signed_clock_skew_and_missing_cpu(self):
        spans = [ARM, span(1, 1000, 3000, 2004), span(2, 3000, 6000, "unavailable")]
        result = worker.summarize(StringIO("\n".join(spans)),
                                  StringIO("\n".join([HEAD, probe(1200, 1300), probe(4200, 4300)])),
                                  state="running")
        self.assertEqual(result["batches_with_selected_state"], 2)
        self.assertEqual(result["batches_with_selected_state_and_cpu_time"], 1)
        self.assertEqual(result["largest_observed_wall_minus_cpu"][0]["wall_minus_cpu_ns"], -4)

    def test_reject_wrong_telemetry_and_empty_sampling(self):
        for logs, probes in [
            ([], [probe(0, 1)]), ([span(), ARM], [probe(0, 1)]),
            ([ARM, ARM], [probe(0, 1)]), ([ARM], []),
            ([ARM], [probe(1, 2).replace("5,42,", "6,42,")]),
            ([ARM], [probe(1, 2).replace("5,42,", "5,41,")]),
            ([ARM], [probe(1, 2).replace("CLOCK_MONOTONIC_RAW", "CLOCK_MONOTONIC")]),
            ([ARM, span().replace("thread_id=42", "thread_id=43")], [probe(1, 2)]),
        ]:
            with self.subTest(logs=logs, probes=probes), self.assertRaises(ValueError):
                analyze(logs, probes)

    def test_reject_invalid_batch_measurement(self):
        for extra in [
            span().replace("wall_ns=2000", "wall_ns=1"), span(2, 10, 200),
            span().replace("ordinal=2", "ordinal=0"), span(3, 2000, 1999),
            span().replace("cpu_ns=120", "cpu_ns=-3"), span() + " cpu_ns=0",
            span(3, (1 << 64) - 1000, (1 << 64) + 1000),
        ]:
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                analyze([ARM, extra], [probe(1, 2)])
        for extra in [span(), span(3, 2999, 4000), span(1, 9000, 14000)]:
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                analyze([ARM, span(), extra], [probe(1, 2)])

    def test_reject_invalid_probe_measurement(self):
        for probes in [
            [probe(3, 2)], [probe(-1, 1)], [probe(1, 1 << 64)], [probe(0, 1, "unknown")],
            [probe(1, 1)] * 2, [probe(0, 5), probe(4, 7)], [probe(20, 30), probe(0, 6)],
            [probe(0, 1, priority=1 << 31)], [probe(0, 1) + ",bad"], ["5,42"],
        ]:
            with self.subTest(probes=probes), self.assertRaises(ValueError):
                analyze([ARM], probes)

    def test_log_limit_reached_is_visible(self):
        spans = [span(i + 1, 1000*i, 1000*(i + 1)) for i in range(129)]
        result = analyze([ARM, *spans[:128]], [probe(20, 30)])
        self.assertTrue(result["runtime_limit_reached"])
        with self.assertRaises(ValueError):
            analyze([ARM, *spans], [probe(20, 30)])


if __name__ == "__main__":
    unittest.main()
