"""Hand-calculated demand curves for two purchases and free encounters."""
import unittest

import torch

from blind_budget import PREMIUM, curve, fit


def incident():
    x = [[float(bool(mask & bit)) for bit in (1, 2, 4)]+[0.]*29 for mask in range(7)]
    return dict(expected=0, emitted=0, passed=False, x=x, causes=1,
                branches=[dict(hits=h) for h in (2, 0, 3, 5, 1, 1, 4)])


def gain(x):
    return x[..., 3:6]


class BudgetTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_default_dtype(torch.float64)

    def test_premium_changes_both_routes_but_only_actual_prices_are_paid(self):
        row = incident()
        row["x"][0][3:6] = [.4, .85, .1]
        row["x"][1][3:6] = [2., .70, 1.]
        row["x"][2][3:6] = [.30, 2., .1]

        def option(x):
            self.assertEqual(x[0, :3].tolist(), [.2, .65, .5])
            return torch.tensor([[-.7, .195, 0.]])

        demand, reward = curve([row], gain, option, .04, [20, 65, 50])
        # Cross then observe until the first-action margins cross at 43 1/3%.
        # From there to 80%, observe then test. At 80% stopping wins the tie.
        self.assertTrue({0, 40, 50, 65, 80}.issubset(PREMIUM))
        self.assertEqual(demand, [85 if 45*k < 1950 else 70 if k < 80 else 0 for k in PREMIUM])
        self.assertEqual(reward, [215 if 45*k < 1950 else -170 if k < 80 else 0 for k in PREMIUM])

    def test_second_purchase_also_accounts_for_future_demand(self):
        row = incident()
        row["x"][0][3:6] = [.8, 0., 0.]
        row["x"][1][3:6] = [0., .78, 0.]
        demand, reward = curve([row], gain, lambda x: x[:, :3]*0., 0., [20, 65, 50])
        self.assertEqual(demand, [85 if k < 20 else 20 if k < 300 else 0 for k in PREMIUM])
        self.assertEqual(reward, [215 if k < 20 else -220 if k < 300 else 0 for k in PREMIUM])

    def test_clock_counts_successes_and_bills_only_executed_probes(self):
        row = incident()
        row["x"][0][3:6] = [0., .66, 0.]
        success = dict(expected=0, emitted=0, passed=True)
        streams = [[row, success, success, success, row], [success]*5]
        budget, reward = fit(streams, lambda x: x[..., :3]*0., gain, lambda x: x[:, :3]*0., 0.)
        # Two failures each buy one extra hit below the break-even premium.
        self.assertEqual(budget["events"], 10)
        self.assertEqual(budget["premium"], PREMIUM)
        for quote, price in (("costly", 65), ("standard", 12)):
            self.assertEqual(budget[quote], [2*price if price*(100+k) < 6600 else 0 for k in PREMIUM])
            self.assertEqual(reward[quote], [200-2*price if price*(100+k) < 6600 else 0 for k in PREMIUM])


if __name__ == "__main__":
    unittest.main()
