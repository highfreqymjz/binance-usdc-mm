#!/usr/bin/env python3
"""Independent checks of the production replay (crates/exchange-connectors/examples/market_replay.rs).

  # book: production samples vs an independent rebuild of the same recording
  python3 replay_check.py books --src kf --symbol PF_XBTUSD --samples s.ndjson REC.ndjson.gz [...]
  python3 replay_check.py books --src bn --symbol BTCUSDC  --samples s.ndjson REC.ndjson.gz
  # sequence semantics in the raw recording vs the gaps production reported
  python3 replay_check.py sequences --src kf --symbol PF_XBTUSD --events events.ndjson.gz REC...
  # T02: same fact type, different size/side/depth -> is the observation different?
  python3 replay_check.py distinguish --events events.ndjson.gz

The recording files must be given in the order they were piped into the replay
(``gzip -dc a b | market_replay ...``): input line ``i`` is counted over that
concatenation. The rebuilds are l2book.KFReplay (Kraken Futures) and
l2book.BNReplay (Binance USD-M, the documented lastUpdateId/U/u/pu rules); neither
shares code with the Rust connector. Output is one JSON document on stdout.
"""
import argparse
import collections
import decimal
import gzip
import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import l2book  # noqa: E402

D = decimal.Decimal


def raw_lines(paths):
    """Every line of the concatenated recording, as `gzip -dc` prints them (a
    truncated gzip tail ends the file)."""
    for p in paths:
        opener = gzip.open if p.endswith(".gz") else open
        try:
            with opener(p, "rt", encoding="utf-8") as f:
                for line in f:
                    yield line
        except EOFError:     # truncated gzip tail (file still being written)
            continue


def indexed_records(paths, at_boundary):
    """Parsed records in input-line order. ``at_boundary(i)`` is called once line
    i has been completely consumed by the downstream replay (just before line
    i+1 is handed out)."""
    i = -1
    for line in raw_lines(paths):
        if i >= 0:
            at_boundary(i)
        i += 1
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        if "rs" in rec:
            try:
                rec["r"] = json.loads(rec["rs"])
            except ValueError:
                pass
        yield rec


def open_any(p):
    return gzip.open(p, "rt", encoding="utf-8") if p.endswith(".gz") else open(p, encoding="utf-8")


def load_samples(path):
    out = {}
    with open_any(path) as f:
        for line in f:
            s = json.loads(line)
            out[s["i"]] = s
    return out


def books(a):
    samples = load_samples(a.samples)
    n_levels = a.levels
    result = collections.Counter()
    mismatches = []
    state = {}

    def compare(i):
        s = samples.get(i)
        if s is None:
            return
        result["samples"] += 1
        top = rep.top(a.symbol, n_levels)
        if top is None:
            result["independent_invalid"] += 1
            if len(mismatches) < 20:
                mismatches.append({"i": i, "why": "independent book invalid"})
            return
        bids, asks = top
        if a.src == "kf":
            want = ([(float(p), float(q)) for p, q in s["bids"][:n_levels]],
                    [(float(p), float(q)) for p, q in s["asks"][:n_levels]])
            got = ([(p, q) for p, q in bids], [(p, q) for p, q in asks])
        else:
            want = ([(D(p), D(q)) for p, q in s["bids"][:n_levels]],
                    [(D(p), D(q)) for p, q in s["asks"][:n_levels]])
            got = (list(bids), list(asks))
        levels = len(want[0]) + len(want[1])
        result["levels_compared"] += levels
        if want == got:
            result["equal"] += 1
        else:
            result["unequal"] += 1
            if len(mismatches) < 20:
                mismatches.append({"i": i, "production": s, "independent": [[[str(p), str(q)] for p, q in side] for side in got]})
        state["last"] = i

    records = indexed_records(a.recordings, compare)
    if a.src == "kf":
        rep = l2book.KFReplay(records, symbols={a.symbol})
    else:
        rep = l2book.BNReplay(records, symbols={a.symbol})
    for _ in rep:
        pass
    out = {"check": "books", "src": a.src, "symbol": a.symbol, "levels_per_side": n_levels,
           "production_samples": len(samples), "result": dict(result),
           "independent_stats": dict(rep.stats), "first_mismatches": mismatches}
    json.dump(out, sys.stdout, indent=1, default=str)
    print()
    ok = result["unequal"] == 0 and result["independent_invalid"] == 0 and result["samples"] == len(samples)
    return 0 if ok else 1


