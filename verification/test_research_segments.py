from unittest import TestCase
from research_segments import segments


def observation(t, basis, n, adverse):
    common = dict(windows=n, mid_mse=2, micro_mse=4, hawkes_mse=1)
    signal = dict(sum_x=0,sum_y=0,sum_xx=n,sum_yy=2*n,sum_xy=n,signed_n=n,hits=n)
    panel = dict(signal=signal,matured=n,common=common,moving=dict(windows=0),
                 consumption_bid_ask=[dict(n=n,sum_y=n*adverse),dict(n=0)])
    return dict(as_of_ns=t*10**9, intervals=[dict(basis=basis,comparison=panel)])


class ResearchSegments(TestCase):
    def test_retired_and_active_intervals(self):
        a = observation(0,"a",2,-1)
        b = observation(5,"b",1,2)
        b["intervals"].extend(observation(4,"a",1,-4)["intervals"])
        first, second, total = segments([a,dict(as_of_ns=1,intervals=[]),b],4)
        self.assertAlmostEqual(total["signal"]["correlation"],2**-.5)
        self.assertEqual(total["signal"]["slope"],1.)
        self.assertEqual(first["common"]["n"],2)
        self.assertEqual(second["common"]["n"],2)
        self.assertEqual(total["bid"]["adverse_ticks"],-1)
        self.assertIsNone(total["ask"]["skill"])
        self.assertIsNone(total["moving"]["hawkes_vs_mid"])

    def test_selected_before_outcome(self):
        a = observation(0,"a",2,-1)
        b = observation(1,"a",3,1)
        a["intervals"][0]["selected_at_origin"] = True
        b["intervals"][0]["selected_at_origin"] = False
        _, total = segments([a,b],4,True)
        self.assertEqual(total["common"]["n"],2)

    def test_regression(self):
        with self.assertRaises(ValueError):
            list(segments([observation(2,"a",1,0),observation(1,"a",1,0)],4))
