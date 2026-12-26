import unittest

from live_openings import components


class Accounting(unittest.TestCase):
    def test_spread_stress_is_not_charged_twice(self):
        row = dict(centered_cash=3, terminal_mark=-2, risk=0.25,
                   hold_score=-0.5, liquidation_spread_cost=2)
        target = dict(action_accounts=[None, row] + [None]*7)
        self.assertEqual(list(components(target)), [(1, (3, -2, -0.25, 0.5))])

    def test_legacy_and_unknown(self):
        self.assertEqual(list(components({})), [])
        old = dict(lifecycle=dict(opening=dict(components=[None, [1], [2]])))
        self.assertEqual(list(components(old)), [(2, None), (6, [1]), (8, [2])])
