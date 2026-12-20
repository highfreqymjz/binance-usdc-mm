"""Attribute complete flat-to-flat maker cycles from ordered, clean session summaries."""
import json
import sys
from decimal import Decimal
from pathlib import Path


def cycles(paths):
    orders = {}
    position = 0
    fills = []
    touches = {}
    clean = False
    for path in paths:
        with path.open() as stream:
            for line in stream:
                event = json.loads(line, parse_float=Decimal)
                kind = event["reason"]
                d = event.get("diagnostic")
                if kind == "process_exit_clean":
                    clean = True
                elif kind == "command_preparation":
                    limits = d.get("quantity_limits") or {}
                    for command in d["commands"]:
                        op, order = next(iter(command["action"].items()))
                        if op not in ("Post", "Amend"):
                            continue
                        key = order["key"]
                        generation = order.get("new_generation", key["generation"])
                        orders[key["id"], generation] = (
                            order["price"] * d["tick_atoms"], limits.get("fair_ticks"),
                            d["tick_atoms"], d["lot_atoms"], d["cut_ns"])
                elif kind == "observed_touch":
                    touches.setdefault(d["booking_through"], d)
                elif kind == "fill_booking" and d["newly_booked"]:
                    position += d["side"] * d["quantity_atoms"]
                    fills.append(d)
    if position or not clean:
        raise ValueError("Incomplete session or nonzero net fills")
    group = []
    for fill in fills:
        group.append(fill)
        position += fill["side"] * fill["quantity_atoms"]
        if position:
            continue
        if all(f["maker"] for f in group):
            yield attribute(group, orders, touches)
        group = []


def attribute(group, orders, touches):
    volume = edge = drift = gross = wait = inventory = Decimal(0)
    observed = True
    for f in group:
        price, fair, tick, lot, cut = orders[f["order_id"], f["generation"]]
        if price != f["price_atoms"] or fair is None or cut > f["receive_ns"]:
            raise ValueError("Missing or inconsistent quote evidence")
        qty = Decimal(f["side"] * f["quantity_atoms"]) / lot
        ticks = Decimal(price) / tick
        volume += abs(qty)
        edge += qty * (fair - ticks)
        drift -= qty * fair
        gross -= qty * ticks
        touch = touches.get(f["booking_sequence"])
        if not touch or not touch.get("bid_ask_atoms") or not touch.get("ticker_ns") or not (
            cut <= touch["ticker_ns"] <= f["receive_ns"]
        ):
            observed = False
            continue
        mid = Decimal(sum(touch["bid_ask_atoms"])) / (2 * tick)
        wait += qty * (mid - fair)
        inventory -= qty * mid
    if edge + drift != gross or (observed and wait + inventory != drift):
        raise ValueError("Attribution failed to reconcile")
    return dict(lots=volume / 2, quote_edge=edge, reference_change=drift,
                quote_to_touch=wait if observed else None,
                touch_change=inventory if observed else None, gross=gross)


if __name__ == "__main__":
    sessions = {}
    for name in set(sys.argv[1:]):
        path = Path(name)
        sessions.setdefault(path.name.rsplit("-", 2)[0], []).append(path)
    for session, paths in sorted(sessions.items()):
        for index, row in enumerate(cycles(sorted(paths))):
            print(json.dumps(dict(session=session, cycle=index, **row), default=str))
