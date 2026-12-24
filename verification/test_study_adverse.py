import unittest
from decimal import Decimal
from study_adverse import MS, study


class Adverse(unittest.TestCase):
    def test_overlap_and_zero_volume(self):
        def label(t, y):
            return dict(start_ns=t*MS,end_ns=(t+10)*MS,x=-0.5,y=y,mid=10.)
        origins = {t*MS:(t*MS,(9,11),t) for t in (10,15,20)}
        books = {10:10,11:9,5000:10,6000:10}
        trades = {t:[(t*MS+1,t*MS+1,1,9,Decimal(2))] for t in (10,11)}
        s = study([label(10,-2),label(15,9),label(20,0)],origins,books,trades)
        self.assertEqual(s['coverage']['overlap'],1)
        self.assertEqual(s['bid']['origin_price']['cov_vy'],-2)
        self.assertEqual(s['bid']['origin_price']['public_weighted_edge_ticks'],-1)
        self.assertEqual(s['bid']['warned']['early'],1)
        self.assertEqual(s['bid']['warned']['persistent_n'],0)
        self.assertIsNone(s['ask']['origin_price']['signed_selection_ticks'])

    def test_visible_volume_native_warning_separate_clocks(self):
        labels = [dict(start_ns=t*MS,end_ns=(t+10)*MS,x=-1,y=-1,mid=10.) for t in (10,20)]
        origins = {t*MS:(t*MS,(9,11),t) for t in (10,20)}
        books = {10:10,11:9,6000:9}
        trades = {11:[(21*MS,21*MS,1,9,Decimal(2))],
                  9:[(20*MS,19*MS,1,9,None)]}
        s = study(labels,origins,books,trades)
        self.assertEqual(s['coverage']['unknown_ordinary'],1)
        self.assertEqual(s['bid']['origin_price']['mean_v'],2.)
        self.assertEqual(s['bid']['warned']['persistent_share'],1.)

    def test_paired_joint_warning_and_one_tick_residual(self):
        rows = [dict(start_ns=10*MS,end_ns=20*MS,x=-.5,y=-2,mid=9.5,M3=.5)]
        origins = {10*MS:(10*MS,(9,10),11)}
        books = {10:9.5,13:7.5,6000:7.5}
        trades = {t:[(t*MS+1,t*MS+1,1,9,Decimal(1))] for t in (11,12)}
        bid = study(rows,origins,books,trades)['bid']
        self.assertEqual(bid['one_tick']['adverse_residual_ticks'],1.5)
        self.assertEqual(bid['one_tick']['public_weighted_edge_ticks'],-1.5)
        self.assertEqual(bid['paired_warnings']['M2']['warned']['n'],1)
        self.assertEqual(bid['paired_warnings']['M3']['other']['n'],1)
        self.assertEqual(bid['paired_warnings']['M3']['warned']['n'],0)


class QuantityLoss(unittest.TestCase):
    def test_concentration_and_empty_side(self):
        if __package__:
            from .study_adverse import volume
        else:
            from study_adverse import volume
        r=volume([(1., -1., 2., -.5, 1, 0.),(3., -2., 3., -1.5, 1, 0.)])
        self.assertEqual(r['largest_loss_share'], .9)
        self.assertEqual(r['public_weighted_downside_ticks'], 1.25)
        self.assertEqual(r['effective_volume_windows'], 1.6)
        empty=volume([(0.,-2.,3.,-1.,1,0.)])
        self.assertIsNone(empty['public_weighted_downside_ticks'])

    def test_incremental_comparisons_use_same_touch_volume(self):
        labels = [dict(start_ns=t*MS,end_ns=(t+10)*MS,x=-1.,y=-1.,mid=10.,
                       M1=0.,M2=-1.,M1_residual=(-.5 if t==10 else None)) for t in (10,20)]
        origins = {t*MS:(t*MS,(9,11),t) for t in (10,20)}
        trades = {t:[(t*MS,t*MS,1,9,Decimal(2))] for t in (11,21)}
        b = study(labels,origins,{10:10,11:9,6000:9},trades)['bid']
        self.assertEqual(b['origin_price']['consuming'],2)
        for k,v in b['incremental'].items():
            self.assertEqual(v['volume']['consuming'],1)
            self.assertEqual(v['volume']['adverse_residual_ticks'],
                             {'M1':1.,'M2':0.,'M1_residual':.5}[k])
