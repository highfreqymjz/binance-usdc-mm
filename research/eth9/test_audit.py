from audit import Tape,M,S
import unittest

class TestAudit(unittest.TestCase):
    def tape(self,mode='trade'):
        t=Tape.__new__(Tape)
        t.t=[(2,1,100,4),(4,1,100,5),(5,1,99,1)]
        t.b=[(1,101,100,10,10),(2,101,100,10,6),(3,101,100,10,3)]
        t.bt=[x[0]*M for x in t.b];t.select(mode)
        return t
    def test_print_not_counted_twice(self):
        t=self.tape('front');o=[100,5,10,10,M]
        self.assertFalse(t.scan(o,0,3*M))
        self.assertEqual(o[2:4],[6,6])
    def test_queue_bounds(self):
        for m,qty in [('cap',2),('pro',2),('front',2),('trade',0)]:
            t=self.tape(m);o=[100,5,10,10,M]
            self.assertEqual(sum(x[1] for x in t.scan(o,0,5*M)),qty)
    def test_penetration_limited_by_volume(self):
        t=self.tape();o=[100,5,10,10,M]
        self.assertEqual(t.scan(o,0,6*M),[(5*M,1,True)])
    def test_closed_end(self):
        t=self.tape();o=[100,5,0,10,2*M]
        self.assertFalse(t.scan(o,0,2*M))
        self.assertEqual(t.scan(o,0,4*M),[(2*M,4,False)])
    def test_watermark(self):
        t=self.tape();t.tt=t.ts;t.wm=t.wt=[3*M,5*M,6*M];t.wn=[1,2,3]
        self.assertEqual(t.feedback(4*M),2)
    def test_partial_feedback(self):
        t=self.tape();t.wt=[M,4*M];t.feedback=lambda u:u//M
        t.acts={'shadow':[[0]*5+[5,0]]}
        self.assertEqual(t.exit_index(0,0,[(2*M,4,False)]),4)
        self.assertEqual(t.exit_index(0,0,[(2*M,5,False)]),2)
    def test_strict_activation(self):
        t=self.tape('strict');t.wt=[2*M]
        o=t.post(0,0,100,5)
        self.assertFalse(t.scan(o,0,4*M))
        self.assertEqual(o[2],6)
        self.assertFalse(t.scan(o,0,5*M))
        self.assertEqual(o[2],1)
    def test_cash(self):
        t=self.tape();c,u,_,n,_=t.pnl(1,102,[(M,3,True)],[(2*M,1,100)],6*M)
        self.assertEqual((c,u,n),(2,3,2))

if __name__=='__main__':unittest.main()
