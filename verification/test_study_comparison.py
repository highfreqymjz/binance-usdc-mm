import unittest

if __package__:
    from .study_comparison import imbalance_forecasts
else:
    from study_comparison import imbalance_forecasts


class ComparisonClock(unittest.TestCase):
    def test_delayed_label_and_horizon_overlap(self):
        def label(start, end, seen, y):
            return dict(start_ns=start, end_ns=end, available_ns=seen, imbalance=1., y=y)

        rows = [label(0, 10, 30, 2.), label(11, 21, 22, 4.),
                label(23, 33, 33, 6.), label(30, 40, 40, 8.),
                label(31, 36, 36, 10.)]
        pred = list(imbalance_forecasts(rows))
        self.assertEqual(pred[:4], [None, None, 4., 3.])
        self.assertAlmostEqual(pred[4], 3.)
        self.assertEqual(list(imbalance_forecasts(rows, pool=True)), [None, None, 4., 3., 3.])

    def test_installed_skill_without_challenger(self):
        if __package__:
            from .study_comparison import paired
        else:
            from study_comparison import paired
        score = paired([dict(y=2.,M2=1.,M0=0.,M1=None,M3=None,micro=None)])
        self.assertEqual(score['paired'],0)
        self.assertEqual(score['pairwise']['M0']['M2_skill'],0.75)
        self.assertIsNone(score['pairwise']['M3']['M2_skill'])

    def test_four_models_do_not_require_microprice(self):
        if __package__:
            from .study_comparison import paired
        else:
            from study_comparison import paired
        score = paired([dict(y=2.,x=1.,e_n=0.,e_j=1.,M2=1.,M0=0.,M1=0.,M3=1.,micro=None)])
        self.assertEqual(score['paired'],1)
        self.assertEqual(score['pairwise']['micro']['n'],0)

    def test_joint_vs_mid_survives_missing_imbalance(self):
        if __package__:
            from .study_comparison import paired
        else:
            from study_comparison import paired
        out = paired([dict(y=2.,M2=0.,M0=0.,M1=None,M3=1.,micro=None)])
        self.assertEqual(out['direct']['M3_vs_M0']['skill'],.75)
        self.assertEqual(out['direct']['M3_vs_M1']['n'],0)

    def test_overlap_weights_and_late_settlement(self):
        rows = [dict(start_ns=i,end_ns=i+h,available_ns=i+h+lag,imbalance=x,y=y)
                for i,h,lag,x,y in [(0,4,1,.5,2),(6,8,0,1.,-3),(16,6,9,1.,1),
                                    (23,7,0,1.,-1),(35,5,0,-1.,0)]]
        for r, prediction in zip(rows,imbalance_forecasts(rows)):
            h = r['end_ns']-r['start_ns']
            xx = xy = 0.
            for l in rows:
                if l['available_ns'] <= r['start_ns']:
                    t = l['end_ns']-l['start_ns']
                    w = min(h,t)/max(h,t)
                    xx += w*l['imbalance']**2
                    xy += w*l['imbalance']*l['y']
            if xx:
                self.assertAlmostEqual(prediction,r['imbalance']*xy/xx)
            else:
                self.assertIsNone(prediction)
