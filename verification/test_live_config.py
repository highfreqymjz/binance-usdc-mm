"""Exercise initial configuration with isolated response fixtures, without credentials."""
import importlib.util
import json
from pathlib import Path
from types import SimpleNamespace
from unittest import TestCase, mock

DEPLOY = Path(__file__).resolve().parents[1] / "deploy"
SPEC = importlib.util.spec_from_file_location("mkconfig", DEPLOY / "bin/mm-mkconfig.py")
mk = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(mk)


class InitialConfig(TestCase):
    def test_bracket_scale_and_contract_agree(self):
        policy = json.loads((DEPLOY / "live.json").read_text())
        args = SimpleNamespace(venue="binance", symbol=policy["symbol"])
        source = dict(requested_at_ms=1, received_at_ms=2)
        ws = dict(**source, limits={}, command_costs={}, counters={})
        for px, qty, expected in [(2, 2, 8), (6, 4, 10), (17, 2, None)]:
            spec = dict(rules=dict(symbol=args.symbol, version=1,
                                   units=dict(price_decimals=px, quantity_decimals=qty)),
                        settlement_currency="USDC", liquidation_fee_18=0,
                        market_rules={}, price_band=None, limits={}, command_costs={}, maximum_ban_ms=1)
            reads = [
                dict(source=source, payload=dict(canTrade=True, multiAssetsMargin=False,
                                                dualSidePosition=False)),
                dict(payload=[dict(symbol=args.symbol, marginType="ISOLATED",
                                   isAutoAddMargin=False, leverage=policy["leverage"])]),
                dict(source=source, counters={}, normalized=dict(money_decimals=expected, maintenance=[{}])),
            ]
            with self.subTest(px=px, qty=qty), mock.patch.object(mk, "read_evidence", side_effect=reads) as read, \
                    mock.patch.object(mk, "read_ws_limits", return_value=ws):
                if expected is None:
                    with self.assertRaises(mk.Refused):
                        mk.live_initial_config(policy, args, spec, "/tmp/mm", ())
                    read.assert_not_called()
                    continue
                config = mk.live_initial_config(policy, args, spec, "/tmp/mm", ())
                self.assertEqual(read.call_args.args[-1], ("--money-decimals", str(expected)))
                self.assertEqual(config["core"]["contract"]["money_decimals"], expected)
                self.assertEqual(config["binding"]["contract"], config["core"]["contract"])
