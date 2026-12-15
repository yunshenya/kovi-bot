"""Hand-priced purchases on short feedback streams."""
import unittest
from unittest.mock import patch

import torch

import blind_repeat_train as fit
from test_blind_budget import incident

FREE = dict(events=1, premium=[0], costly=[1])
KEY = (1., 0., 1.)


def observe(tick, value=.24, hit=1, key=KEY):
    return tick, key, [[value, 0., 0.]]+[[0.]*3]*6, [1, 1+hit, 0, 0, 0, 0, 0]


class RepeatCalibrationTests(unittest.TestCase):
    def test_only_executed_matching_channels_refresh_the_five_device_clock(self):
        def run(events):
            return fit.simulate(events, FREE, 0, 10)

        events = [observe(0), observe(5)]
        self.assertEqual(run(events), (80, 0, 0))
        # A rejected purchase does not restart the clock. The new signature
        # at 7 and the new channel at 8 are independent of the match at 6.
        cross = (8, KEY, [[0., .66, 0.]]+[[0.]*3]*6, [0, 0, 1, 0, 0, 0, 0])
        events += [observe(6), observe(7, key=(1., 0., 0.)), cross]
        self.assertEqual(run(events), (275, 0, 0))
        events += [observe(9, .31), observe(14, .30), observe(15)]
        self.assertEqual(run(events), (435, 1, 0))
        self.assertEqual(run([observe(0), observe(1, .30+5e-13)]), (80, 0, 0))

    def test_second_purchase_compares_with_removing_just_the_repeated_channel(self):
        # Only the actually reachable prefixes are supplied. The first cross
        # succeeds. On device 5 cross adds nothing beyond a newly bought test.
        first = (0, KEY, {0: [0., 1., 0.], 2: [0.]*3}, [0, 0, 1, 0, 0, 0, 0])
        gains = {0: [0., 0., .9], 4: [0., .8, 1.5]}
        second = (5, KEY, gains, [0, 0, 4, 0, 2, 0, 2])
        self.assertEqual(fit.simulate([first, second], FREE, 0, 10), (120, 1, 1))
        self.assertEqual(fit.simulate([first, second], FREE, 0, 20), (185, 0, 0))
        # Change the unseen outcome for cross alone. Neither the chosen
        # action nor the marginal contribution of cross after test changes.
        second[-1][2] = 0
        self.assertEqual(fit.simulate([first, second], FREE, 0, 10), (120, 1, 1))
        second[-1][6] = 3
        self.assertEqual(fit.simulate([first, second], FREE, 0, 10), (220, 1, 0))

    def test_cash_is_only_debited_at_face_value_even_on_the_last_tick(self):
        budget = dict(events=1, premium=[0, 51], costly=[1000, 0])
        # 51 * 50 // 100 is 25. Use the device tick, not failure position.
        self.assertEqual(fit.simulate([observe(178, .2505)], budget, 50, 0), (80, 0, 0))
        self.assertEqual(fit.simulate([observe(178)], budget, 50, 0), (0, 0, 0))
        self.assertEqual(fit.simulate([observe(179)], budget, 50, 0), (80, 0, 0))
        # Twelve tests at 50 cents exhaust the wallet. The 25% premium
        # and 10-cent repeat fee affect admission but neither consumes cash.
        events = [(t, KEY, [[0., 0., .73]]+[[0.]*3]*6, [0, 0, 0, 0, 1, 0, 0]) for t in range(13)]
        self.assertEqual(fit.simulate(events, budget, 50, 10), (600, 11, 0))

    def test_grid_penalizes_only_wasted_repeats_and_breaks_ties_in_grid_order(self):
        # Four repeats buy one more hit at a cost of 80. Three are wasted.
        # The extra 20 cents of profit do not cover their 45-cent penalty.
        events = [observe(t, hit=int(t < 2)) for t in range(5)]
        chosen, grid = fit.select([events, events], FREE)
        self.assertEqual(len(grid), 45)
        self.assertEqual(grid[0], dict(scale=0, fee=0, net_cents=200, repeats=8, wasted=6, objective=110))
        self.assertEqual(chosen, dict(scale=0, fee=5, net_cents=160, repeats=0, wasted=0, objective=160))

    @patch.object(fit, "head")
    @patch.object(fit, "restore")
    def test_prepare_preserves_device_clock_quotes_and_failure_order(self, restore, head):
        self.addCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_default_dtype(torch.float64)
        restore.return_value = lambda x: x[..., :3]*0.

        def bonus(x):
            self.assertEqual(x[:, :3].tolist(), [[.2, .65, .5]]*3)
            return torch.tensor([[.25, -.5, .5]]*3)

        head.side_effect = [lambda x: x[..., 6:9], bonus]

        def failure(tick, tag):
            r = dict(incident(), tick=tick)
            for k, x in enumerate(r["x"]):
                x[3:9] = [*KEY, tag, k, 0.]
            return r

        def stream(*failures):
            return [failure(i, tag) if tag else dict(expected=0, emitted=0, passed=True, tick=i)
                    for i, tag in enumerate(failures)]

        streams = [stream(0, 1, 2, 0, 0), stream(0, 0, 0, 0, 0), stream(3, 0, 0, 0, 0)]
        model = dict(observer=dict(context={}), reserve=.125)
        batch = fit.prepare(streams, model)
        restore.assert_called_once_with({}, 22, 3)
        self.assertEqual([len(s) for s in batch], [2, 0, 1])
        for tag, (tick, key, gains, hits) in enumerate(batch[0]+batch[2], 1):
            self.assertEqual((tick, key), ((1, 2, 0)[tag-1], KEY))
            self.assertEqual(gains[0], [tag+.125, -.125, .375])
            self.assertEqual(gains[1:], [[tag, k, 0.] for k in range(1, 7)])
            self.assertEqual(hits, [2, 0, 3, 5, 1, 1, 4])


if __name__ == "__main__":
    unittest.main()
