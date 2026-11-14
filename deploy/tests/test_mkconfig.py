"""mm-mkconfig.py: public shadow config from the venue's own contract rules.

Run: python3 -m unittest discover -s deploy/tests -v   (from the repository root)
Fixture sources: deploy/tests/fixtures/README.md. Offline; no network.
"""
import copy
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
TOOL = os.path.join(ROOT, "deploy", "bin", "mm-mkconfig.py")
BINANCE_DOC = os.path.join(ROOT, "crates", "exchange-connectors", "tests", "fixtures", "binance", "exchangeInfo.json")
BINANCE_EXAMPLE = os.path.join(ROOT, "examples", "binance-shadow.json")


def read(path):
    with open(path) as f:
        return f.read()


def read_json(path):
    return json.loads(read(path))


def binance_usdc():
    """The documentation exchangeInfo sample with the symbol and assets made USDC (see fixtures/README.md)."""
    info = read_json(BINANCE_DOC)
    s = info["symbols"][0]
    s.update(symbol="BTCUSDC", pair="BTCUSDC", quoteAsset="USDC", marginAsset="USDC")
    return info


class Run:
    def __init__(self, case):
        self.case = case
        self.tmp = tempfile.TemporaryDirectory()
        case.addCleanup(self.tmp.cleanup)
        self.dir = self.tmp.name

    def write(self, name, value):
        path = os.path.join(self.dir, name)
        with open(path, "w") as f:
            f.write(value if isinstance(value, str) else json.dumps(value))
        return path

    def __call__(self, venue, symbol, instruments, example, out="run", extra=()):
        out = os.path.join(self.dir, out)
        p = subprocess.run([sys.executable, "-I", TOOL, "--venue", venue, "--symbol", symbol,
                            "--instruments", instruments, "--example", example, "--out", out, *extra],
                           capture_output=True, text=True)
        config = None
        if p.returncode == 0:
            config = read_json(os.path.join(out, "config.json"))
        return p, config, out


