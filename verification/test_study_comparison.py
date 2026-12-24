import unittest

if __package__:
    from .study_comparison import causal_prices
else:
    from study_comparison import causal_prices


class ComparisonClock(unittest.TestCase):
    def test_delayed_label_and_horizon_overlap(self):
        def label(start, end, seen, y):
            return dict(start_ns=start, end_ns=end, available_ns=seen, imbalance=1., x=0., y=y)

        rows = [label(0, 10, 30, 2.), label(11, 21, 22, 4.),
                label(23, 33, 33, 6.), label(30, 40, 40, 8.),
                label(31, 36, 36, 10.)]
        pred = [m for m,_ in causal_prices(rows)]
        self.assertEqual(pred[:4], [None, None, 2., 2.])
        self.assertAlmostEqual(pred[4], 1.5)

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
        rows = [dict(start_ns=i,end_ns=i+h,available_ns=i+h+lag,imbalance=x,x=0.,y=y)
                for i,h,lag,x,y in [(0,4,1,.5,2),(6,8,0,1.,-3),(16,6,9,1.,1),
                                    (23,7,0,1.,-1),(35,5,0,-1.,0)]]
        for r, (prediction,_) in zip(rows,causal_prices(rows)):
            h = r['end_ns']-r['start_ns']
            xx = xy = 0.
            for l in rows:
                if l['available_ns'] <= r['start_ns']:
                    t = l['end_ns']-l['start_ns']
                    w = min(h,t)/max(h,t)
                    xx += w*l['imbalance']**2
                    xy += w*l['imbalance']*l['y']
            if xx:
                self.assertAlmostEqual(prediction,r['imbalance']*xy/(xx+r['imbalance']**2))
            else:
                self.assertIsNone(prediction)


class Counterfactuals(unittest.TestCase):
    def test_common_and_pairwise_denominators(self):
        if __package__:
            from .study_comparison import paired
        else:
            from study_comparison import paired
        row = dict(y=1., x=.5, M2=.5, M0=0., M1=0., micro=None, e_n=0.)
        out = paired([dict(row, M3=0.), dict(row, M3=None, y=-1.)])
        self.assertEqual(out['common']['n'], 1)
        self.assertEqual(out['pairwise']['M1']['n'], 2)
        self.assertNotEqual(out['common']['M2_vs_M1'], out['pairwise']['M1']['M2_skill'])

    def test_four_components_preserve_signed_cross_terms(self):
        if __package__:
            from .study_comparison import attribution
        else:
            from study_comparison import attribution
        row = dict(y=1., x=2., e_n=3., stationary_ticks=2., dynamic_ticks=4.)
        out = attribution([row,dict(row,dynamic_ticks=None)])
        self.assertEqual(out['identified_n'],1)
        self.assertEqual(len(out['terms']),10)
        self.assertEqual(sum(out['signed_mse'].values()),out['identified_mse'])
        self.assertEqual(out['terms']['count__state'],-18.)
        self.assertEqual(sum(out['terms'].values()),out['identified_mse'])
        self.assertNotIn('terms',attribution([dict(y=1.,x=2.,e_n=3.)]))

    def test_delayed_residual_cannot_train_earlier_predictions(self):
        def row(t, seen, x, y):
            return dict(start_ns=t,end_ns=t+1,available_ns=seen,x=x,imbalance=1.,y=y)
        data=[row(0,1,0.,0.),row(1,4,1.,2.),row(2,6,2.,100.),row(4,5,2.,3.)]
        actual=list(causal_prices(data))
        self.assertEqual(actual[:3],[(None,None),(0.,None),(0.,None)])
        self.assertAlmostEqual(actual[3][1],2/3+1/1.25)
        data[2]["y"]=-1e9
        self.assertEqual(actual,list(causal_prices(data)))

    def test_high_leverage_and_zero_support(self):
        rows=[dict(start_ns=t,end_ns=t+1,available_ns=t+1,imbalance=i,x=x,y=y)
              for t,(i,x,y) in enumerate([(1e-9,0.,1.),(1.,1e-4,.1),(1.,1.,0.)])]
        out=list(causal_prices(rows))
        self.assertLess(abs(out[1][0]),1e-8)
        self.assertLess(abs(out[2][1]-out[2][0]),1e-8)
        for r in rows:
            r["x"]=0.
        self.assertTrue(all(j is None for _,j in causal_prices(rows)))

    def test_frozen_cross_horizon_innovation(self):
        rows=[dict(start_ns=t,end_ns=t+h,available_ns=t+h,imbalance=1.,x=x,y=y)
              for t,h,x,y in [(0,2,0.,0.),(2,4,3.,2.),(6,8,2.,0.)]]
        # z1 = 1. At H=8, weights 1/4 and 1/2, z2 = 0.
        self.assertEqual(list(causal_prices(rows))[-1],(1/1.75,1/1.75))
        rows[2]["x"]=13/3
        m,j=list(causal_prices(rows))[-1]
        self.assertAlmostEqual(j-m,1/1.5)

    def test_scale_invariance_and_no_label_leak(self):
        data=[dict(start_ns=2*t, end_ns=2*t+1, available_ns=2*t+1,
                   imbalance=i, x=x, y=y)
              for t,(i,x,y) in enumerate([(1.,1.,2.),(.5,2.,-1.),(-1.,3.,.5),(.25,4.,0.)])]
        ref=list(causal_prices(data))
        for row in data:
            row["x"] *= 1e-9
        data[-1]["y"]=1e10
        for (m,j),(a,b) in zip(ref,causal_prices(data),strict=True):
            self.assertEqual(m,a)
            if j is None:
                self.assertIsNone(b)
            else:
                self.assertAlmostEqual(j,b)
