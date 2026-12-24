import unittest
from itertools import combinations
from continuous_cash import account, exact, outcomes

LIMITS=dict(min_quantity=1,min_notional_product_atoms=1,max_quantity=3)


class Cash(unittest.TestCase):
    def setUp(self):
        self.books=[(1,2,(102,100),(1,1)),(4,4,(103,100),(2,8)),
                    (7,7,(99,97),(1,1))]
        self.end=(8,0,99,1)

    def test_peer_move_preserves_service_and_print_consumed_once(self):
        v=account(self.books,[(3,1,100,1),(5,1,100,9),(6,1,100,9),self.end],LIMITS)
        self.assertEqual(v['prints'],[1,1])
        self.assertEqual(v['spread_usdc'],[.000015]*2)
        self.assertEqual(v['holding_usdc'],[-.000035]*2)
        self.assertEqual(v['marked_usdc'],[-.00002]*2)

    def test_before_visibility_and_new_generation(self):
        v=account(self.books,[(2,1,100,8),(4,0,103,8),self.end],LIMITS)
        self.assertEqual(v['prints'],[0,0])

    def test_two_sides_net(self):
        v=account(self.books,[(3,1,100,2),(5,0,103,3),self.end],LIMITS)
        self.assertEqual(v['position_lots'],[0,0])
        self.assertEqual(v['marked_usdc'],[.00003]*2)

    def test_terminal_tie_is_not_identified(self):
        v=account(self.books,[(4,0,102,2),self.end],LIMITS)
        self.assertEqual(v['prints'],[0,1])
        self.assertEqual(v['marked_usdc'],[0,.00004])

    def test_return_to_same_price_loses_priority(self):
        books=self.books[:2]+[(4,4,(102,100),(2,1)),self.books[-1]]
        v=account(books,[(3,0,102,1),(4,0,102,2),(5,0,102,1),self.end],LIMITS)
        self.assertEqual(v['prints'],[0,1])

    def test_depth_and_quantity(self):
        with self.assertRaises(ValueError):
            account(self.books,[self.end],dict(LIMITS,min_quantity=4))
        with self.assertRaises(ValueError):
            exact('0.0009',1000)

    def test_all_interleavings_preserve_joint_print_order(self):
        px=[(102,100),(103,100),(103,99)]
        prints=[(4,0,102,2),(4,1,100,2),(4,0,102,1)]
        got=outcomes(px,[1,2],prints,[1,1],[0,0],[1,1],[2,2],202)
        expected=set()
        for moves in combinations(range(5),2):
            j=k=pos=turn=wealth=spread=count=0
            ahead=[1,1]
            for i in range(5):
                if i in moves:
                    j+=1
                    continue
                _,s,p,n=prints[k]
                k+=1
                if px[j][s]!=p:
                    continue
                take=max(0,n-ahead[s])
                ahead[s]=max(0,ahead[s]-n)
                signed=(2*s-1)*take
                pos+=signed
                turn+=take*p
                wealth+=signed*(202-2*p)
                spread+=signed*(sum(px[j])-2*p)
                count+=int(take>0)
            expected.add((pos,turn,wealth,spread,count))
        self.assertEqual({v[:5] for v in got},expected)
        self.assertNotIn(-2,{v[0] for v in got})

    def test_strict_packet_mark_excludes_ties_and_partial_spells(self):
        from packet_support import packets
        books=self.books+[(9,9,(101,99),(2,3))]
        marks,tied,v=packets(books,[(3,1,100,3),(5,1,100,4),(7,1,100,7),(10,0,99,1)],3)
        self.assertEqual((tied,v['n']),(1,1))
        self.assertEqual(v['fill'],[3,0])
        self.assertEqual(v['fill_price'],[-10.5,0])
        self.assertEqual(sum(marks.values()),4)


class ContinuationTests(unittest.TestCase):
    def test_unreachable_flat_is_not_zero_profit(self):
        from continuous_cash import InventoryPaths
        v=InventoryPaths()
        v.step(1,{(-1,0,1),(1,0,5)})
        self.assertIsNone(v.report(3)['flat_usdc'])
        v.step(4,{(-1,0,1)})
        # Only +1 followed by -1 returns to zero.
        self.assertEqual(v.report(9)['flat_usdc'],[6/200000]*2)
        self.assertEqual(v.report(9)['flat_lot2_seconds'],[3e-9]*2)
        self.assertEqual(v.report(9)['lot2_seconds'],[3e-9,23e-9])

    def test_equal_position_different_costs(self):
        from continuous_cash import InventoryPaths
        v=InventoryPaths()
        v.step(0,{(0,0,0),(2,0,5)})
        v.step(2,{(-2,0,-2),(0,0,0)})
        self.assertEqual(v.report(2)['flat_usdc'],[0.,3/200000])
        self.assertEqual(v.report(2)['flat_lot2_seconds'],[0.,8e-9])
