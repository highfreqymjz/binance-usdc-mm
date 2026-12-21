from unittest import TestCase
from service_quality import observations, optimal_block, summarize, joint_value


def book(t, qty, shift=0):
    return dict(transaction_ms=t, sequence=t, receive_ns=t,
                book=dict(bid=99+shift, ask=101+shift, bid_quantity=qty, ask_quantity=5))


def trade(t, qty):
    return dict(transaction_ms=t, sequence=t, receive_ns=t,
                trade=dict(side=-1, price=99, quantity=qty if qty is not None else 1, normal_quantity=qty))


class ServiceQuality(TestCase):
    def test_one_label_for_two_prints_and_zero_window(self):
        events = [book(1, 6), trade(2, 2), book(2, 5), book(3, 2, -1), trade(3, 2),
                  book(4, 2), book(6, 2, 1), book(8, 2), trade(9, 1)]
        windows = [(1, 2, 100, 0, 0, -1), (4, 2, 100, 0, 0, 1)]
        rows = list(observations(events, windows, 1, 1))
        ask, bid = summarize(rows)
        self.assertEqual(bid["windows"], 2)
        self.assertEqual(bid["mean_service"], 1.5)
        self.assertEqual(bid["signed_covariance"], -1.5)
        self.assertEqual(bid["published_residual_ticks"], -1.)
        self.assertIsNone(ask["published_residual_ticks"])

    def test_missing_quantity_or_already_visible_is_not_zero(self):
        for events in ([book(1, 6), trade(2, None), book(2, 5), book(8, 2), trade(9, 1)],
                       [book(1, 6), book(2, 5), dict(trade(2, 1), receive_ns=3),
                        book(8, 2), trade(9, 1)]):
            values = list(observations(events, [(2 if len(events)>1 and "book" in events[1] else 1,
                                                2, 100, 0, 0, 1)], 1, 1))
            self.assertIsNone(values[0]["service_lots"])

    def test_wrong_terminal_or_reversed_clock_cannot_supply_service(self):
        events = [book(1, 6), trade(2, 2), book(2, 5), book(8, 2), trade(9, 1)]
        windows = [(1, 2, 100, 0, 0, -1)]
        self.assertTrue(all(r["censored"] == "unmatched_price_cut"
                            for r in observations(events, windows, 1, 1)))
        events[-1]["receive_ns"] = 7
        with self.assertRaises(ValueError):
            list(observations(events, windows, 1, 1))

    def test_nonbinary_probabilities_leave_flat_tail(self):
        atoms = [(0.1, 1, 0.3), (0.2, 2, 0.1), (0.7, 3, 0.2)]
        self.assertEqual(optimal_block(atoms, 4, 10**9, lambda n: 0)[0], 4)

    def test_both_sides_share_inventory_and_old_legs_retain_prices(self):
        potential = lambda q: q*q
        paired = [(1., 100, [(1, 99), (1, 98), (-2, 101)], 0.25)]
        self.assertEqual(joint_value(paired, 0, potential), 4.75)
        adverse = [(0.5, 99, [(1, 99.5)], 0), (0.5, 101, [], 0)]
        self.assertEqual(joint_value(adverse, 0, lambda q: 0), -0.25)
        with self.assertRaises(ValueError):
            joint_value(adverse[:1], 0, potential)

    def test_piecewise_search_matches_exhaustive_even_with_sign_reversal(self):
        cost = lambda n: 0.005*n*n
        for atoms in ([(0.5, 0, 1.5), (0.5, 100, -0.5)],
                      [(0.75, 6, -2.), (0.25, 100, 1.)],
                      [(0.5, 3, 1.), (0.25, 15, 0.5), (0.25, 33, -0.1)]):
            for m in (1, 9, 75):
                for cap in (0, 4, 17, 100):
                    n, value = optimal_block(atoms, m, cap, cost)
                    exact = max((sum(p*(min(k, v)*edge-cost(min(k, v))) for p, v, edge in atoms), -k)
                                for k in [0, *range(m, cap+1)])
                    self.assertEqual(n, -exact[1])
                    self.assertAlmostEqual(value, exact[0])

    def test_exhaustive_two_atom_laws(self):
        from itertools import product

        def cost(k):
            return k*k/8

        for a, b, c, d in product(range(5), range(5), range(-3, 5), range(-3, 5)):
            atoms = [(0.25, a, c), (0.75, b, d)]
            for minimum, cap in product(range(1, 8), range(8)):
                n, value = optimal_block(atoms, minimum, cap, cost)
                exact = max((sum(p*(min(k, s)*edge-cost(min(k, s))) for p, s, edge in atoms), -k)
                            for k in [0, *range(minimum, cap+1)])
                self.assertEqual((value, -n), exact)