def production_events(path):
    with open_any(path) as f:
        for line in f:
            yield json.loads(line)


def sequences(a):
    """Raw sequence semantics of the recording vs the gaps production reported."""
    jumps = []
    per_conn_first = collections.Counter()
    deltas = 0
    last = {}
    if a.src == "kf":
        for i, line in enumerate(raw_lines(a.recordings)):
            if a.symbol not in line:
                if '"mk":"connect"' in line:
                    last = {}
                continue
            rec = json.loads(line)
            if "mk" in rec:
                if rec["mk"] in ("connect",):
                    last = {}
                continue
            m = rec.get("r") or {}
            if m.get("product_id") != a.symbol:
                continue
            feed = m.get("feed")
            if feed == "book_snapshot":
                last["book"] = m["seq"]
                per_conn_first["snapshots"] += 1
            elif feed == "book":
                deltas += 1
                prev = last.get("book")
                if prev is None:
                    per_conn_first["delta_before_snapshot"] += 1
                elif m["seq"] != prev + 1:
                    jumps.append({"i": i, "kind": "book", "expected": prev + 1, "got": m["seq"], "c": rec["c"]})
                last["book"] = m["seq"]
            elif feed == "trade":
                prev = last.get("trade")
                if prev is not None and m["seq"] != prev + 1:
                    jumps.append({"i": i, "kind": "trade", "expected": prev + 1, "got": m["seq"], "c": rec["c"]})
                last["trade"] = m["seq"]
            elif feed == "trade_snapshot":
                seqs = [t["seq"] for t in m.get("trades", []) if "seq" in t]
                if seqs:
                    last["trade"] = max(seqs)
    else:
        for i, line in enumerate(raw_lines(a.recordings)):
            if a.symbol not in line and '"mk":"connect"' not in line:
                continue
            rec = json.loads(line)
            if "mk" in rec:
                if rec["mk"] == "connect":
                    last = {}
                continue
            d = (rec.get("r") or {}).get("data") or {}
            if d.get("s") != a.symbol or d.get("e") != "depthUpdate":
                continue
            deltas += 1
            prev = last.get("u")
            if prev is not None and d["pu"] != prev:
                jumps.append({"i": i, "kind": "pu", "expected": prev, "got": d["pu"], "c": rec["c"]})
            last["u"] = d["u"]
    prod_gaps = []
    prod_reasons = collections.Counter()
    for e in production_events(a.events):
        if e.get("gap"):
            prod_gaps.append(e["i"])
            prod_reasons[e["book"]["reason"]] += 1
    book_jumps = [j["i"] for j in jumps if j["kind"] in ("book", "pu")]
    out = {"check": "sequences", "src": a.src, "symbol": a.symbol, "book_deltas_in_recording": deltas,
           "raw": dict(per_conn_first), "raw_jumps": jumps,
           "production_gap_lines": prod_gaps, "production_gap_reasons": dict(prod_reasons),
           "raw_book_jumps_without_production_gap": sorted(set(book_jumps) - set(prod_gaps)),
           "production_gaps_without_raw_jump": sorted(set(prod_gaps) - set(book_jumps))}
    json.dump(out, sys.stdout, indent=1)
    print()
    return 0


OBS_KEYS = ("reference", "inventory", "cash", "market_source_time", "bid_levels", "ask_levels",
            "bids_hash", "asks_hash", "remaining", "acknowledged", "cumulative_fills",
            "order_generations", "terminal_orders")


def _top(obs, side):
    rows = obs.get(side + "_top") or []
    return tuple(rows[0]) if rows else None


