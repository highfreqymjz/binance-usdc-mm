from decimal import Decimal
from unittest import TestCase
from public_impact import matched

class PublicImpact(TestCase):
    def test_matched_left_limit_and_common_endpoint(self):
        lines = """0 1 b 10 12
0 2 b 11 13
0 2 t 0 12
0 2 t 0 13
0 3 t 1 12
0 3 t 0 13
0 4 t 1 10
0 5 b 10 12
0 6 t 0 11
0 7 b 10 12""".splitlines()
        self.assertEqual(list(matched(lines,Decimal(1),[0,3])),
                         [[2,"ask",1,1,0],[4,"bid",2,0,1]])
