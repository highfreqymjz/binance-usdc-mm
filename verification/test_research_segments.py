from unittest import TestCase
from research_segments import segments


def observation(t, basis, n, adverse):
    common = dict(windows=n, mid_mse=2, micro_mse=4, hawkes_mse=1)
    signal = dict(sum_x=0,sum_y=0,sum_xx=n,sum_yy=2*n,sum_xy=n,signed_n=n,hits=n)
    flow = dict(windows=0, lots=0, change_ticks=0, lots_change_ticks=0)
    panel = dict(error_ticks2=dict(windows=0, count_ss=0, mapping_ss=0, twice_cross=0, total_ss=0),
                 normal_flow_bid_ask=[flow, flow], paired_models=0, m0_m1_m2_m3_ss=[0]*4,
                 signal=signal,matured=n,common=common,moving=dict(windows=0),
                 consumption_bid_ask=[dict(n=n,sum_y=n*adverse),dict(n=0)])
    return dict(as_of_ns=t*10**9, intervals=[dict(basis=basis,comparison=panel,selected_at_origin=False,selected_windows=[])])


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

    def test_published_mid_and_raw_forecast_have_distinct_losses(self):
        sample = observation(0, "a", 1, 0)
        sample["intervals"][0].update(selected_at_origin=True, selected_windows=[[0, 100, 1, 0, -1]])
        _, total = segments([sample], 1, True)
        self.assertEqual(total["selected"]["published_vs_mid"], 0)
        self.assertEqual(total["selected"]["raw_vs_mid"], -3)
        self.assertEqual(total["selected"]["mid_wins"], 1)

    def test_missing_evidence_cannot_be_read_as_zero_loss(self):
        sample = observation(0, "a", 1, 0)
        del sample["intervals"][0]["comparison"]["error_ticks2"]
        with self.assertRaises(KeyError):
            list(segments([sample], 1))

    def test_regression(self):
        with self.assertRaises(ValueError):
            list(segments([observation(2,"a",1,0),observation(1,"a",1,0)],4))

    def test_signed_attribution_and_block_uncertainty(self):
        rows = [observation(i, "a", 1, 0) for i in (0, 4)]
        for i, sample in enumerate(rows):
            panel = sample["intervals"][0]["comparison"]
            panel.update(paired_models=1, m0_m1_m2_m3_ss=[2, 1, 2*i, 2],
                         error_ticks2=dict(windows=1, count_ss=9, mapping_ss=4,
                                           twice_cross=-12, total_ss=1))
        total = list(segments(rows, 4))[-1]
        self.assertEqual(total["error_ticks2"]["twice_cross"], -12)
        self.assertEqual(total["gain_vs_mid_block_se"], [0., 1., 0.])
