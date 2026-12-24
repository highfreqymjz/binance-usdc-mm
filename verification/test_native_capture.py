import unittest
from verification.native_capture import bridge,ticks


class NativeCapture(unittest.TestCase):
    def test_snapshot_overlap_is_not_parent_equality(self):
        d = dict(U=9,u=12,pu=8)
        self.assertTrue(bridge(10,d,False))
        self.assertFalse(bridge(13,d,False))
        with self.assertRaises(ValueError):
            bridge(10,d,True)
        with self.assertRaises(ValueError):
            bridge(7,d,False)

    def test_eth_tick_is_exact(self):
        self.assertEqual(ticks('3000.01'),300001)
        with self.assertRaises(ValueError):
            ticks('3000.011')
