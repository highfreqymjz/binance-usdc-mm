import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

if __package__:
    from .fill_markout import analyze, load, session
else:
    from fill_markout import analyze, load, session


def touch(ms, price, epoch=1, connection=1):
    return dict(reason="observed_touch", diagnostic=dict(
        epoch=epoch, connection=connection, native_sequence=ms, transaction_ms=ms,
        ticker_ns=ms*1_000_000, observed_ns=ms*1_000_000, bid_ask_atoms=[price, price+2] if price else None))


def fill(key=1, side=1, qty=1, maker=True):
    return dict(reason="fill_booking", diagnostic=dict(
        trade_id=key, native_trade_id=key, newly_booked=True, maker=maker, side=side,
        price_atoms=100, quantity_atoms=qty, receive_ns=110_000_000, execution_ms=100))


def rows(*events):
    return {(r["clock"], r["role"]): r for r in analyze([session(events)], 2)
            if r["horizon_ms"] == 10}


class Markout(TestCase):
    def test_net_requires_confirmed_fee_and_accumulates_corrections(self):
        f, correction = fill(), fill()
        f["diagnostic"].update(gross_cash_18="-1000", fee_delta_18="0", fee_known=False)
        correction["diagnostic"].update(newly_booked=False, fee_delta_18="10", fee_known=True)
        events = [touch(90, 100), f, touch(110, 102), touch(130, 98)]
        self.assertIsNone(rows(*events)["exchange", "maker"]["net_weighted_ticks"])
        r = rows(*events, correction)["exchange", "maker"]
        self.assertEqual(r["net_weighted_ticks"], 1.)
        correction["diagnostic"]["fee_delta_18"] = "-10"
        self.assertEqual(rows(*events, correction)["exchange", "maker"]["net_weighted_ticks"], 2.)

    def test_clocks_roles_volume_and_rebooking(self):
        reb = fill()
        reb["diagnostic"]["newly_booked"] = False
        r = rows(touch(90, 100), fill(), reb, fill(2, -1, 3), fill(3, -1, 2, False),
                 touch(110, 102), touch(120, 96), touch(130, 88))
        self.assertEqual(r["exchange", "maker"]["observations"], 2)
        self.assertEqual(r["exchange", "maker"]["weighted_ticks"], -0.75)
        self.assertEqual(r["local", "maker"]["weighted_ticks"], 0.75)
        self.assertEqual(r["exchange", "non_maker"]["weighted_ticks"], -1.5)

    def test_no_native_fallback_or_endpoint_at_equal_watermark(self):
        end = dict(reason="process_exit_clean", mono_ns=200_000_000)
        for events in [[touch(90, 100), fill(), touch(110, 102), end],
                       [touch(90, 100), fill(), touch(110, 102), touch(130, 88), end]]:
            if len(events) == 5:
                events[2]["diagnostic"]["transaction_ms"] = None
            r = rows(*events)
            self.assertIsNone(r["exchange", "maker"]["weighted_ticks"])
            self.assertEqual(r["local", "maker"]["weighted_ticks"], 1.5)

    def test_ticker_and_observation_are_independent(self):
        move = touch(125, 96)
        move["diagnostic"]["ticker_ns"] = 115_000_000
        events = [touch(90, 100), fill(), move, touch(140, 98)]
        r = rows(*events)
        self.assertEqual(r["local", "maker"]["weighted_ticks"], 0.5)
        self.assertEqual(r["ticker", "maker"]["weighted_ticks"], -1.5)
        move["diagnostic"]["ticker_ns"] = None
        self.assertIsNone(rows(*events)["ticker", "maker"]["weighted_ticks"])

    def test_discontinuities(self):
        for change in [touch(105, None), touch(105, 100, 2), touch(105, 100, 1, 2)]:
            r = rows(touch(90, 100), fill(), change, touch(130, 88))
            self.assertTrue(all(row["observations"] == 0 for row in r.values()))
        r = rows(touch(90, 100), fill(), touch(105, 100), touch(110, 102))
        self.assertIsNone(r["local", "maker"]["weighted_ticks"])

    def test_rotation_and_trade_identity(self):
        with TemporaryDirectory() as tmp:
            def part(i, events):
                p = Path(tmp) / f"runlog-summary-123-456-{i:020}-cap33554432.ndjson"
                p.write_text("".join(json.dumps(e)+"\n" for e in events))
                return p
            a = part(0, [dict(reason="command_preparation", diagnostic=dict(tick_atoms=2)),
                         touch(90, 100), fill()])
            b = part(1, [touch(130, 102)])
            self.assertEqual(next(load([b, a, a], None))["observations"], 1)
            with self.assertRaises(ValueError):
                load([b], 2)
            with self.assertRaises(ValueError):
                load([a, b], 1)
