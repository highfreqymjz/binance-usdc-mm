from unittest import TestCase
import numpy as np
from stopped_book import score
from service_quality import joint_value


class Stopped(TestCase):
    def test_silence_and_simultaneous_marks(self):
        model = np.array([1.]), np.array([[.5]]), None
        events = [(10**9, np.array([1.]), None)] * 2
        gain = score(model, np.array([1.]), np.array([1.]), 0, events, np.array([2.]))
        self.assertAlmostEqual(gain[0], 1-.5*(1-np.exp(-1))+2*np.log((1+.5*np.exp(-1))/2))

    def test_flat_round_trip(self):
        paths = [(1., 80., [(1, 99.), (-1, 101.)], .25)]
        self.assertEqual(joint_value(paths, 3, lambda q:q*q, reference=100.),
                         dict(spread=2., adverse=0., fees=.25, inventory=0., value=1.75))

    def test_selection(self):
        paths = [(.5, 99., [(1, 99.5)], 0.), (.5, 101., [], 0.)]
        result = joint_value(paths, 0, lambda q:0., reference=100.)
        self.assertEqual(result['value'], -.25)
        self.assertEqual(result['adverse'], .5)
        with self.assertRaises(ValueError):
            joint_value(paths[:1], 0, lambda q:0., reference=100.)

    def test_delayed_outcomes_never_enter_features(self):
        from stopped_value import evaluate, PANELS
        def row(t, side, crossed, profit):
            return dict(origin=t,stop=t+1,side=side,depth=2.,opposite=2.,width=.5,
                        trade_intensity=1.,other_rate=1.,mark_mean=2.,mark_tail=.5,
                        mark_excess=1.,age_ms=10.,silence_ms=5.,pending=crossed,
                        hidden=crossed,excess=crossed,edge=profit,
                        **{key:crossed for key in ('touch','strict','inclusive')},
                        **{key+'_value':crossed*profit for key in ('touch','strict','inclusive')})
        train=[row(2*i,s,i,1.-2*i) for i in (0,1) for s in (0,1)]
        test=[row(5,s,s,1.-2*s) for s in (0,1)]
        result=evaluate(train,test)
        for name in PANELS:
            self.assertEqual([r[name+'_inclusive_forecast'] for r in test],[-.5,-.5])
            self.assertEqual(result[name]['inclusive']['mse'],.25)
            self.assertEqual(result[name]['inclusive']['independent_mse'],.5)
        with self.assertRaises(ValueError):
            evaluate(train,train)

    def test_silence_is_charged(self):
        model=np.array([1.]), np.array([[0.]]), None
        gain=score(model,np.array([0.]),np.array([1.]),0,[(10**9,np.array([0.]),None)],np.array([2.]))
        self.assertEqual(gain[0],1.)

    def test_censored_reverse_pressure_is_not_an_exit(self):
        from stopped_attribution import survival
        rows=[dict(reverse_ms=t,reverse_observed=o) for t,o in [(2,1),(2,0),(9,0)]]
        s=survival(rows)
        self.assertIsNone(s['median_ms'])
        self.assertEqual(s['observed'],1)
        self.assertAlmostEqual(s['end_survival'],2/3)
        self.assertAlmostEqual(s['restricted_mean_ms'],2+7*2/3)
        self.assertIsNone(survival([]))
