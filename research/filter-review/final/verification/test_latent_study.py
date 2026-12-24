import unittest
from decimal import Decimal
if __package__:
    from .latent_study import Filter, release_time, MS
else:
    from latent_study import Filter, release_time, MS


class DelayedStudy(unittest.TestCase):
    def test_release_and_silence(self):
        tape=[(a*MS,b*MS,s,1,Decimal(v)) for a,b,s,v in
              [(10,1,0,2),(20,12,1,3),(20,12,1,4),(30,21,0,5),(35,32,1,8),(50,49,0,4)]]
        f=Filter(tape,0)
        f.release(100*MS,0)
        self.assertEqual(f.posterior(101*MS).tolist(),[[0,0],[0,0]])
        self.assertEqual(f.posterior(105*MS).tolist(),[[0,7]])
        self.assertIsNone(f.posterior(110*MS))
        f.release(110*MS,1)
        self.assertEqual(f.posterior(110*MS).tolist(),[[0,0],[0,0]])

    def test_rejoin_carries_only_residual(self):
        changes=[(t,t,(p,p-1),(d,d)) for t,p,d in [(0,10,100),(5,11,10)]]
        tape=[(t,t,0,p,Decimal(v)) for t,p,v in
              [(1,10,30),(2,10,30),(3,10,30),(5,10,30),(6,11,20),(7,11,5)]]
        x=release_time(changes,tape,0,0,35,0,True)
        self.assertEqual((x['reverse_ms'],x['reverse_observed'],x['cash'],x['residual']),
                         (7/MS,True,365,0))
        self.assertEqual(x['exposure'],(35**2*5+15**2+5**2)/1e9)
        self.assertFalse(release_time(changes,tape,0,0,35,0,False)['reverse_observed'])
        self.assertFalse(release_time(changes,tape,0,0,36,0,True)['reverse_observed'])
