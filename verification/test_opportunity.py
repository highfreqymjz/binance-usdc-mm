from unittest import TestCase
from opportunity import service, generations, curve


class OpportunityTests(TestCase):
    def test_boundary_must_first_consume_remaining_queue(self):
        self.assertEqual(service(3,4,5),(0,2))
        self.assertEqual(service(3,2,5),(0,0))
        self.assertEqual(service(6,4,5),(1,5))

    def test_peer_change_preserves_generation(self):
        a=(1,2,(12,10),(2,5))
        b=(3,4,(13,10),(3,4))
        c=(5,6,(13,11),(1,2))
        self.assertEqual(list(generations([a,b,c],1)),[(a,c)])
        self.assertEqual(list(generations([a,b,c],0)),[(a,b)])

    def test_every_quantity_kink_matches_direct_markout(self):
        atoms={3:-4,5:2,9:1}
        for n,y in curve(atoms):
            self.assertEqual(y,sum(min(n,k)*e/2 for k,e in atoms.items()))
