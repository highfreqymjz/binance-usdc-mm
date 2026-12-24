from pathlib import Path
from tempfile import TemporaryDirectory
from pending_service import tape, strict_interior
from conditional_score import endpoints, policy_audit
import math
import unittest
from pending_service import pending
from conditional_score import realized,score
import numpy as np


class ConditionalTests(unittest.TestCase):
    def test_quote_selection_uses_forecast_even_if_future_loss(self):
        audit = policy_audit([(2., -5., -9., -5., True),
                              (1., 0., -3., 0., False),
                              (0., 10., 10., 12., True)])
        selected = audit['positive_forecast']
        self.assertEqual((selected['n'], selected['filled']), (2, 1))
        self.assertEqual((selected['lower'], selected['gross'], selected['upper']),
                         (-12., -5., -5.))
        self.assertEqual(audit['all']['gross'], 5.)
        self.assertEqual(policy_audit([])['positive_forecast'], {'n': 0})

    def test_last_quote_of_stop_millisecond_is_label_only(self):
        rows=[[1,[3,4],10],[2,[4,5],20],[2,[3,4],21]]
        self.assertEqual(list(endpoints(rows))[0],(rows[0],2,[3,4],20))

    def test_strict_prints_exclude_both_ambiguous_endpoints(self):
        times=[2,2,3,4,4,5]
        self.assertEqual(strict_interior(times,1,4),(1,2,3))
        self.assertIsNone(strict_interior(times,1,5))
        self.assertIsNone(strict_interior(times,0,3))

    def test_one_millisecond_pending_exposure(self):
        with TemporaryDirectory() as d:
            root=Path(d)
            (root/'data10').mkdir()
            (root/'data10/stages.tsv').write_text('h\nh\n0 0 0 0 10\n0 0 0 0 11\n')
            (root/'wire10.tsv').write_text(
                '0 0 2 bookTicker 1 2 3 4 - - - -\n'
                '0 0 1 aggTrade - - - - 1 1 2 0.001\n')
            self.assertEqual(list(tape(root)),[(11,1,0,1,1)])

    def test_hidden_quantity_and_latency_must_stay_paired(self):
        # Same delay and quantity marginals, different pending inventory.
        a=pending({(0,1):1,(100,10):1},50,20)
        b=pending({(0,10):1,(100,1):1},50,20)
        self.assertEqual(a[0],b[0])
        self.assertAlmostEqual(a[0],1-math.exp(-0.5))
        self.assertEqual(a[1:],(5.,75.))
        self.assertEqual(b[1:],(.5,.75))

    def test_pending_no_frontier_or_no_exposure(self):
        with self.assertRaises(ValueError):
            pending({},0,0)
        self.assertEqual(pending({(10,2):4},0,1),(0.,0.,0.))
        self.assertEqual(pending({(10,0):4},5,1),(0.,0.,0.))

    def test_same_mid_mean_opposite_fill_prices(self):
        y=np.array([realized([2,0],-1),realized([0,2],1)])
        result=score(y,dict(state=y.mean(axis=0)),np.array([.5,.5]))
        self.assertEqual(result['actual']['conditional'],[-1.,1.])
        self.assertEqual(result['state']['gross'],-1.)
        self.assertEqual(result['state']['conditional_mse'],[0.,0.])

    def test_global_trade_prefix_excludes_opposite_only_fill(self):
        from conditional_score import prefix_fills,paired_bounds
        fills=prefix_fills([0,0],[(5,1,100,1),(5,0,101,1)],(100,101),1,[0,0])
        self.assertEqual(fills,[(0,0),(1,0),(1,1)])
        # A sell alone would have value 2.5 and is impossible.
        self.assertEqual(paired_bounds(fills,.5,-2,[]),[[-1.5,1.]])
        self.assertEqual(prefix_fills([0,0],[(5,1,100,2)],(100,101),1,[1,0]),[(0,0),(1,0)])
