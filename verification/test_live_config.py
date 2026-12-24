"""Exercise initial configuration with isolated response fixtures, without credentials."""
import importlib.util
import json
import os
import tempfile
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


class PredecessorBudget(TestCase):
    LIMIT = dict(limit=300, window_ms=300_000)

    def report(self, **changes):
        cut = dict(pool="ws-connect-local", limit=self.LIMIT, windows={"600000": 7}, lower_ms=600_001,
                   blocked_until_ms=0, throttle_streak=2)
        cut.update(changes.pop("cut", {}))
        return dict(dict(certified_stop=True, instrument="SOLUSDC", head_sha256="a" * 64,
                         head_sequence=9, stream_cut=cut), **changes)

    def budget(self):
        return dict(limits={"ws-connect-local": self.LIMIT}, usage={})

    def test_another_symbol_hands_over_the_address_budget(self):
        budget = self.budget()
        identity = mk.inherit_stream_budget(self.report(), budget)
        self.assertEqual(identity, dict(symbol="SOLUSDC", head_sequence=9, head_sha256="a" * 64))
        self.assertEqual(budget["usage"], {"ws-connect-local": {
            "600000": dict(observed=7, attempted=0, reserved=0)}})
        self.assertEqual(budget["throttle_streak"], 2)

    def test_uncertified_or_different_scope_is_refused(self):
        for changes in (dict(certified_stop=False), dict(instrument=""), dict(head_sha256="a"),
                        dict(head_sequence=0), dict(cut=dict(pool="other")),
                        dict(cut=dict(limit=dict(limit=299, window_ms=300_000))),
                        dict(cut=dict(windows={"600001": 1})), dict(cut=dict(windows={"600000": -1}))):
            with self.subTest(changes=changes), self.assertRaises(mk.Refused):
                mk.inherit_stream_budget(self.report(**changes), self.budget())

    def test_handoff_evidence_names_the_predecessor(self):
        symbol = json.loads((DEPLOY / "live.json").read_text())["symbol"]
        config = dict(core=dict(requests=dict(budget=self.budget())), execution={})
        evidence = dict(normalized={}, source=dict(body_sha256="b" * 64))
        with tempfile.TemporaryDirectory() as root, \
                mock.patch.object(mk, "read_evidence", return_value=evidence), \
                mock.patch.object(mk, "live_initial_config", return_value=config), \
                mock.patch.object(mk, "size_core_wal"), mock.patch.object(mk, "publish_config"):
            args = SimpleNamespace(venue="binance", symbol=symbol, predecessor=json.dumps(self.report()))
            result = mk.prepare_live(args, os.path.realpath(root))
        self.assertEqual(result["symbol"], symbol)
        self.assertEqual(result["predecessor"]["symbol"], "SOLUSDC")