class BinanceTest(unittest.TestCase):
    def test_units_and_limits_follow_the_exchange_filters(self):
        run = Run(self)
        p, c, _ = run("binance", "BTCUSDC", run.write("i.json", binance_usdc()), BINANCE_EXAMPLE)
        self.assertEqual(p.returncode, 0, p.stderr)
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            limits = contract["limits"]
            # tickSize 0.0001, minPrice 0.0001, maxPrice 300; stepSize 1, minQty 1,
            # maxQty 10000000; MIN_NOTIONAL 5.0 on the price x quantity scale.
            self.assertEqual(limits["units"], dict(price_decimals=4, quantity_decimals=0, tick=1, lot=1))
            self.assertEqual(limits["min_price"], 1)
            self.assertEqual(limits["max_price"], 3_000_000)
            self.assertEqual(limits["min_quantity"], 1)
            self.assertEqual(limits["max_quantity"], 10_000_000)
            self.assertEqual(limits["min_notional_product_atoms"], 50_000)
            self.assertIsNone(contract["market_limits"])
            # PERCENT_PRICE multiplierUp 1.1500, multiplierDown 0.8500, multiplierDecimal 4.
            self.assertEqual(contract["price_band"],
                             dict(multiplier_up=11500, multiplier_down=8500, multiplier_decimals=4))
        limits = c["core"]["requests"]["budget"]["limits"]
        # rateLimits: REQUEST_WEIGHT 1 MINUTE 2400, ORDERS 1 MINUTE 1200; no 10 s entry.
        self.assertEqual(limits["x-mbx-used-weight-1m"], {"window_ms": 60000, "capacity": 2400})
        self.assertEqual(limits["x-mbx-order-count-1m"], {"window_ms": 60000, "capacity": 1200})
        self.assertEqual(limits["x-mbx-order-count-10s"]["window_ms"], 10000)
        self.assertIn("x-mbx-order-count-10s", p.stderr)  # kept from the example, and said so

    def test_the_price_band_follows_percent_price(self):
        run = Run(self)
        info = binance_usdc()
        info["symbols"][0]["filters"] = [f for f in info["symbols"][0]["filters"] if f["filterType"] != "PERCENT_PRICE"]
        p, c, _ = run("binance", "BTCUSDC", run.write("i.json", info), BINANCE_EXAMPLE)
        self.assertEqual(p.returncode, 0, p.stderr)
        for contract in (c["binding"]["contract"], c["core"]["contract"]):
            self.assertNotIn("price_band", contract)
        self.refused(lambda s, i: self.filt(s, "PERCENT_PRICE").update(multiplierDecimal=1), "finer")
        self.refused(lambda s, i: self.filt(s, "PERCENT_PRICE").update(multiplierDecimal=True), "multiplierDecimal")
        self.refused(lambda s, i: self.filt(s, "PERCENT_PRICE").update(multiplierUp="0.9000"), "bracket")
        self.refused(lambda s, i: s["filters"].append(dict(self.filt(s, "PERCENT_PRICE"))), "more than once")

    def test_a_ten_second_order_limit_is_taken_when_listed(self):
        run = Run(self)
        info = binance_usdc()
        info["rateLimits"].append({"interval": "SECOND", "intervalNum": 10, "limit": 250, "rateLimitType": "ORDERS"})
        p, c, _ = run("binance", "BTCUSDC", run.write("i.json", info), BINANCE_EXAMPLE)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(c["core"]["requests"]["budget"]["limits"]["x-mbx-order-count-10s"]["capacity"], 250)

    def refused(self, mutate, needle):
        run = Run(self)
        info = binance_usdc()
        mutate(info["symbols"][0], info)
        p, _, _ = run("binance", "BTCUSDC", run.write("i.json", info), BINANCE_EXAMPLE)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn(needle, p.stderr)

    def filt(self, s, name):
        return next(f for f in s["filters"] if f["filterType"] == name)

    def test_untradeable_or_foreign_contracts_are_refused(self):
        self.refused(lambda s, i: s.update(status="BREAK"), "TRADING")
        self.refused(lambda s, i: s.update(contractType="CURRENT_QUARTER"), "PERPETUAL")
        self.refused(lambda s, i: s.update(quoteAsset="USDT"), "USDC")
        self.refused(lambda s, i: s.update(symbol="ETHUSDC"), "not listed")
        self.refused(lambda s, i: i["symbols"].append(copy.deepcopy(s)), "more than once")
        self.refused(lambda s, i: s["filters"].remove(self.filt(s, "MIN_NOTIONAL")), "MIN_NOTIONAL")
        self.refused(lambda s, i: s["filters"].append(dict(self.filt(s, "LOT_SIZE"))), "LOT_SIZE")

    def test_filters_that_are_not_plain_exact_decimals_are_refused(self):
        self.refused(lambda s, i: self.filt(s, "PRICE_FILTER").update(tickSize="1e-4"), "decimal")
        self.refused(lambda s, i: self.filt(s, "PRICE_FILTER").update(tickSize="0.0000000000000000001"), "decimals")
        self.refused(lambda s, i: self.filt(s, "PRICE_FILTER").update(minPrice="0.00005"), "grid")
        self.refused(lambda s, i: self.filt(s, "MARKET_LOT_SIZE").update(stepSize="0.1"), "MARKET_LOT_SIZE")
        self.refused(lambda s, i: self.filt(s, "LOT_SIZE").update(minQty="0"), "LIMIT rules")


class PublicOnlyTest(unittest.TestCase):
    def refused(self, mutate):
        run = Run(self)
        example = read_json(BINANCE_EXAMPLE)
        mutate(example)
        p, _, out = run("binance", "BTCUSDC", BINANCE_DOC, run.write("e.json", example))
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("public", p.stderr)
        self.assertFalse(os.path.exists(os.path.join(out, "config.json")))

    def test_anything_beyond_a_public_shadow_is_refused(self):
        self.refused(lambda e: e.update(private=True))
        self.refused(lambda e: e.update(execution={"anything": 1}))
        self.refused(lambda e: e.update(control_socket="/tmp/x.sock"))
        self.refused(lambda e: e.update(model_release={"anything": 1}))
        self.refused(lambda e: e["binding"]["contract"]["capabilities"].update(post_only=True))
        self.refused(lambda e: e["core"]["contract"]["capabilities"].update(cancel=True))
        self.refused(lambda e: e["binding"]["contract"].update(fee_schedule={"anything": 1}))

    def test_an_existing_config_is_not_overwritten(self):
        run = Run(self)
        # This is a USDC fixture contract, so the instruments file must list
        # BTCUSDC rather than pass through the unrelated BLZUSDT source sample.
        instruments = run.write("i.json", binance_usdc())
        p, _, out = run("binance", "BTCUSDC", instruments, BINANCE_EXAMPLE)
        self.assertEqual(p.returncode, 0, p.stderr)
        before = read(os.path.join(out, "config.json"))
        p, _, _ = run("binance", "BTCUSDC", instruments, BINANCE_EXAMPLE)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("exists", p.stderr)
        self.assertEqual(read(os.path.join(out, "config.json")), before)
        p, c, _ = run("binance", "BTCUSDC", instruments, BINANCE_EXAMPLE, extra=["--replace"])
        self.assertEqual(p.returncode, 0, p.stderr)


if __name__ == "__main__":
    unittest.main()
