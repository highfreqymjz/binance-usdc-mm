from unittest import TestCase
from operating import Ledger, replay, consume, target
from conditional_score import cancellation_steps,protection
from matching import MS


class Operations(TestCase):
    def test_cross_flat_fifo_and_open_responsibility(self):
        l=Ledger()
        l.fill(0,1,100,3,1)
        l.fill(1,1,103,4,2)
        l.fill(2,0,104,9,4)
        r=l.mark(3,210)
        self.assertEqual(l.exits,[(2,3,3),(1,4,2)])
        self.assertEqual(r['position'],-2)
        self.assertEqual(r['closed'],16/100000)
        self.assertEqual(r['marked'],14/100000)
        self.assertEqual(r['exposure'],62/1e9)

    def test_sweep_only_diverts_available_quantity(self):
        for side,px in [(1,99),(0,101)]:
            order=[100,20,8,0]
            self.assertEqual(consume(order,side,px,2,False),0)
            self.assertEqual(consume(order,side,200-px,7,True),0)
            self.assertEqual(consume(order,side,px,2,True),2)
            self.assertEqual(consume(order,side,100,12,True),6)
            self.assertEqual(order[2],0)

    def test_cancel_competes_with_print(self):
        books=[(0,0,(102,100),(2,2)),(5*MS,6*MS,(102,99),(2,2)),(9*MS,10*MS,(101,99),(1,1))]
        plan=[(1,0,(102,100),(2,2),(False,True)),
              (6*MS,5*MS,(102,99),(2,2),(False,True))]
        tape=[(5*MS,1,100,4),(10*MS,1,99,1)]
        def fills(mode,late):
            return replay(books,tape,plan,mode,late)[0].get('lots',0)
        self.assertEqual(fills('keep',True),2)
        self.assertEqual(fills('fast_cancel',True),0)
        self.assertEqual(fills('fast_cancel',False),2)

    def test_cancel_price_direction_and_cumulative_cap(self):
        self.assertEqual(target((102,100),[1,1,1,1,-2,-2]),(True,False))
        steps={}
        cancellation_steps((100,102),3,-2,1,[(2,1,100,2),(4,1,100,2),(5,0,102,4)],
                           (False,False),steps)
        r=protection(steps)
        self.assertEqual((r['avoided'],r['missed'],r['increment']),(3,9,-6))
        self.assertEqual(r['after_ns'],[(1,1,9),(3,0,9),(4,0,0)])

    def test_rejoin_loses_priority_and_refill_preserves_residual(self):
        books=[(0,0,(102,100),(4,3)),(3*MS,3*MS,(103,100),(5,5)),(8*MS,9*MS,(103,99),(1,1))]
        plan=[(1,0,(102,100),(2,2),(False,True)),(3*MS,3*MS,(103,100),(2,2),(False,True))]
        for mode,n in [('keep',2),('refill',2),('rejoin',1)]:
            t=[(MS,1,100,4),(4*MS,1,100,2),(10*MS,1,99,1)]
            self.assertEqual(replay(books,t,plan,mode,False)[0]['lots'],n)
        t=[(MS,1,100,5),(4*MS,1,100,7),(10*MS,1,99,1)]
        self.assertEqual(replay(books,t,plan,'refill',False)[0]['lots'],4)
        self.assertEqual(replay(books,t,plan,'keep',False)[0]['lots'],2)

    def test_cycle_waits_for_opposite_service_and_never_rounds_dust_up(self):
        books=[(0,0,(102,100),(4,3)),(3*MS,3*MS,(103,100),(5,5)),(8*MS,9*MS,(103,99),(1,1))]
        plan=[(1,0,(102,100),(2,2),(False,True)),(3*MS,3*MS,(103,100),(2,2),(False,False))]
        for n,closed,residual in [(4,0,1),(5,2,0)]:
            t=[(MS,1,100,n),(4*MS,0,103,7),(10*MS,1,99,1)]
            r,_=replay(books,t,plan,'cycle',False)
            self.assertEqual((r['completed'],r['position']),(closed,residual))
            self.assertEqual(r['closed'],closed*3/100000)
            self.assertEqual(r['liquidation_at_touch'],(closed*3-residual)/100000)

    def test_insufficient_exit_depth_is_not_full_liquidation(self):
        books=[(0,0,(102,100),(4,3)),(8*MS,9*MS,(103,99),(1,1))]
        plan=[(1,0,(102,100),(2,2),(False,True))]
        r,_=replay(books,[(MS,1,100,5),(10*MS,1,99,1)],plan,'keep',False)
        self.assertIsNone(r['liquidation_at_touch'])
        self.assertEqual(r['open_lots'],2)
