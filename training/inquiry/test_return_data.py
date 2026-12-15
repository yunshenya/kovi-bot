"""Hand-built visit calendars and receipt prefixes. No fitted artifacts required."""
from hashlib import sha256
import unittest
from unittest.mock import patch

import return_data as data
from test_audit import failure, stream


def route(i=3, seed=17, held=False, compact=True):
    modes = [["repeat"]*3, ["replace"]*3, ["gradual"]*3, ["gradual", "replace", "repeat"]]
    phases = ["first"]*3+modes[i % 4]
    old = [2, 0, 1]
    families = ["normal", "both", "cycle" if held else "ring"]
    rows = []
    for visit, site in enumerate([2, 0, 1, 2, 0, 2]):
        phase = phases[visit]
        source = old[site]
        target = (source+int(phase in ("gradual", "replace"))) % 3
        old[site] = target
        for j in range(30):
            t = 30*visit+j
            mix = min(1., j/(19 if held else 15)) if phase == "gradual" else 1.
            wid = (seed << 32) | ((i*180+t) << 14) | (int(held) << 13) | 7
            rows.append(dict(stream=i, site=site, world=wid, tick=t, phase=phase, from_id=source,
                             to_id=target, mix=mix, family=families[target if mix > .5 else source],
                             expected=0, emitted=2, passed=t != 0))
    if not compact:
        rows[0].update(failure())
    return rows


class ReturnDataTests(unittest.TestCase):
    def test_route_rejects_wrong_site_endpoints_mixtures_and_cross_split_devices(self):
        for i in range(4):
            for held in (False, True):
                data.validate(route(i, held=held), 17, i, held, True)
        rows = route()
        with self.assertRaisesRegex(ValueError, "incomplete site route"):
            data.validate(rows[:-1], 17, 3, False, True)
        # Tick 90 still uses the previous sensor regime. At 105 only mapping
        # remains. The sixth visit must remember A's new endpoint.
        for j, delta in [(90, dict(family="ring")), (105, dict(family="both")), (91, dict(mix=1/19)),
                         (150, dict(from_id=1)), (120, dict(phase="gradual")), (158, dict(to_id=1)),
                         (17, dict(site=1)), (2, dict(stream=1)), (1, dict(tick=True)), (2, dict(tick=1)),
                         (3, dict(mix=True)), (34, dict(family="combined")), (42, dict(expected=4)),
                         (9, dict(world=rows[9]["world"]+8192)), (89, dict(passed=1))]:
            with self.subTest(j=j, delta=delta), self.assertRaises(ValueError):
                data.validate(rows[:j]+[dict(rows[j], **delta)]+rows[j+1:], 17, 3, False, True)
        shifted = route()
        for r in shifted[30:35]:
            r.update(site=2, from_id=1, to_id=1, family="both")
        with self.assertRaisesRegex(ValueError, "invalid visit"):
            data.validate(shifted, 17, 3, False, True)
        # Site C is never visited again. A duplicate initial regime would
        # therefore pass the per-site endpoint check.
        for r in rows[60:90]:
            r.update(from_id=1, to_id=1, family="both")
        with self.assertRaisesRegex(ValueError, "initial regimes"):
            data.validate(rows, 17, 3, False, True)

    @patch.object(data.subprocess, "check_output")
    def test_compact_streams_and_expanded_failure_receipts(self, read):
        for seed, compact, mode in ((30103, True, "return-receipts"), (30109, False, "return-fit")):
            groups = [route(i, seed, compact=compact) for i in range(2)]
            read.return_value = stream(groups[0]+groups[1])
            actual, audit = data.population("fixture", seed, 2)
            read.assert_called_with(["fixture", mode, str(seed), "2"])
            self.assertEqual(actual, groups)
            self.assertEqual(audit, dict(seed=seed, streams=2, events=360, failures=2,
                                         sha256=sha256(read.return_value).hexdigest()))
        for compact, j, bad in ((True, 0, dict(causes=4)), (False, 0, dict(expected=1)),
                                (False, 0, dict(emitted=3)), (False, 1, dict(readings=[1, 1, 1]))):
            rows = route(compact=compact)
            rows[j].update(bad)
            with self.subTest(bad=bad), self.assertRaisesRegex(ValueError, "inquiry|receipt mismatch"):
                data.validate(rows, 17, 3, False, compact)

    def test_prefix_and_archive_keep_only_preceding_receipts(self):
        rows = [dict(expected=0, emitted=v//2, passed=bool(v % 2)) for v in [2]+[1]*6+[0]*15]
        sequence = list(data.inputs(rows))
        self.assertEqual(len(sequence), 23)
        self.assertEqual(sequence[0], [0.]*13)
        self.assertEqual(sequence[1], [0., 0., 1., 0.]*2+[0., 0., .2, 0., .05])
        self.assertEqual(sequence[6][4:8], [0., 5/6, 1/6, 0.])
        self.assertEqual(sequence[7][:8], [0., 6/7, 1/7, 0., 0., 1., 0., 0.])
        self.assertAlmostEqual(sequence[7][9], 1-.8**6)
        self.assertAlmostEqual(sequence[7][10], .2*.8**6)
        self.assertEqual(sequence[-1][:4], [15/22, 6/22, 1/22, 0.])
        self.assertEqual(sequence[-1][-1], 1.)
        probe = [0.]*8+[.125, .375, .25, 0., .4]
        self.assertEqual(data.context(probe, [.2, .3, .5]), [.2, .3, .5, .375, .25, .4])
        self.assertEqual(data.regime(dict(from_id=1, to_id=0, mix=.25)), [.25, .75, 0.])
        self.assertEqual(data.regime(dict(from_id=2, to_id=2, mix=1.)), [0., 0., 1.])


if __name__ == "__main__":
    unittest.main()
