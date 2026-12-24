import unittest
from durability import robust_band,diagnostic
from reversal import impact_clusters


class Durability(unittest.TestCase):
    def test_tail_winner_without_replication_is_not_support(self):
        self.assertIsNone(robust_band([(3,4),(10,-100)]))
        self.assertEqual(robust_band([(3,4),(10,5),(10,6)]),10)

    def test_endpoints_dominate_all_intermediate_ticks(self):
        rows=[(1,4),(2,3),(6,4),(6,-3),(12,1),(11,1)]
        def score(d):
            v=[d-c for x,c in rows if x>=d]
            return sum(v)-max([0]+v)
        self.assertEqual(score(robust_band(rows)),max(map(score,range(13))))

    def test_deepest_fill_per_side_and_no_future_label(self):
        books=[(1,2,(103,101),()),(5,6,(99,97),())]
        trades=[(3,1,101,2),(3,1,98,2),(3,0,104,1),(5,1,96,2)]
        self.assertEqual(list(impact_clusters(books,trades)),[(4,4),(2,-4)])

    def test_no_support_distinct_from_zero_cost(self):
        self.assertIsNone(diagnostic([(1,0)],2)['cost'])
        self.assertEqual(diagnostic([(1,0)],1)['cost'],0)

    def test_exit_consumes_bids_for_long_and_asks_for_short(self):
        from terminal_depth import sweep
        book=[{99:2,98:1},{101:1,103:2}]
        self.assertEqual(sweep(3,book),(296,2))
        self.assertEqual(sweep(-3,book),(-307,2))
        self.assertIsNone(sweep(-4,book))
        self.assertEqual(sweep(0,book),(0,0))
