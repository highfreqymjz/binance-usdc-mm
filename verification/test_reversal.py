from unittest import TestCase
from reversal import displaced,scale,plans
from operating import replay, consume
from matching import MS


LIMITS=dict(min_quantity=1,max_quantity=100,min_notional_product_atoms=100,min_price=1,max_price=1000)


class ReversalTests(TestCase):
    def test_impact_uses_strictly_previous_midpoint(self):
        b=[(1,2,(102,100),(2,3)),(5,6,(110,108),(4,5))]
        self.assertEqual(scale(b,[(5,1,99,3),(5,0,105,2)]),3.)
        with self.assertRaises(ValueError):
            scale(b,[(1,1,80,9)])

    def test_round_outward_and_select_size_at_new_price(self):
        p=displaced([(1,2,(103,100),(1,5))],LIMITS,2.25)
        self.assertEqual(p['as_limit'][0][2:4],((104,99),(1,2)))
        self.assertEqual(p['reserve'][0][2],(105,100))

    def test_recovery_requires_same_price_and_no_opposite_pressure(self):
        b=[(1,2,(102,100),(2,3)),(3,4,(102,99),(2,1)),
           (5,6,(102,99),(3,2)),(7,8,(102,99),(3,3)),(9,10,(102,99),(3,1))]
        rows=plans(b,LIMITS,2.)['recovery']
        self.assertEqual([(r[0],r[-1][1]) for r in rows],[(2,False),(4,False),(8,True),(10,False)])

    def test_hidden_depth_does_not_become_queue_front(self):
        order=[99,None,5,0]
        self.assertEqual(consume(order,1,99,50,True),0)
        self.assertEqual(consume(order,1,98,2,True),2)
        self.assertEqual(order,[99,0,3,0])

    def test_price_cross_rejected_at_arrival(self):
        b=[(0,1,(102,100),(1,3)),(5*MS,6*MS,(100,99),(2,2)),(9*MS,10*MS,(102,100),(2,1))]
        plan=[(6*MS,6*MS,(102,100),(1,1),(False,True))]
        r,_=replay(b,[(7*MS,1,99,8),(11*MS,1,90,8)],plan,'keep',False,True,True,True)
        self.assertEqual(r['post_only_reject'],1)
        self.assertEqual(r['position'],0)

    def test_dust_requires_explicit_reverse_open_signal(self):
        b=[(0,0,(102,100),(4,3)),(3*MS,3*MS,(103,100),(5,5)),(8*MS,9*MS,(103,99),(1,1))]
        trades=[(MS,1,100,4),(4*MS,0,103,7),(10*MS,1,99,1)]
        for permit in (False,True):
            plan=[(1,0,(102,100),(2,2),(False,True)),(3*MS,3*MS,(103,100),(2,2),(permit,False))]
            r,_=replay(b,trades,plan,'net',False)
            self.assertEqual(r['position'],-1 if permit else 1)

    def test_ms_cluster_uses_pretrade_mid_and_final_next_event(self):
        from reversal import impact_at_band
        b=[(1,2,(102,100),(2,2)),(5,6,(100,98),(2,2)),
           (7,8,(95,93),(2,2)),(7,9,(97,95),(2,2))]
        t=[(5,1,98,5),(5,1,97,2),(5,0,104,0),(7,1,90,1)]
        self.assertEqual(impact_at_band(b,t,2.),(5.,1))
        with self.assertRaises(ValueError):
            impact_at_band(b,t,5.)
