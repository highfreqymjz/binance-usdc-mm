import unittest
import numpy as np
from book_filter import advance,crps,update,summarize,kernel


class BookFilterTests(unittest.TestCase):
    def test_public_quantity_uses_passive_side_and_ordinary_volume(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory
        from pending_service import tape
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'data10').mkdir()
            (root / 'data10/stages.tsv').write_text("0 0 0 0 1\n" * 5)
            (root / 'wire10.tsv').write_text(
                "0 0 10 bookTicker 1 2 3 4 0 0 0 -\n"
                "0 0 8 aggTrade 0 0 0 0 1 1 9 0.003\n"
                "0 0 9 aggTrade 0 0 0 0 0 2 8 0.007\n")
            self.assertEqual([r[2:4] for r in tape(root)], [(0, 3), (1, 7)])

    def test_price_direction_does_not_determine_hidden_side(self):
        law={(0,(1,1)):{(0,0):.25},(1,(1,1)):{(2,0):.75}}
        p,_=advance(law,{0:.5,1:.5},False,(1,1))
        self.assertEqual(p,{0:.25,1:.75})
        p,_=advance(law,p,False,(1,1))
        self.assertAlmostEqual(p[1],.9)

    def test_unsupported_path_stays_unknown_until_completed_frontier(self):
        law={(4,(-1,-1)):{(0,3):1.}}
        self.assertEqual(advance(law,{0:1},False,(-1,-1)),(None,None))
        self.assertEqual(advance(law,None,False,(-1,-1)),(None,None))
        self.assertEqual(advance(law,None,True,(-1,-1)),({2:1.},{(0,3):1.}))

    def test_same_total_different_tail(self):
        a={(1,0):1.}
        b={(0,0):.5,(2,0):.5}
        np.testing.assert_equal(summarize(a)[1],summarize(b)[1])
        np.testing.assert_equal(summarize(b)[2],[2.,0.])
        np.testing.assert_allclose(crps(b,[1,0]),[.5,0.])
        np.testing.assert_allclose(crps(a,[1,0]),[0.,0.])

    def test_absolute_depth_updates_do_not_assume_prints(self):
        for levels in [[('1','0'),('2','.004')],[('2','.004'),('1','0')]]:
            book={100:7,300:1}
            self.assertEqual(update(book,levels),-3)
            self.assertEqual(update(book,levels),0)
            self.assertEqual(book,{200:4,300:1})

    def test_unidentified_future_support_rejected(self):
        with self.assertRaises(ValueError):
            kernel([(4,(1,1),(2,0),1)],2)

    def test_duplicate_cuts_cannot_invent_independent_tail_evidence(self):
        from book_filter import training_counts
        rows=[(True,(1,1),(100,0)),(True,(1,1),(100,0)),(True,(1,1),(1,0))]
        counts=training_counts(rows,[.5,.5,1.])
        self.assertEqual([c[-1] for c in counts],[1.,1.])
        with self.assertRaises(ValueError):
            training_counts(rows,[1,1])
