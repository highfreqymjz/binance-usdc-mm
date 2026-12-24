from decimal import Decimal as D
from unittest import TestCase
import numpy as np
if __package__:
    from .queue_law import passage, weights, forecast
else:
    from queue_law import passage, weights, forecast


class QueueLaw(TestCase):
    def path(self, sizes, side=1):
        tape=[(i*1000000,(side,100,D(x) if x is not None else None),99)
              for i,x in enumerate(sizes,1)]
        return passage(tape,0,5000000,side,100,D('.3'),100,98,D('.3'))

    def test_equal_is_not_beyond(self):
        r=self.path(['.1','.2'])
        self.assertEqual((r['touch'],r['depletion'],r['cross'],r['wait_ms']),(1,1,0,5))
        self.assertIsNone(r['adverse'])

    def test_first_and_full_differ(self):
        r=self.path(['.3','.01','.29'])
        self.assertEqual((r['wait_ms'],r['release_ms'],r['full']),(2,3,1))
        self.assertEqual((r['adverse'],r['post']),(2,1))
        self.assertEqual(self.path(['.6'],0)['adverse'],-2)

    def test_unknown_and_wrong_price(self):
        self.assertIsNone(self.path([None])['cross'])
        tape=[(1,(0,100,D(2)),100),(2,(1,99,D(3)),100)]
        r=passage(tape,0,2,1,100,D(1),100,99,D(1))
        self.assertEqual(r['qty'],0)
        with self.assertRaises(ValueError):
            passage(tape,1,2,1,100,D(1),100,99,D(1))

    def test_conditional_and_restricted_time(self):
        samples=[dict(self.path(sizes),x=0) for sizes in ([],['.6'])]
        out=next(forecast(samples,[dict(x=0)],['x']))
        self.assertEqual((out['cross'],out['release_ms'],out['adverse']),(.5,3,2))
        samples[1]['x']=1
        out=next(forecast(samples,[dict(x=0)],['x']))
        self.assertIsNone(out['adverse'])
        np.testing.assert_equal(weights(np.array([0.,0.,1.])),[.5,.5,0.])
