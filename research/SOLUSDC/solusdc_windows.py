"""Read runlog-summary NDJSON on stdin. Emit aggregate counters only, one service at a time."""
import json
import sys
from collections import Counter

def summarize(rows, service):
    totals = Counter()
    seen = set()
    missing_mark = []
    missing_cash = []
    failed_attribution = []
    latency = {}
    additive = ("decisions_applied decisions_unknown unknown_conditional_deadline "
                "fills_reverse_observed fills_with_reverse_resting reverse_refill_count "
                "reverse_refill_ns both_resting_ns single_resting_ns economic_dual_ns "
                "desired_dual_ns interval_query_ns scan_elapsed_ns decisions_pending_entry "
                "decisions_without_live_status bid_with_pending_entry_ns ask_with_pending_entry_ns "
                "bid_gap_pending_entry_ns ask_gap_pending_entry_ns").split()
    for line in rows:
        row = json.loads(line)
        if row.get("reason") != "operating_window":
            continue
        if row["diagnostic"]["service_identity"]["sequence"] != service:
            continue
        key = (row["seq"], row["mono_ns"])
        if key in seen:
            raise ValueError(f"duplicate window {key}")
        seen.add(key)
        # The emitter omits zero-valued counters. Check conservation per window.
        c = Counter(row["values"])
        for total, parts in [
            ("authorized_ns", ["flat_authorized_ns", "inventory_authorized_ns"]),
            ("authorized_ns", ["both_resting_ns", "single_resting_ns", "no_resting_ns"]),
            ("both_resting_ns", ["inventory_both_resting_ns", "flat_both_resting_ns"]),
            ("inventory_authorized_ns", ["reverse_resting_ns", "reverse_missing_ns"]),
            ("reverse_missing_ns", ["reverse_placing_ns", "reverse_changing_ns",
                "reverse_unknown_ns", "reverse_unverified_ns"] +
                [k for k in c if k.startswith("reverse_gap_") and k.endswith("_ns")]),
        ]:
            if c[total] != sum(c[k] for k in parts):
                raise ValueError(f"{key}: inconsistent {total}")
        if c["wealth_marked"] != 1 or "trading_wealth_change_18" not in c:
            missing_mark.append(row["seq"])
        if "trading_cash_change_18" not in c:
            missing_cash.append(row["seq"])
        if c["attribution_checked"] != 1 or c.get("attribution_residual_18") != 0:
            failed_attribution.append(row["seq"])
        for stage in ("decision_compute", "receive_to_decision", "refill_to_resting"):
            if c[stage+"_n"]:
                values = latency.setdefault(stage, [])
                values.append((row["mono_ns"], {k:c.get(stage+"_"+k) for k in ("n","p50_ns","p99_ns","max_ns")}))
        totals.update(c)
    if not seen or not totals["authorized_ns"]:
        raise ValueError("no authorized sample")
    def pct(num, den):
        return round(100 * totals[num] / totals[den], 4) if totals[den] else None
    out = dict(service=service, windows=len(seen), authorized_ns=totals["authorized_ns"],
               reverse_missing_ns=totals["reverse_missing_ns"])
    out["percent"] = {k: pct(k, d) for k, d in [
        ("both_resting_ns", "authorized_ns"), ("flat_both_resting_ns", "flat_authorized_ns"),
        ("inventory_both_resting_ns", "inventory_authorized_ns"),
        ("reverse_resting_ns", "inventory_authorized_ns"),
        ("decisions_unknown", "decisions_applied"), ("unknown_conditional_deadline", "decisions_unknown"),
        ("fills_with_reverse_resting", "fills_reverse_observed")]}
    for kind in ("economic", "desired"):
        known = kind + "_known_ns"
        if totals[known]:
            out["percent"][known] = pct(known, "authorized_ns")
            out["percent"][kind + "_dual_ns"] = pct(kind + "_dual_ns", "authorized_ns")
    out["missing_by_primary_ns"] = {k: n for k, n in totals.most_common()
        if (k.startswith("reverse_gap_") and k.endswith("_ns")) or
        k in ("reverse_placing_ns","reverse_changing_ns","reverse_unverified_ns","reverse_unknown_ns")}
    # Cross-version comparison only. Never include this subtotal in the partition.
    out["legacy_decision_unknown_equivalent_ns"] = sum(
        totals[f"reverse_gap_{cause}_ns"] for cause in
        ("decision_unknown", "conditional_deadline", "queue_budget", "solver_budget"))
    out["counts_and_ns"] = {k: totals[k] for k in additive}
    out["accounting"] = {
        "missing_mark_windows": missing_mark,
        "missing_cash_windows": missing_cash,
        "unchecked_or_nonzero_residual_windows": failed_attribution,
        "cash_change_18": None if missing_cash else totals["trading_cash_change_18"],
        "wealth_change_18": None if missing_mark else totals["trading_wealth_change_18"],
    }
    out["latency"] = {stage: {"samples":sum(v["n"] for _,v in data),
        "max_ns":max(v["max_ns"] for _,v in data), "last_observed_window":max(data, key=lambda item:item[0])[1]}
        for stage,data in latency.items()}
    return out

if __name__ == "__main__":
    print(json.dumps(summarize(sys.stdin, int(sys.argv[1])), indent=2))
