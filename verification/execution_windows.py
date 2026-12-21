"""One ordered runlog session on stdin. Never mix exchange and process clocks."""
from bisect import bisect_right
from collections import defaultdict
import json
import sys

from fill_markout import TouchSeries


def difference(end, start):
    if end is not None and start is not None and end >= start:
        return end-start
    return None


def observed_prices(touches, tick, start, lower, upper, end):
    # Require a single connected observation block and a later watermark.
    candidates = []
    for times, mids in touches.blocks:
        if times[0] > start or times[-1] <= end:
            continue
        i = bisect_right(times, lower)-1
        j = bisect_right(times, upper)
        if any(p != mids[i] for p in mids[i:j]):
            return None
        candidates.append((mids[i]/(2*tick), mids[bisect_right(times, end)-1]/(2*tick)))
    return candidates[0] if len(candidates) == 1 else None


def windows(records):
    pending = {}
    timings = defaultdict(dict)
    touches = TouchSeries("local", "observed_ns")
    for event in records:
        d = event.get("diagnostic") or {}
        kind = event["reason"]
        if kind == "observed_touch":
            touches.add(d)
        elif kind == "command_preparation" and d.get("quantity_limits"):
            for cmd in d["commands"]:
                action, = cmd["action"]
                if action in ("Post", "Amend"):
                    if cmd["id"] in pending:
                        raise ValueError("duplicate preparation or mixed runs")
                    pending[cmd["id"]] = action, d
        elif kind == "command_timing" and d.get("stage") in ("effect", "dispatch"):
            key = event["command"], d.get("send_ns")
            if d["stage"] in timings[key]:
                raise ValueError("ambiguous attempt identity")
            timings[key][d["stage"]] = d
    for (command, sent), trace in timings.items():
        if command not in pending or "dispatch" not in trace:
            continue
        action, prep = pending[command]
        start = prep["cut_ns"]
        limits = prep["quantity_limits"]
        h = limits["horizon_ns"]
        end = start+h
        dispatch = trace["dispatch"]
        effect = trace.get("effect", {})
        bounds = effect.get("delay_bounds_ns")
        result = dict(command=command, action=action, origin_ns=start, horizon_ns=h,
                      public_horizon_ns=limits["public_horizon_ns"],
                      partial_depth=limits["partial_depth"],
                      ingress_to_cut_ns=difference(start, dispatch.get("decision_ingress_ns")),
                      cut_to_attempt_ns=difference(dispatch.get("attempt_ns"), start),
                      durable_wait_ns=dispatch.get("durable_wait_ns"),
                      durable_to_send_ns=difference(sent, dispatch.get("durable_observed_ns")),
                      cut_to_send_ns=difference(sent, start), effective_ms=effect.get("effective_ms"))
        if not bounds or sent is None or sent < start or not 0 <= bounds[0] <= bounds[1]:
            result["censored"] = "missing_effect_proof"
        else:
            lo, hi = [sent+t for t in bounds]
            result["cut_to_effect_ns"] = [lo-start, hi-start]
            if hi >= end:
                result["censored"] = "late" if lo >= end else "straddles_horizon"
            elif (pair := observed_prices(touches, prep["tick_atoms"], start, lo, hi, end)):
                at_effect, terminal = pair
                error = (terminal-limits["fair_ticks"])**2
                result.update(censored=None, fair_loss=error,
                              gain_at_cut=(terminal-limits["mid_ticks"])**2-error,
                              gain_at_effect=(terminal-at_effect)**2-error)
            else:
                result["censored"] = "unidentified_visible_price"
        yield result


if __name__ == "__main__":
    for row in windows(map(json.loads, sys.stdin)):
        print(json.dumps(row, allow_nan=False))