def distinguish(a):
    """T02, observed data only. For each committed batch, compare the observation the
    model receives after it (label + Delivered, ``time`` excluded) with the one after
    the previous record: that difference is everything the batch told the model.
    Then pair real batches with the same label that differ in trade size, trade side
    or depth, and ask whether what they told the model differs."""
    by_label = collections.Counter()
    effects = collections.defaultdict(collections.Counter)
    pairs = collections.defaultdict(collections.Counter)
    examples = {}
    prev_obs = None
    last = {}
    for e in production_events(a.events):
        obs = e.get("obs")
        lab = e.get("label")
        before, prev_obs = prev_obs, obs
        if not lab or obs is None or before is None:
            continue
        by_label[lab] += 1
        changed = sorted(k for k in OBS_KEYS if before.get(k) != obs.get(k))
        top_changed = _top(before, "bids") != _top(obs, "bids") or _top(before, "asks") != _top(obs, "asks")
        facts = e.get("facts") or []
        info = {"i": e["i"], "facts": facts, "observation_change": changed, "top_changed": top_changed}
        if lab == "trade":
            effects["trade"]["batches"] += 1
            effects["trade"]["observation_unchanged"] += int(not changed)
            t1 = facts[0]["trade"]
            p = last.get("trade")
            if p is not None:
                t0 = p["facts"][0]["trade"]
                for kind, differs in (("trade_qty", D(t0["qty"]) != D(t1["qty"])),
                                      ("trade_side", t0["side"] != t1["side"])):
                    if not differs:
                        continue
                    same = p["observation_change"] == changed
                    pairs[kind]["pairs"] += 1
                    pairs[kind]["same_label_and_same_observation_change"] += int(same)
                    examples.setdefault((kind, same), {"kind": kind, "same_observation_change": same,
                                                       "first": p, "second": info})
            last["trade"] = info
        elif lab == "book_delta":
            effects["book_delta"]["batches"] += 1
            effects["book_delta"]["ladder_changed"] += int("bids_hash" in changed or "asks_hash" in changed)
            effects["book_delta"]["best_level_changed"] += int(top_changed)
            p = last.get("book_delta")
            if p is not None:
                d0, d1 = p["facts"][0]["delta"], facts[0]["delta"]
                if (d0["b"], d0["a"]) != (d1["b"], d1["a"]):
                    for kind, flag in (("delta_depth_only", not top_changed and not p["top_changed"]),
                                       ("delta_any", True)):
                        if not flag:
                            continue
                        pairs[kind]["pairs"] += 1
                        same = p["observation_change"] == changed
                        pairs[kind]["same_label_and_same_observation_change"] += int(same)
                        examples.setdefault((kind, same), {"kind": kind, "same_observation_change": same,
                                                           "first": p, "second": info})
            last["book_delta"] = info
        else:
            effects[lab]["batches"] += 1
            effects[lab]["observation_unchanged"] += int(not changed)
    out = {"check": "distinguish", "labels": dict(by_label),
           "observation_effect_by_label": dict((k, dict(v)) for k, v in effects.items()),
           "consecutive_same_label_pairs": dict((k, dict(v)) for k, v in pairs.items()),
           "examples": list(examples.values())}
    json.dump(out, sys.stdout, indent=1)
    print()
    return 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("books")
    b.add_argument("--src", choices=("kf", "bn"), required=True)
    b.add_argument("--symbol", required=True)
    b.add_argument("--samples", required=True)
    b.add_argument("--levels", type=int, default=10)
    b.add_argument("recordings", nargs="+")
    s = sub.add_parser("sequences")
    s.add_argument("--src", choices=("kf", "bn"), required=True)
    s.add_argument("--symbol", required=True)
    s.add_argument("--events", required=True)
    s.add_argument("recordings", nargs="+")
    d = sub.add_parser("distinguish")
    d.add_argument("--events", required=True)
    a = ap.parse_args(argv)
    return {"books": books, "sequences": sequences, "distinguish": distinguish}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
