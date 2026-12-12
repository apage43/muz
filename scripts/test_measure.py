import unittest

from measure import compare, summary


class Measurements(unittest.TestCase):
    def test_nearest_rank_and_observed_variability(self):
        old = summary([{"wall_ms": n} for n in range(20, 0, -1)])
        self.assertEqual(old["wall_ms"]["p50"], 10)
        self.assertEqual(old["wall_ms"]["p95"], 19)

        def report(row):
            return {"machine": {}, "measurements": {"8.live": row}}

        self.assertFalse(compare(report(old), report(summary([{"wall_ms": 37}]))))
        self.assertTrue(compare(report(old), report(summary([{"wall_ms": 38}]))))

        self.assertEqual(compare(report(old), report(summary([{"parts_ms": 1}]))),
                         ["8.live parts_ms has no baseline"])

    def test_different_settings_and_unstable_audio(self):
        with self.assertRaises(ValueError):
            compare({"machine": "a"}, {"machine": "b"})
        with self.assertRaises(ValueError):
            summary([{"telemetry": [1.0]}, {"telemetry": [2.0]}])

    def test_fixed_capture_metrics_must_match_across_runs(self):
        with self.assertRaises(ValueError):
            summary([{"true_peak": 1.0}, {"true_peak": 1.5}])


if __name__ == "__main__":
    unittest.main()
