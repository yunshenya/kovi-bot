"""Hand-scored selective claims, rotating prices and whole-stream review bounds."""
import unittest

import drift_review as review


def trial(stream, tick, confidence, *, learning=False, agree=True, correct=True, accepted=True):
    d = dict(prediction=5, cause=5 if accepted else None, confidence=confidence)
    # Off-schedule choices must not be counted as extra calibration claims.
    runs = [dict(dynamic=dict(d, cause=5, confidence=.97), second_opinion=1) for _ in range(3)]
    runs[tick % 3] = dict(dynamic=d, second_opinion=5 if agree else 1)
    return dict(stream=stream, tick=tick, passed=False, prior=dict(learning=learning),
                causes=5 if correct else 1, runs=runs)


class ReviewTests(unittest.TestCase):
    def test_bins_use_learning_and_independent_agreement_before_truth(self):
        for p, bin_id in ((.59999, None), (.60, 0), (.74999, 0), (.75, 1), (.89999, 1), (.90, 2), (1., 2)):
            for learning, agree in ((False, False), (False, True), (True, False), (True, True)):
                row = trial(1, 0, p, learning=learning, agree=agree, correct=False)
                expected = None if bin_id is None else (int(learning), int(agree), bin_id)
                self.assertEqual(review.cell(row, row["runs"][0]), expected)
        row = trial(1, 0, .99, accepted=False)
        self.assertIsNone(review.cell(row, row["runs"][0]))

    def test_only_one_quote_per_failure_advancing_with_receipt_time(self):
        rows = [trial(3, i, p, correct=i != 2) for i, p in enumerate((.62, .62, .77, .93, .62))]
        rows[1]["passed"] = True
        rows.append(trial(3, 5, .95, accepted=False))
        rows.append(trial(3, 6, .55))
        allow, stats = review.fit([rows])
        self.assertEqual(stats["n"][0], [[0, 0, 0], [2, 1, 1]])
        self.assertEqual(stats["correct"][0][1], [2, 0, 1])
        self.assertEqual(stats["streams"][0][1], [1, 1, 1])
        self.assertEqual(stats["lower"][0][1], [1., 0., 1.])
        self.assertEqual(stats["lower"][1][0], [0., 0., 0.])
        self.assertFalse(any(allow[0][1]))

    def test_minimum_claims_distinct_streams_and_accuracy_are_inclusive(self):
        streams = []
        for i in range(10):
            rows = [trial(i, j, .60, correct=j < 4) for j in range(5)]
            rows.extend(trial(i, j, .75) for j in range(5, 10 if i else 9))
            if i:
                rows.extend(trial(i, j, .90) for j in range(10, 16))
            rows.extend(trial(i, j, .95, learning=True, agree=False, correct=j < 20) for j in range(16, 22))
            streams.append(rows)
        allow, stats = review.fit(streams)
        self.assertEqual(stats["n"][0][1], [50, 49, 54])
        self.assertEqual(stats["correct"][0][1], [40, 49, 54])
        self.assertEqual(stats["streams"][0][1], [10, 10, 9])
        self.assertEqual(stats["lower"][0][1], [.8, 1., 1.])
        self.assertEqual(allow[0][1], [True, False, False])
        self.assertEqual(stats["lower"][1][0][2], 4/6)
        self.assertFalse(allow[1][0][2])

    def test_whole_stream_resampling_preserves_strata_and_penalizes_clustered_errors(self):
        # Five errors occur together in one stream. A singleton stratum keeps
        # the bad stream once. In one pooled stratum its 95th percentile is
        # three copies under the fixed draws, lowering accuracy to 35/50.
        good = [[trial(4*i, t, .80, learning=True) for t in range(5)] for i in range(1, 10)]
        for bad, bound, accepted in ((1, .9, True), (0, .7, False)):
            errors = [trial(bad, t, .80, learning=True, correct=False) for t in range(5)]
            allow, stats = review.fit([errors, *good])
            self.assertEqual(stats["correct"][1][1][1], 45)
            self.assertEqual(stats["lower"][1][1][1], bound)
            self.assertEqual(allow[1][1][1], accepted)


if __name__ == "__main__":
    unittest.main()
