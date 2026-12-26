import gzip
import io
import tempfile
import unittest
from pathlib import Path

from verification.lifecycle_tape import convert, fixed, month_start


class LifecycleTape(unittest.TestCase):
    def test_grid(self):
        self.assertEqual(fixed("2100.00", 2), "2100")
        for bad in ("0", "-1", "NaN", "0.0001"):
            with self.assertRaises(ValueError):
                fixed(bad, 3)

    def test_receipt_boundary_and_side(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            start = int(month_start("202510")) * 1_000_000
            header = "exchange,symbol,timestamp,local_timestamp,"
            row = f"binance-futures,ETHUSDC,{start},{start},"
            with gzip.open(root / "202510quotes.gz", "wt") as stream:
                stream.write(header + "bid_price,ask_price,bid_amount,ask_amount\n")
                stream.write(row + "2000,2000.01,1,2\n")
            for side in ("sell", "unknown"):
                with gzip.open(root / "202510trades.gz", "wt") as stream:
                    stream.write(header + "side,price,amount\n")
                    stream.write(row + side + ",2000,0.003\n")
                    stream.write(f"binance-futures,ETHUSDC,{start},{start+7200000000},buy,2000,1\n")
                out = io.StringIO()
                if side == "unknown":
                    with self.assertRaises(ValueError):
                        convert(root, "202510", out)
                else:
                    convert(root, "202510", out)
                    lines = out.getvalue().splitlines()
                    self.assertEqual(len(lines), 2)
                    self.assertEqual(lines[1].split("\t")[-4:], ["1", "2000", "0.003", "0.003"])
