#!/usr/bin/env python3
"""Decompose the horizon residual of a quote-edge release's post candidates.

Reads the counterfactual windows of a `sim-replay` report (rows of
`Counterfactual::windows`) and the release's calibration report
(`calibrate-edge-release --report`). For each window (one post candidate
followed for the value horizon on a simulated venue):
  realized = marked wealth change + the model's terminal close of the
             position at the horizon (close ticks per lot + taker fee),
  residual = realized - Q_hat (model value of posting, at decision).
Splits the comparison into the fill probability (realized fill share vs
the model's 1 - exp(-lambda tau), lambda from the fitted fill law at the
decided edge scaled by the Hawkes memory) and the value of a fill (the
realized horizon markout of filled windows vs the model's fill value:
edge at decision + adverse displacement), grouped by queue world, side,
spread, touch imbalance and memory bin. Counterfactual: hypothetical own
orders on public data; not own-fill evidence.
"""
import argparse, json, math, statistics as st, sys
from collections import defaultdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--report", nargs="+", required=True)
    ap.add_argument("--calibration", required=True)
    ap.add_argument("--strategy", default="release_point_estimate")
    ap.add_argument("--taker-fee-bp", type=float, default=4.0)
    ap.add_argument("--latency-s", type=float, default=0.07)
    ap.add_argument("--quantity", type=float, default=0.01)
    ap.add_argument("--price-decimals", type=int, default=4)
    ap.add_argument("--output", required=True)
    a = ap.parse_args()
    cal = json.load(open(a.calibration))
    f = cal["fitted"]
    laws = f["fill"][0]["laws"]
    hk = f.get("hawkes")
    close_ticks = f["close_ticks"][0]["ticks_per_lot"]
    # Passive-exit terminal (template after 08521f1): only the taker share
    # of the exit pays the taker fee; absent: a full taker close.
    taker_share = f["close_ticks"][0].get("taker_share", 1.0)
    disp = {}
    for x in cal.get("adverse_selection", []):
        disp[x["side"]] = x["displacement_bp"]
    rows = []
    for path in a.report:
        r = json.load(open(path))["report"]
        for run in r["runs"]:
            c = (run.get("release") or {}).get("counterfactual")
            if run["strategy"] != a.strategy or not c:
                continue
            for w in c["windows"]:
                if "t1_ns" not in w:
                    continue
                w["queue"] = run["queue"]
                rows.append(w)
    scale = 10 ** a.price_decimals
    out_rows = []
    for w in rows:
        tick = w["tick"] / scale
        side = w["side"]
        k = 0 if side > 0 else 1
        mark0, mark1 = w["mark0"] / scale, w["mark1"] / scale
        pos = w["position"] / w["lot"]
        close = abs(pos) * a.quantity * (close_ticks * tick + taker_share * mark1 * a.taker_fee_bp * 1e-4)
        realized = w["wealth_marked_usdc"] - close
        e = w["coordinates"][k]
        law = laws[k]
        lam = law["join_rate"] * math.exp(-law["decay_per_tick"] * (e - law["join_edge"]))
        if hk and len(w["coordinates"]) > 3:
            lam *= (hk["baseline"] + hk["excitation"] * w["coordinates"][3]) / hk["mean_rate"]
        tau = (w["t1_ns"] - w["t_ns"]) * 1e-9 - a.latency_s
        p_model = 1 - math.exp(-lam * max(tau, 0.0))
        filled = w["fill"] is not None
        # Model value of a fill at decision: the order's edge plus the
        # adverse displacement on the post-fill inventory, less the close.
        fill_value_model = a.quantity * (e * tick + disp.get(side, 0.0) * 1e-4 * mark0) \
            - a.quantity * (close_ticks * tick + taker_share * mark0 * a.taker_fee_bp * 1e-4)
        bid, ask = w.get("bid"), w.get("ask")
        spread = (ask[0] - bid[0]) // w["tick"] if bid and ask else None
        imb = (bid[1] - ask[1]) / (bid[1] + ask[1]) if bid and ask and bid[1] + ask[1] > 0 else 0.0
        own_imb = imb if side > 0 else -imb
        mem = w["coordinates"][3] if len(w["coordinates"]) > 3 else 0.0
        out_rows.append(dict(queue=w["queue"], side="bid" if side > 0 else "ask", spread=spread,
                             imbalance="thick" if own_imb > 0.6 else "thin" if own_imb < -0.6 else "mid",
                             memory="0" if mem < 0.5 else "<3" if mem < 3 else ">=3",
                             q_hat=w["q_hat"], realized=realized, residual=realized - w["q_hat"],
                             p_model=p_model, filled=filled,
                             fill_value_model=fill_value_model,
                             fill_value=realized if filled else None))
    def summary(rs):
        n = len(rs)
        fl = [r for r in rs if r["filled"]]
        return {"n": n, "mean_q_hat": st.fmean(r["q_hat"] for r in rs),
                "mean_realized": st.fmean(r["realized"] for r in rs),
                "mean_residual": st.fmean(r["residual"] for r in rs),
                "fill_share": len(fl) / n, "model_fill_probability": st.fmean(r["p_model"] for r in rs),
                "mean_fill_value": st.fmean(r["fill_value"] for r in fl) if fl else None,
                "mean_model_fill_value": st.fmean(r["fill_value_model"] for r in fl) if fl else None,
                "unfilled_realized": st.fmean(r["realized"] for r in rs if not r["filled"]) if n > len(fl) else None}
    groups = {}
    for key in ["queue", "side", "spread", "imbalance", "memory"]:
        g = defaultdict(list)
        for r in out_rows:
            g[(r["queue"], r[key]) if key != "queue" else (r["queue"],)].append(r)
        groups[key] = {"/".join(map(str, k)): summary(v) for k, v in sorted(g.items(), key=lambda x: str(x[0])) if v}
    # Direct horizon bound (design 7.4): the residual of each window is
    # already a whole-horizon comparison (no accumulation over reviews);
    # 60 s block means, circular block bootstrap, 97.5 % of |mean|.
    import random
    direct = {}
    for queue in sorted({r["queue"] for r in out_rows}):
        blocks = defaultdict(list)
        for r, w in zip(out_rows, rows):
            if r["queue"] == queue:
                blocks[w["t_ns"] // 60_000_000_000].append(r["residual"])
        means = [st.fmean(v) for _, v in sorted(blocks.items())]
        rng = random.Random(7)
        by = {}
        for length in (1, 5, 10, 20):
            n = len(means)
            if n < 2 * length:
                continue
            ms = []
            for _ in range(2000):
                acc, taken = [], 0
                while taken < n:
                    s0 = rng.randrange(n)
                    for k in range(min(length, n - taken)):
                        acc.append(means[(s0 + k) % n])
                    taken += min(length, n - taken)
                ms.append(abs(st.fmean(acc)))
            ms.sort()
            by[length] = ms[int(round(0.975 * (len(ms) - 1)))]
        direct[queue] = {"blocks": len(means), "mean_window_residual": st.fmean(means) if means else None,
                         "upper_abs_mean_by_block_length": by, "bound_money": max(by.values()) if by else None}
    out = {"windows": len(out_rows), "groups": groups, "direct_horizon_bound": direct, "command": sys.argv,
           "caveat": "counterfactual: hypothetical own orders on public data, queue bounds front/back, no own fills"}
    json.dump(out, open(a.output, "w"), indent=1)
    print(json.dumps(groups["queue"], indent=1))


if __name__ == "__main__":
    main()
