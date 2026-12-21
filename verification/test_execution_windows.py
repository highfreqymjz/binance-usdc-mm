from unittest import TestCase
from execution_windows import windows


def measure(bounds, sent=15, effect_send=15):
    events = [dict(reason="observed_touch", diagnostic=dict(
        observed_ns=t, epoch=1, connection=1, bid_ask_atoms=[m-1, m+1]))
              for t, m in [(1, 100), (17, 102), (19, 102), (22, 99)]]
    events += [
        dict(reason="command_preparation", diagnostic=dict(
            commands=[dict(id=42, action={"Post": {}})], cut_ns=10, tick_atoms=1,
            quantity_limits=dict(mid_ticks=100, fair_ticks=101, horizon_ns=10, public_horizon_ns=5, partial_depth=False))),
        dict(reason="command_timing", command=42, diagnostic=dict(
            stage="dispatch", send_ns=sent, durable_observed_ns=14, durable_wait_ns=2)),
        dict(reason="command_timing", command=42, diagnostic=dict(
            stage="effect", send_ns=effect_send, effective_ms=99999, delay_bounds_ns=bounds))]
    report, = windows(events)
    return report


class ExecutionWindows(TestCase):
    def test_edge_can_disappear_before_effect(self):
        row = measure([2, 3])
        self.assertEqual((row["gain_at_cut"], row["gain_at_effect"]), (3, -1))
        self.assertEqual(row["cut_to_effect_ns"], [7, 8])
        self.assertEqual(row["durable_to_send_ns"], 1)

    def test_clock_uncertainty_and_wrong_attempt_censor(self):
        self.assertEqual(measure([1, 3])["censored"], "unidentified_visible_price")
        self.assertEqual(measure([4, 5])["censored"], "straddles_horizon")
        self.assertEqual(measure([5, 6])["censored"], "late")
        self.assertEqual(measure([2, 3], effect_send=14)["censored"], "missing_effect_proof")
