import unittest
from verification.priority_value import service,lots

class Priority(unittest.TestCase):
    def test_depletion_and_replenishment(self):
        self.assertEqual(service(5,12,4,3),(2,0))
        self.assertEqual(service(5,1,0,3),(2,2))
        self.assertIsNone(service(5,12,6,3))
        self.assertEqual(service(5,12,5,3),(3,0))

    def test_no_fractional_service(self):
        self.assertEqual(lots('0.001'),1)
        with self.assertRaises(ValueError):
            lots('0.0001')

    def test_rank_uncertainty_flips_the_cash_bound_on_adverse_paths(self):
        from verification.priority_value import unit_bounds
        self.assertEqual(unit_bounds(0,0,4,-2),(-2,0))
        self.assertEqual(unit_bounds(0,0,4,3),(0,3))
        self.assertEqual(unit_bounds(2,0,4,-2),(-2,-2))
        self.assertEqual(unit_bounds(2,1,4,6),(0,0))
        with self.assertRaises(ValueError):
            unit_bounds(1,2,4,0)
