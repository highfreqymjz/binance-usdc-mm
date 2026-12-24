from unittest import TestCase
from decimal import Decimal as D
import numpy as np
if __package__:
    from .matching import Matched, clock_range, MS
    from .queue_law import crps
    from .release_tail import support, duration_bounds, first
else:
    from matching import Matched, clock_range, MS
    from queue_law import crps
    from release_tail import support, duration_bounds, first


class Matching(TestCase):
    def test_clock_intersection_and_wall(self):
        self.assertEqual(clock_range([(0,1,3*MS),(MS,2,3*MS)],[0,1]),(-MS,2*MS+1))
        with self.assertRaises(ValueError):
            clock_range([(0,1,MS),(0,4,MS)],[0])

    def sample(self, future):
        # A stale message, a print reaching the next receipt window,
        # and a print whose exchange millisecond straddles the endpoint.
        stamps=np.array([4,11,24,25,35],dtype=np.int64)*MS
        tx=[2,9,15,20,30]
        volumes=[1,100,future,2,1]
        trades=[(1,100,D(v),t*MS) for v,t in zip(volumes,tx)]
        # A ticker at exactly the first print ms cannot be called pre-trade.
        ticker=[(0,0,101),(15*MS,3,100),(19*MS,4,99),(35*MS,5,102)]
        engine=Matched(stamps,trades,ticker,np.array([1.]),(0,0))
        return engine.label(dict(start=10*MS,side=1),20*MS,100,D(2),101)

    def test_delayed_and_tied_packets(self):
        r=self.sample(3)
        self.assertEqual((r['qty'],r['late'],r['excess']),(5,2,3))
        self.assertEqual((r['wait_ms'],r['release_ms']),(5,10))
        self.assertEqual((r['before'],r['post'],r['adverse']),(0,2,2))
        self.assertEqual((r['post_lo'],r['post_hi'],r['tied']),(1,2,1))
        r=self.sample(1)
        self.assertEqual((r['lower_cross'],r['cross'],r['upper_cross']),(0,1,1))

    def test_no_future_feature(self):
        a,b=self.sample(1),self.sample(100)
        for k in ['mark_mean','mark_tail','mark_excess']:
            self.assertEqual(a[k],b[k])
        self.assertEqual(a['mark_mean'],.5)

    def test_crps_integral_matches_two_draws(self):
        x=np.array([0.,0.,3.,6.])
        w=np.array([.25]*4)
        for y in [-2.,0.,1.,4.,7.]:
            expected=w@abs(x-y)-.5*w@abs(x[:,None]-x)@w
            self.assertAlmostEqual(crps(x,w,y),expected)
        self.assertEqual(crps(np.array([9.]),np.array([1.]),3.),6.)

    def test_rank_endpoints_and_censor(self):
        path=([1,2,2,5],[D('0'),D('1'),D('1.1'),D('1.3'),D('1.6')])
        self.assertEqual(first(path,1,4,D('.3')),(1/MS,True))
        self.assertEqual(first(path,1,4,D('.6')),(3/MS,False))
        self.assertEqual(first(path,1,5,D('.6')),(4/MS,True))
        censored=[(1,False),(2,True),(3,False)]
        r=duration_bounds(censored)
        self.assertEqual(r['mean_lower_ms'],2)
        self.assertIsNone(r['mean_upper_ms'])
        self.assertIsNone(r['median_upper_ms'])
        self.assertEqual(list(support(censored))[0]['upper_at'],0)
        self.assertEqual(duration_bounds([(1,True),(2,True)])['mean_upper_ms'],1.5)
