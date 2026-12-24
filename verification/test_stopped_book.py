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

    def test_exit_waits_for_publication_and_counts_only_remaining_inventory(self):
        from stopped_book import pair_exits
        def leg(t,side,px,n,seen):
            return dict(origin=t,stop=t+1,side=side,strict=True,excess_lots=n,
                        price_ticks=px,excess_seen=seen)
        rows=[leg(0,1,100,3,5),leg(5,0,110,9,6),leg(7,0,101,2,9),leg(10,0,96,7,12)]
        pair_exits(rows,rows)
        self.assertEqual(rows[0]['exit_generations'],2)
        self.assertEqual(rows[0]['exit_area_lot2_seconds'],39e-9)
        self.assertEqual(rows[0]['exit_duration_ms'],7e-6)
        self.assertAlmostEqual(rows[0]['exit_ticks'],-2/3)
        self.assertIsNone(rows[-1]['exit_ticks'])
        self.assertEqual(rows[-1]['exit_fraction'],0)

    def test_exit_partial_has_no_imputed_price(self):
        from stopped_book import pair_exits
        rows=[dict(origin=0,stop=1,side=0,strict=True,excess_lots=5,price_ticks=101,excess_seen=2),
              dict(origin=3,stop=4,side=1,strict=True,excess_lots=2,price_ticks=100,excess_seen=5)]
        pair_exits(rows,rows)
        self.assertIsNone(rows[0]['exit_ticks'])
        self.assertEqual(rows[0]['exit_fraction'],.4)

    def test_writer_time_is_not_a_memory_cut(self):
        from receipt_order import conflicts
        sample=[(3,8,False),(5,9,True),(5,10,True)]
        self.assertEqual(conflicts(sample),dict(pairs=2,writer_conflicts=2,
                         receipt_conflicts=0,maximum_inversion_ns=4))
        self.assertEqual(conflicts([(5,8,False),(4,9,True)])['receipt_conflicts'],1)

    def test_completed_exit_does_not_impute_censored_observations(self):
        from stopped_value import evaluate, summarize_exits
        def row(t,side,ret):
            return dict(origin=t,stop=t+1,side=side,depth=2.,opposite=2.,width=.5,
                        trade_intensity=1.,other_rate=1.,excess_seen=t+1,exit_seen=None,strict=1,
                        strict_value=-1.,edge=-1.,exit_ticks=ret,
                        exit_duration_ms=1. if ret is not None else None,exit_generations=1,
                        exit_area_lot2_seconds=2. if ret is not None else None,
                        hidden=0,pending=0.,excess=1.,touch=1,inclusive=1,touch_value=-1.,
                        inclusive_value=-1.,age_ms=1.,silence_ms=1.,mark_mean=1.,mark_tail=1.,mark_excess=1.)
        train=[row(t,s,v) for s in (0,1) for t,v in [(0,None),(2,3.)]]
        test=[row(5,s,None) for s in (0,1)]
        evaluate(train,test,with_exits=True)
        result=summarize_exits(test)
        for r in test:
            self.assertEqual(r['flow_unresolved_mass'],.5)
            self.assertEqual(r['flow_exit_given_completion'],3.)
            self.assertEqual(r['flow_conditional'],-1.)
        self.assertEqual(result['ask']['flow']['positive_unresolved'],1)
        self.assertIsNone(result['bid']['mean_exit_ticks'])

    def test_out_of_sample_exit_cannot_mature_inside_test_window(self):
        from stopped_value import evaluate, summarize_exits
        train=[dict(stop=2,excess_seen=3,exit_seen=5)]
        with self.assertRaises(ValueError):
            evaluate(train,[dict(origin=5)],with_exits=True)

    def test_unscored_market_still_provides_reverse_service(self):
        from stopped_book import pair_exits
        order=dict(origin=0,stop=1,side=1,strict=True,excess_lots=3,price_ticks=100,excess_seen=2)
        reverse=dict(side=0,origin=3,price_ticks=103,excess_lots=4,excess_seen=8)
        pair_exits([order],[reverse])
        self.assertEqual(order['exit_ticks'],3.)
        self.assertEqual(order['exit_area_lot2_seconds'],54e-9)

class JointOutcomes(TestCase):
    def test_equal_marginals_do_not_imply_equal_joint_exit_risk(self):
        from stopped_value import exit_energy
        x=np.array([[0.,1.,1.],[1.,2.,2.],[0.,2.,2.],[1.,1.,1.]])
        a=np.array([.5,.5,0.,0.])
        b=np.array([0.,0.,.5,.5])
        np.testing.assert_equal(a@x,b@x)
        self.assertLess(exit_energy(x,a,x[0]),exit_energy(x,b,x[0]))
        self.assertIsNone(exit_energy(x,a,[None]*3))
        self.assertIsNone(exit_energy(x,np.zeros(4),x[0]))


class ReverseGeneration(TestCase):
    def test_peer_move_keeps_queue_and_splits_partial_exit(self):
        from stopped_book import generation_service,pair_exits
        from decimal import Decimal as D
        changes=[(0,10,10,(101,100),(D('.003'),D('.1'))),
                 (1,20,20,(101,99),(D('.009'),D('.1'))),
                 (2,40,40,(102,99),(D('.001'),D('.1')))]
        trades=[(t,t+1,0,101,D('.002')) for t in (11,22,33,40)]
        service=generation_service(changes,trades,0)
        self.assertEqual([(x['origin'],x['excess_lots']) for x in service],[(10,1),(10,2)])
        order=dict(side=1,strict=True,stop=5,excess_seen=6,excess_lots=2,price_ticks=100)
        pair_exits([order],service)
        self.assertEqual((order['exit_seen'],order['exit_generations'],order['exit_ticks']),(34,1,1.))
        order.update(stop=12)
        pair_exits([order],service)
        self.assertIsNone(order['exit_ticks'])
