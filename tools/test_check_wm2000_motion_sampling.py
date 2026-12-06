import unittest
from fractions import Fraction

from check_wm2000_motion_sampling import CPU_CLOCK_HZ, display_ticks, measure, projected_pose


class MotionSamplingTests(unittest.TestCase):
    def test_nonintegral_refresh_keeps_phase_between_pose_pairs(self):
        end = CPU_CLOCK_HZ // 30
        rate = Fraction(144)
        first = display_ticks(0, end, rate, 0)
        second = display_ticks(end, 2 * end, rate, 0)
        self.assertEqual(len(first), 4)
        self.assertEqual(len(second), 5)
        self.assertEqual(first + second, display_ticks(0, 2 * end, rate, 0))
        self.assertEqual(second[0] - first[-1], Fraction(CPU_CLOCK_HZ, 144))

    def test_display_ticks_exclude_both_endpoints(self):
        end = CPU_CLOCK_HZ // 30
        self.assertEqual(display_ticks(0, end, 120, 0),
                         [Fraction(end, 4), Fraction(end, 2), Fraction(3 * end, 4)])
        self.assertEqual(display_ticks(0, end, 30, 0), [])

    def test_perspective_divide_happens_after_interpolation(self):
        a, b = [[0, 0, 1, 1]], [[6, 3, 3, 3]]
        self.assertEqual(projected_pose(a, b, Fraction(0)), [["0", "0", "1"]])
        self.assertEqual(projected_pose(a, b, Fraction(1, 2)), [["3/2", "3/4", "1"]])
        self.assertEqual(projected_pose(a, b, Fraction(1)), [["2", "1", "1"]])

    def test_irregular_ticks_preserve_a_stationary_mesh(self):
        endpoint = {"clip_xyzw_q16": [[0, 0, 1, 1], [0, 1, 1, 1], [1, 0, 1, 1]],
                    "src_vertex_sha256": "a" * 64, "source_triangle_count": 1}
        pair = {"schema": "fn64.private.wm2000-clip-pair-v1",
                "endpoints": [dict(endpoint, vi_retrace_cycle=t) for t in (100, 130)],
                "pre_cull_mesh": {"triangles": [[0, 1, 2]]}}
        result = measure(pair, [], 0, [101, 117, 129])
        samples = result["observed_samples"]
        self.assertEqual([s["weight"] for s in samples], ["1/30", "17/30", "29/30"])
        self.assertEqual(len({s["projected_xyz_sha256"] for s in samples + result["endpoints"]}), 1)
        with self.assertRaisesRegex(ValueError, "increase"):
            measure(pair, [], 0, [120, 119])


if __name__ == "__main__":
    unittest.main()
