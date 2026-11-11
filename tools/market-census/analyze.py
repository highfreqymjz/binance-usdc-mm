#!/usr/bin/env python3
"""Passive-fill (maker) edge from public trades + book snapshots. Screening, not a backtest.

  python3 analyze.py --data data/binance --out report.md
  python3 analyze.py --legacy-kraken ~/Projects/kraken-census/data --until 1794412800 --out r.md

Measurement (the corrected method of the 2026-11-11 Kraken study):
  * touch fills: one event per TAKER ORDER (fills sharing timestamp+side, or one taker-order
    id, are merged); the resting maker at the touch is filled at the sweep's best price.
    Optimistic: assumes we were first in the queue at that price.
  * trade-through fills (conservative): at every book snapshot k we rest a bid at B_k and an ask
    at A_k, live from T_k+lat to T_{k+1}+lat; filled only if a taker prints strictly THROUGH our
    price (everyone at our price must have been filled). Fill price = our quote.
  * edge (bp) = maker_dir * (mid(t+h) - fill_px) / fill_px * 1e4, mid linearly interpolated
    between snapshots (gap <= 12 s); primary h = 60 s, also 300 s. Net = gross - maker fee.
  * standard errors are clustered by 5-minute wall-clock block (events are not independent).
  * simple (equal-weight) means per taker order; notional weighting is shown only as a
    diagnostic, because deep sweep levels dominate it and a touch maker does not get them.
  * time split 60/40: rule search, bins and the OLS fit use only the first 60 % of time.
  * trade-id holes (missed trades) are always reported.
"""
import argparse
import bisect
import collections
import itertools
import json
import math
import os
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import dataset as dsmod  # noqa: E402

FEATS = ["spread", "imb_m", "vol60", "vol300", "flow_m", "basis_m", "fund_m", "btc_m", "own_m"]
NAN = float("nan")


# ----------------------------------------------------------------------------- statistics
def ncdf(x):
    return 0.5 * (1 + math.erf(x / math.sqrt(2)))


def cluster_se(vals, keys):
    """SE of the mean, clustered on keys: sqrt(G/(G-1) * sum_g (sum_{i in g}(v_i - m))^2) / n."""
    n = len(vals)
    if n < 2:
        return NAN
    m = sum(vals) / n
    g = collections.defaultdict(float)
    for v, k in zip(vals, keys):
        g[k] += v - m
    G = len(g)
    if G < 2:
        return NAN
    return math.sqrt(sum(x * x for x in g.values()) * G / (G - 1)) / n


def naive_se(vals):
    n = len(vals)
    if n < 2:
        return NAN
    m = sum(vals) / n
    return math.sqrt(sum((x - m) ** 2 for x in vals) / (n - 1) / n)


def stats(es, key="g60", fee=0.0, block=300):
    """(n, mean, cluster se, t) of e[key] - fee over events with a value."""
    v, k = [], []
    for e in es:
        x = e[key]
        if x is not None:
            v.append(x - fee)
            k.append(int(e["t"] // block))
    if len(v) < 2:
        return (len(v), NAN, NAN, NAN)
    m = sum(v) / len(v)
    se = cluster_se(v, k)
    return (len(v), m, se, m / se if se and se > 0 else NAN)


def holm(pvals, alpha=0.05):
    """Indices (into pvals) rejected by Holm's step-down procedure."""
    order = sorted(range(len(pvals)), key=lambda i: pvals[i])
    k = len(pvals)
    out = []
    for j, i in enumerate(order):
        if pvals[i] <= alpha / (k - j):
            out.append(i)
        else:
            break
    return out


def bonferroni_t(m, alpha=0.05):
    lo, hi = 0.0, 10.0
    for _ in range(60):
        mid = (lo + hi) / 2
        if 1 - ncdf(mid) > alpha / max(m, 1):
            lo = mid
        else:
            hi = mid
    return hi


# ----------------------------------------------------------------------------- book helpers
def before(T, t, maxage=12.0):
    """index of the last snapshot strictly before t, or None if none / older than maxage"""
    i = bisect.bisect_left(T, t) - 1
    if i < 0 or t - T[i] > maxage:
        return None
    return i


def mid_at(T, M, t, maxgap=12.0):
    """mid linearly interpolated at t between the bracketing snapshots; None if gap > maxgap"""
    i = bisect.bisect_left(T, t)
    if i <= 0 or i >= len(T):
        return None
    t0, t1 = T[i - 1], T[i]
    if t1 - t0 > maxgap:
        return None
    w = (t - t0) / (t1 - t0) if t1 > t0 else 0.0
    return M[i - 1] * (1 - w) + M[i] * w


class Ctx(object):
    def __init__(self, ds, ref, horizons, maxage=12.0, maxgap=12.0):
        self.ds = ds
        self.ref = ref
        self.H = horizons
        self.maxage = maxage
        self.maxgap = maxgap
        self.cum = {}
        for s, bk in ds.books.items():
            M = bk.M
            r = [0.0] + [math.log(b / a) for a, b in zip(M, M[1:])]
            c1, c2 = [0.0], [0.0]
            for x in r:
                c1.append(c1[-1] + x)
                c2.append(c2[-1] + x * x)
            self.cum[s] = (c1, c2)
        self.flow = {}
        for s, xs in ds.trades.items():
            ts, sg, ab = [], [0.0], [0.0]
            for t, p, q, side, _ in xs:
                v = p * q
                ts.append(t)
                sg.append(sg[-1] + (v if side == "buy" else -v))
                ab.append(ab[-1] + v)
            self.flow[s] = (ts, sg, ab)

    def vol(self, s, i, w):
        T = self.ds.books[s].T
        j = bisect.bisect_left(T, T[i] - w + 1e-9)
        c1, c2 = self.cum[s]
        n = i - j
        if n < 3:
            return None
        s1 = c1[i + 1] - c1[j + 1]
        s2 = c2[i + 1] - c2[j + 1]
        return math.sqrt(max(s2 / n - (s1 / n) ** 2, 0.0)) * 1e4

    def ret(self, s, t, w):
        bk = self.ds.books.get(s)
        if bk is None:
            return None
        i = before(bk.T, t, self.maxage)
        j = before(bk.T, t - w, self.maxage)
        if i is None or j is None:
            return None
        return (bk.M[i] / bk.M[j] - 1) * 1e4

    def feats(self, s, t, mdir):
        bk = self.ds.books[s]
        i = before(bk.T, t, self.maxage)
        if i is None:
            return None
        b, a, bs, as_ = bk.B[i], bk.A[i], bk.BQ[i], bk.AQ[i]
        m = (a + b) / 2
        f = {"spread": (a - b) / m * 1e4,
             "imb_m": mdir * ((bs - as_) / (bs + as_) if bs + as_ > 0 else 0.0),
             "vol60": self.vol(s, i, 60), "vol300": self.vol(s, i, 300)}
        ts, sg, ab = self.flow.get(s, ([], [0.0], [0.0]))
        k1 = bisect.bisect_left(ts, t)
        k0 = bisect.bisect_left(ts, t - 60)
        tot = ab[k1] - ab[k0]
        f["flow_m"] = mdir * ((sg[k1] - sg[k0]) / tot) if tot > 0 else 0.0
        mk, ix, fr = bk.MK[i], bk.IX[i], bk.FR[i]
        f["basis_m"] = mdir * (mk / ix - 1) * 1e4 if mk and ix else None
        f["fund_m"] = float(mdir * ((fr > 0) - (fr < 0))) if fr is not None else None
        br = self.ret(self.ref, t, 30) if self.ref else None
        f["btc_m"] = mdir * br if br is not None else None
        orr = self.ret(s, t, 30)
        f["own_m"] = mdir * orr if orr is not None else None
        f["hour"] = int((t % 86400) // 3600)
        f["mid0"] = m
        f["age"] = t - bk.T[i]
        return f

    def outcome(self, s, t, px, mdir):
        bk = self.ds.books[s]
        o = {}
        for h in self.H:
            m = mid_at(bk.T, bk.M, t + h, self.maxgap)
            o[h] = None if m is None else mdir * (m - px) / px * 1e4
        return o


# ----------------------------------------------------------------------------- events
def touch_events(ctx):
    """One event per taker order with the touch maker's fill at the sweep's best price."""
    H0 = ctx.H[0]
    ev = []
    for s, xs in ctx.ds.trades.items():
        if s not in ctx.ds.books:
            continue
        od = collections.OrderedDict()
        for t, px, q, side, key in xs:
            od.setdefault(key, []).append((t, px, q, side))
        for key, fl in od.items():
            side = fl[0][3]
            t = min(x[0] for x in fl)
            mdir = -1 if side == "buy" else 1    # taker buy -> maker sold
            best = min(x[1] for x in fl) if side == "buy" else max(x[1] for x in fl)
            notional = sum(x[1] * x[2] for x in fl)
            f = ctx.feats(s, t, mdir)
            if f is None:
                continue
            out = ctx.outcome(s, t, best, mdir)
            if out[H0] is None:
                continue
            f["size_usd"] = notional
            e = {"s": s, "t": t, "mdir": mdir, "px": best, "f": f, "nfill": len(fl),
                 "hs": mdir * (f["mid0"] - best) / f["mid0"] * 1e4}
            for h in ctx.H:
                e["g%d" % h] = out[h]
            ev.append(e)
    ev.sort(key=lambda e: (e["t"], e["s"]))
    return ev


def fill_level_diag(ctx):
    """edge.py-style per FILL (every sweep level at its own price), for the weighting diagnostic."""
    H0 = ctx.H[0]
    rows = []
    for s, xs in ctx.ds.trades.items():
        bk = ctx.ds.books.get(s)
        if bk is None:
            continue
        od = collections.OrderedDict()
        for t, px, q, side, key in xs:
            od.setdefault(key, []).append((t, px, q, side))
        for key, fl in od.items():
            side = fl[0][3]
            mdir = -1 if side == "buy" else 1
            best = min(x[1] for x in fl) if side == "buy" else max(x[1] for x in fl)
            t = min(x[0] for x in fl)
            if before(bk.T, t, ctx.maxage) is None:
                continue
            m = mid_at(bk.T, bk.M, t + H0, ctx.maxgap)
            if m is None:
                continue
            for _, px, q, _ in fl:
                rows.append((mdir * (m - px) / px * 1e4, px * q, px == best))
    return rows


def through_fills(ctx, lat=0.3, maxgap=12.0):
    """Conservative quote model; also returns the optimistic 'quote touch' variant."""
    fills = {"through": [], "touch": []}
    for s, xs in ctx.ds.trades.items():
        bk = ctx.ds.books.get(s)
        if bk is None:
            continue
        T, M = bk.T, bk.M
        tt = [x[0] for x in xs]
        for k in range(len(T) - 1):
            if T[k + 1] - T[k] > maxgap:
                continue
            w0, w1 = T[k] + lat, T[k + 1] + lat
            a0, a1 = bisect.bisect_right(tt, w0), bisect.bisect_right(tt, w1)
            if a0 == a1:
                continue
            b, a = bk.B[k], bk.A[k]
            for mode in ("through", "touch"):
                for mdir, q in ((1, b), (-1, a)):
                    hit = None
                    for t, px, qq, side, _ in xs[a0:a1]:
                        if mdir == 1 and side == "sell" and (px < q if mode == "through" else px <= q):
                            hit = t
                            break
                        if mdir == -1 and side == "buy" and (px > q if mode == "through" else px >= q):
                            hit = t
                            break
                    if hit is None:
                        continue
                    e = {"s": s, "t": hit, "mdir": mdir, "q": q, "dec_t": T[k],
                         "spread": (a - b) / ((a + b) / 2) * 1e4}
                    for h in ctx.H:
                        m = mid_at(T, M, hit + h, ctx.maxgap)
                        e["g%d" % h] = None if m is None else mdir * (m - q) / q * 1e4
                    if e["g%d" % ctx.H[0]] is None:
                        continue
                    fills[mode].append(e)
    for v in fills.values():
        v.sort(key=lambda e: (e["t"], e["s"]))
    return fills


# ----------------------------------------------------------------------------- rules
def qcuts(vals, k):
    v = sorted(x for x in vals if x is not None)
    if not v:
        return []
    return [v[int(len(v) * j / k)] for j in range(1, k)]


def make_binner(train, feat, k):
    if feat == "fund_m":
        return (lambda x: None if x is None else int(x) + 1), ["-1", "0", "+1"]
    c = qcuts([e["f"].get(feat) for e in train], k)
    if not c:
        return (lambda x: None), []
    labels = (["<=%.3g" % c[0]] + ["%.3g..%.3g" % (c[j], c[j + 1]) for j in range(len(c) - 1)]
              + [">%.3g" % c[-1]])
    return (lambda x: None if x is None else sum(x > y for y in c)), labels


def rule_search(tr, te, key, fee, min_n=150, n_carry=20, block=300):
    B5 = dict((f, make_binner(tr, f, 5)) for f in FEATS)
    B3 = dict((f, make_binner(tr, f, 3)) for f in FEATS)
    groups = collections.defaultdict(lambda: ([], []))   # rule name -> (train events, test events)
    names = []

    def add(name, e, which):
        g = groups[name]
        g[which].append(e)

    syms = sorted(set(e["s"] for e in tr + te))
    # enumerate rule names in a fixed order (same families as the study)
    for f in FEATS:
        for b in range(len(B5[f][1])):
            names.append(("q5", f, b))
    for f, g in itertools.combinations(FEATS, 2):
        for b in range(len(B3[f][1])):
            for c in range(len(B3[g][1])):
                names.append(("t3", f, b, g, c))
    for s in syms:
        names.append(("sym", s))
        for f in FEATS:
            for b in range(len(B3[f][1])):
                names.append(("symt3", s, f, b))
    for which, es in ((0, tr), (1, te)):
        for e in es:
            b5 = dict((f, B5[f][0](e["f"].get(f))) for f in FEATS)
            b3 = dict((f, B3[f][0](e["f"].get(f))) for f in FEATS)
            for f in FEATS:
                if b5[f] is not None:
                    add(("q5", f, b5[f]), e, which)
            for f, g in itertools.combinations(FEATS, 2):
                if b3[f] is not None and b3[g] is not None:
                    add(("t3", f, b3[f], g, b3[g]), e, which)
            add(("sym", e["s"]), e, which)
            for f in FEATS:
                if b3[f] is not None:
                    add(("symt3", e["s"], f, b3[f]), e, which)

    def label(n):
        if n[0] == "q5":
            return "ALL %s q5=%s" % (n[1], B5[n[1]][1][n[2]])
        if n[0] == "t3":
            return "ALL %s t3=%s & %s t3=%s" % (n[1], B3[n[1]][1][n[2]], n[3], B3[n[3]][1][n[4]])
        if n[0] == "sym":
            return "%s all" % n[1]
        return "%s %s t3=%s" % (n[1], n[2], B3[n[2]][1][n[3]])

    res = []
    for n in names:
        a = groups[n][0] if n in groups else []
        if len(a) < min_n:
            continue
        st = stats(a, key, fee, block)
        res.append({"name": label(n), "key": n, "tr": st})
    sig = [r for r in res if r["tr"][1] > 0 and r["tr"][3] > 2.0]
    bt = bonferroni_t(len(res))
    sig_bonf = [r for r in res if r["tr"][3] > bt]
    carried = sorted(sig, key=lambda r: -r["tr"][3])
    fallback = False
    if len(carried) < n_carry:
        fallback = True
        carried = sorted([r for r in res if r["tr"][1] > 0], key=lambda r: -r["tr"][3])[:n_carry]
    hz = [k for k in ("g60", "g300") if k != key]
    for r in carried:
        b = groups[r["key"]][1] if r["key"] in groups else []
        r["te"] = stats(b, key, fee, block)
        r["te_alt"] = stats(b, hz[0], fee, block) if hz else None
        r["te_events"] = b
        t2 = r["te"][3]
        r["p"] = 1 - ncdf(t2) if t2 == t2 else 1.0
    passed = [carried[i] for i in holm([r["p"] for r in carried])]
    top10 = sorted(res, key=lambda r: -r["tr"][3])[:10]
    for r in top10:
        if "te" not in r:
            b = groups[r["key"]][1] if r["key"] in groups else []
            r["te"] = stats(b, key, fee, block)
    return {"n_rules": len(names), "n_eval": len(res), "sig": len(sig), "bonf_t": bt,
            "sig_bonf": len(sig_bonf), "carried": carried, "fallback": fallback,
            "passed": passed, "top10": top10, "B5": B5}


def ols(tr, te, key="g60"):
    mu, sd = {}, {}
    for f in FEATS:
        v = [e["f"][f] for e in tr if e["f"].get(f) is not None]
        mu[f] = sum(v) / len(v) if v else 0.0
        sd[f] = ((sum((x - mu[f]) ** 2 for x in v) / len(v)) ** .5 if v else 0.0) or 1.0

    def X(e):
        x = [1.0]
        for f in FEATS:
            v = e["f"].get(f)
            x.append(0.0 if v is None else max(min(v, mu[f] + 5 * sd[f]), mu[f] - 5 * sd[f]))
        return x
    p = len(FEATS) + 1
    XtX = [[0.0] * p for _ in range(p)]
    Xty = [0.0] * p
    for e in tr:
        x = X(e)
        y = e[key]
        for i in range(p):
            Xty[i] += x[i] * y
            for j in range(p):
                XtX[i][j] += x[i] * x[j]
    A = [row[:] + [Xty[i]] for i, row in enumerate(XtX)]
    for i in range(p):
        piv = max(range(i, p), key=lambda r: abs(A[r][i]))
        A[i], A[piv] = A[piv], A[i]
        if abs(A[i][i]) < 1e-12:
            return None
        for r in range(p):
            if r != i:
                fct = A[r][i] / A[i][i]
                for c in range(i, p + 1):
                    A[r][c] -= fct * A[i][c]
    beta = [A[i][p] / A[i][i] for i in range(p)]
    pred_tr = sorted(sum(a * b for a, b in zip(beta, X(e))) for e in tr)
    for e in tr + te:
        e["pred"] = sum(a * b for a, b in zip(beta, X(e)))
    return {"beta": beta, "sd": sd, "thr": dict((q, pred_tr[int(len(pred_tr) * q)]) for q in (0.9, 0.8, 0.5))}


# ----------------------------------------------------------------------------- gaps
def gap_report(ds):
    rows = {}
    for s in sorted(set(ds.trades) | set(ds.gap_records)):
        ids = ds.ids.get(s, [])
        holes = missing = 0
        for a, b in zip(ids, ids[1:]):
            if b - a > 1:
                holes += 1
                missing += b - a - 1
        gr = ds.gap_records.get(s, [])
        rows[s] = {"n_ids": len(ids), "holes": holes, "missing": missing,
                   "collector_gaps": len([g for g in gr if not g.get("why", "").startswith("legacy")]),
                   "backfilled": sum(g.get("backfilled") or 0 for g in gr),
                   "legacy_flags": ds.legacy_flags.get(s, 0), "dupes": ds.dupes.get(s, 0),
                   "trades": len(ds.trades.get(s, []))}
    return rows


# ----------------------------------------------------------------------------- analysis
def pick_ref(ds, ref):
    if ref:
        return ref if ref in ds.books else None
    for c in ("PF_XBTUSD", "BTCUSDC", "BTCUSDT"):
        if c in ds.books:
            return c
    return None


def analyze(ds, fee=2.0, fees=(2.0, 1.0, 0.0, -1.0, -2.0), horizons=(60, 300), split=0.6,
            block=300, lat=0.3, min_n=150, n_carry=20, ref=None, rules=True):
    H0 = horizons[0]
    key = "g%d" % H0
    ref = pick_ref(ds, ref)
    ctx = Ctx(ds, ref, list(horizons))
    ev = touch_events(ctx)
    R = {"venue": ds.venue, "fee": fee, "fees": list(fees), "horizons": list(horizons), "ref": ref,
         "block": block, "lat": lat, "gaps": gap_report(ds), "n_events": len(ev)}
    if len(ev) < 4:
        R["error"] = "too few events (%d)" % len(ev)
        return R, ev, {"through": [], "touch": []}
    t0, t1 = ev[0]["t"], ev[-1]["t"]
    cut = t0 + split * (t1 - t0)
    tr = [e for e in ev if e["t"] < cut]
    te = [e for e in ev if e["t"] >= cut]
    R.update({"t0": t0, "t1": t1, "cut": cut, "n_train": len(tr), "n_test": len(te),
              "n_trades": sum(len(x) for x in ds.trades.values()),
              "n_symbols": len(set(e["s"] for e in ev)),
              "n_blocks": len(set(int(e["t"] // block) for e in ev)),
              "hours": sorted(set(e["f"]["hour"] for e in ev))})
    hkeys = ["g%d" % h for h in horizons]
    R["touch"] = {}
    for name, es in (("all", ev), ("train", tr), ("test", te)):
        R["touch"][name] = dict((k, {"net": stats(es, k, fee, block), "gross": stats(es, k, 0.0, block)}) for k in hkeys)
    v = [e[key] for e in ev]
    R["naive_se"] = naive_se(v)
    R["cluster_se"] = cluster_se(v, [int(e["t"] // block) for e in ev])
    R["hs"] = sum(e["hs"] for e in ev) / len(ev)
    R["adverse"] = sum(e[key] - e["hs"] for e in ev) / len(ev)
    diag = fill_level_diag(ctx)
    if diag:
        w = sum(r[1] for r in diag)
        R["diag"] = {"n_fills": len(diag), "simple": sum(r[0] for r in diag) / len(diag),
                     "notional_w": sum(r[0] * r[1] for r in diag) / w if w else NAN,
                     "touch_w": _wmean([r for r in diag if r[2]]), "deep_w": _wmean([r for r in diag if not r[2]]),
                     "deep_share": sum(r[1] for r in diag if not r[2]) / w if w else NAN}
    fl = through_fills(ctx, lat=lat)
    R["quote"] = {}
    for mode in ("through", "touch"):
        es = fl[mode]
        R["quote"][mode] = {}
        for name, sub in (("all", es), ("train", [e for e in es if e["dec_t"] < cut]),
                          ("test", [e for e in es if e["dec_t"] >= cut])):
            R["quote"][mode][name] = dict((k, {"net": stats(sub, k, fee, block), "gross": stats(sub, k, 0.0, block)}) for k in hkeys)
    # fee sensitivity
    syms = sorted(set(e["s"] for e in ev))
    by = collections.defaultdict(list)
    for e in ev:
        by[e["s"]].append(e)
    byq = collections.defaultdict(list)
    for e in fl["through"]:
        byq[e["s"]].append(e)
    if rules:
        RS = rule_search(tr, te, key, fee, min_n, n_carry, block)
        R["rules"] = RS
        O = ols(tr, te, key)
        if O:
            R["ols"] = {"beta": O["beta"], "sd": O["sd"], "q": {}}
            for q, thr in O["thr"].items():
                b = [e for e in te if e["pred"] > thr]
                R["ols"]["q"][q] = {"thr": thr, "train": stats([e for e in tr if e["pred"] > thr], key, fee, block),
                                    "test": stats(b, key, fee, block),
                                    "test_alt": stats(b, hkeys[1], fee, block) if len(hkeys) > 1 else None}
    R["fee_table"] = []
    for f in fees:
        row = {"fee": f,
               "touch_train": stats(tr, key, f, block), "touch_test": stats(te, key, f, block),
               "through_all": stats(fl["through"], key, f, block),
               "sym_pos": sum(stats(by[s], key, f, block)[1] > 0 for s in syms),
               "sym_sig": sum((lambda st: st[1] > 2 * st[2])(stats(by[s], key, f, block)) for s in syms),
               "n_sym": len(syms)}
        if rules:
            row["rules_pos"] = sum(stats(r["te_events"], key, f, block)[1] > 0 for r in R["rules"]["carried"])
            row["n_carried"] = len(R["rules"]["carried"])
        R["fee_table"].append(row)
    R["per_symbol"] = []
    for s in syms:
        es = by[s]
        r = {"s": s, "orders": len(es), "trades": len(ds.trades.get(s, [])),
             "gross": stats(es, key, 0.0, block),
             "alt": stats(es, hkeys[1], 0.0, block) if len(hkeys) > 1 else None,
             "spread": sum(e["f"]["spread"] for e in es) / len(es),
             "through": stats(byq.get(s, []), key, 0.0, block)}
        R["per_symbol"].append(r)
    R["per_symbol"].sort(key=lambda r: -r["orders"])
    R["by_hour"] = []
    for h in sorted(set(e["f"]["hour"] for e in ev)):
        R["by_hour"].append((h, stats([e for e in ev if e["f"]["hour"] == h], key, fee, block)))
    return R, ev, fl


def _wmean(rows):
    w = sum(r[1] for r in rows)
    return sum(r[0] * r[1] for r in rows) / w if w else NAN


# ----------------------------------------------------------------------------- report
def fm(x, nd=2, sign=True):
    if x is None or x != x:
        return "—"
    return ("%+.*f" if sign else "%.*f") % (nd, x)


def pm(st, nd=2):
    return "%s ± %s" % (fm(st[1], nd), fm(st[2], nd, False))


def ts(t):
    return time.strftime("%Y-%m-%d %H:%M", time.gmtime(t)) + " UTC"


def gap_table(G):
    L = ["| 合约 | 成交 | 带 id | id 缺口数 | 缺失 id | 采集器缺口记录 | 回补成交（无 id） | 旧格式漏抓标记 | 去重 |",
         "|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for s, g in sorted(G.items(), key=lambda kv: (-(kv[1]["missing"] + kv[1]["legacy_flags"]), kv[0])):
        if g["trades"] == 0 and not g["collector_gaps"]:
            continue
        L.append("| %s | %d | %d | %d | %d | %d | %d | %d | %d |" % (
            s, g["trades"], g["n_ids"], g["holes"], g["missing"], g["collector_gaps"], g["backfilled"],
            g["legacy_flags"], g["dupes"]))
    return L


def report(R, title=None):
    L = []
    P = L.append
    fee = R["fee"]
    k0 = "g%d" % R["horizons"][0]
    k1 = "g%d" % R["horizons"][1] if len(R["horizons"]) > 1 else None
    h0, h1 = R["horizons"][0], (R["horizons"][1] if k1 else None)
    P("# %s" % (title or ("被动成交收益普查报告 — %s" % R["venue"])))
    P("")
    if R.get("error"):
        P("**无法分析：%s**（需要成交前有盘口快照、成交后 %d 秒内仍有快照；60 秒冒烟采集通常不够）" % (R["error"], R["horizons"][0]))
        P("")
        L.extend(gap_table(R["gaps"]))
        return "\n".join(L) + "\n"
    span_h = (R["t1"] - R["t0"]) / 3600
    G = R["gaps"]
    tot_missing = sum(g["missing"] for g in G.values())
    tot_flags = sum(g["legacy_flags"] for g in G.values())
    tot_cg = sum(g["collector_gaps"] for g in G.values())
    tot_ids = sum(g["n_ids"] for g in G.values())
    P("生成时间 %s；数据 %s → %s（%.1f 小时，%d 个 5 分钟块，%d 个合约，%d 笔成交，%d 个 taker 订单）。" % (
        ts(time.time()), ts(R["t0"]), ts(R["t1"]), span_h, R["n_blocks"], R["n_symbols"], R["n_trades"], R["n_events"]))
    P("maker 费 %s bp（正=付费，负=返佣）；主指标 %d 秒，另报 %s 秒；聚类标准误按 %d 秒块；样本外切分点 %s（前 60%% 训练 / 后 40%% 测试）。" % (
        fm(fee, 2, False), h0, h1, R["block"], ts(R["cut"])))
    P("")
    P("## 0. 数据完整性（先看这里）")
    P("")
    warn = []
    if span_h < 72:
        warn.append("样本只有 %.1f 小时（< 72 小时）：只覆盖 %d 个 UTC 小时，日内与周内时段效应、不同波动状态都没有覆盖；结论只能作为筛查。" % (span_h, len(R["hours"])))
    if len(R["hours"]) < 24:
        warn.append("未覆盖的 UTC 小时：%s。" % ", ".join("%02d" % h for h in range(24) if h not in R["hours"]))
    if tot_missing:
        tot_bf = sum(g["backfilled"] for g in G.values())
        warn.append("成交 id 不连续：共缺 %d 个 id（%d 个合约有缺口）。%s" % (
            tot_missing, sum(1 for g in G.values() if g["missing"]),
            ("采集器已从其他接口回补 %d 笔（无 id，已计入统计），回补数与缺失数相等时可视为已补齐。" % tot_bf) if tot_bf
            else "缺口内的成交没有进入统计。"))
    if tot_flags:
        warn.append("旧格式数据没有成交 id，无法做 id 连续性检查；旧采集器标记了 %d 次“一次请求 100 笔全是新成交”（说明漏抓）。" % tot_flags)
    if tot_ids == 0 and not tot_flags:
        warn.append("数据里没有交易所成交 id，无法检测漏抓。")
    for w in warn:
        P("- **%s**" % w)
    if not warn:
        P("- 未发现缺口；样本长度 ≥ 72 小时且覆盖全部 24 个 UTC 小时。")
    P("")
    L.extend(gap_table(G))
    P("")
    T = R["touch"]
    Q = R["quote"]
    P("## 1. 结论摘要（自动生成，只陈述数字）")
    P("")
    te = T["test"][k0]["net"]
    P("- 触价口径（每个 taker 订单，假设排在队首）：训练段 %s bp，样本外 %s bp（%d 秒，扣 %s bp）；扣费前样本外 %s bp。" % (
        pm(T["train"][k0]["net"]), pm(te), h0, fm(fee, 2, False), pm(T["test"][k0]["gross"])))
    th = Q["through"]["all"][k0]
    P("- 保守穿价口径（全样本）：扣费后 %s bp，扣费前 %s bp，共 %d 次成交。" % (pm(th["net"]), pm(th["gross"]), th["net"][0]))
    g = T["all"][k0]["gross"]
    P("- 打平所需 maker 费（= 扣费前均值）：触价 %s bp，穿价 %s bp；为负表示需要返佣才能打平。" % (fm(g[1]), fm(th["gross"][1])))
    if "rules" in R:
        RS = R["rules"]
        P("- 规则搜索：%d 条规则在训练段有 ≥ 样本量门槛的事件，其中训练段显著为正（均值 > 0 且 t > 2）%d 条、Bonferroni 后 %d 条；带到样本外 %d 条，通过 Holm %d 条。" % (
            RS["n_eval"], RS["sig"], RS["sig_bonf"], len(RS["carried"]), len(RS["passed"])))
    if "ols" in R and 0.9 in R["ols"]["q"]:
        q = R["ols"]["q"][0.9]
        P("- OLS 预测前 10%%：样本外 %s bp（n=%d）。" % (pm(q["test"]), q["test"][0]))
    if te[1] == te[1] and te[1] + 2 * te[2] < 0:
        P("- 判断：在 %s bp maker 费下，样本外平均被动成交显著为负（均值 + 2 标准误 < 0）。" % fm(fee, 2, False))
    elif te[1] == te[1] and te[1] - 2 * te[2] > 0:
        P("- 判断：样本外平均被动成交显著为正——这只是“值得进一步研究”的信号，不是可交易证据（队列位置、自身延迟、库存与对冲成本都未建模）。")
    else:
        P("- 判断：样本外均值与 0 无显著差异。")
    P("")
    P("## 2. 基线（全部合约合并）")
    P("")
    P("| 口径 | 段 | n | 扣费后 %ds | 扣费前 %ds | 扣费后 %ss |" % (h0, h0, h1))
    P("|---|---|---:|---:|---:|---:|")
    for nm, blk in (("触价（taker 订单）", T), ("保守穿价（报价模型）", Q["through"]), ("报价模型·触价", Q["touch"])):
        for seg in ("train", "test", "all"):
            x = blk[seg]
            P("| %s | %s | %d | %s | %s | %s |" % (nm, {"train": "训练", "test": "样本外", "all": "全样本"}[seg], x[k0]["net"][0],
                                              pm(x[k0]["net"]), pm(x[k0]["gross"]), pm(x[k1]["net"]) if k1 else "—"))
    P("")
    P("- 触价口径：平均捕获半价差（相对成交前中间价）%s bp，%d 秒内逆向移动 %s bp。" % (fm(R["hs"]), h0, fm(R["adverse"])))
    P("- 标准误：按独立样本算 %.3f，按 5 分钟块聚类 %.3f（比值 %.1f×）。独立样本假设会把显著性夸大。" % (
        R["naive_se"], R["cluster_se"], R["cluster_se"] / R["naive_se"] if R["naive_se"] else NAN))
    if R.get("diag"):
        d = R["diag"]
        P("- 加权口径诊断（逐笔成交、扣费前 %d 秒）：等权 %s bp；名义加权 %s bp；其中队首档名义加权 %s bp、扫单深层档 %s bp（深层占名义 %.0f%%）。名义加权被深层成交推高，队首 maker 拿不到这些成交，所以报告以每个 taker 订单等权为准。" % (
            h0, fm(d["simple"]), fm(d["notional_w"]), fm(d["touch_w"]), fm(d["deep_w"]), 100 * d["deep_share"]))
    P("")
    P("## 3. 费率敏感性")
    P("")
    P("| maker 费 bp | 触价·训练 | 触价·样本外 | 穿价·全样本 | 合约均值 > 0 | 合约均值 > 2se | 带到样本外的规则 > 0 |")
    P("|---:|---:|---:|---:|---:|---:|---:|")
    for r in R["fee_table"]:
        P("| %s | %s | %s | %s | %d / %d | %d / %d | %s |" % (fm(r["fee"], 1), pm(r["touch_train"]), pm(r["touch_test"]), pm(r["through_all"]),
                                                     r["sym_pos"], r["n_sym"], r["sym_sig"], r["n_sym"],
                                                     "%d / %d" % (r["rules_pos"], r["n_carried"]) if "rules_pos" in r else "—"))
    P("")
    if "rules" in R:
        RS = R["rules"]
        P("## 4. 规则搜索与样本外检验")
        P("")
        P("规则族：单特征五分位、两特征三分位组合、单合约、单合约×单特征三分位（分位点只用训练段）。共枚举 %d 条，训练段事件 ≥ 门槛的 %d 条。训练段单侧 t > 2 的正规则 %d 条（纯随机预期约 %.0f 条），Bonferroni（t > %.2f）%d 条。" % (
            RS["n_rules"], RS["n_eval"], RS["sig"], 0.023 * RS["n_eval"], RS["bonf_t"], RS["sig_bonf"]))
        if RS["fallback"]:
            P("训练段显著规则不足 %d 条，改为把训练 t 最高的 %d 条正均值规则带到样本外。" % (20, len(RS["carried"])))
        P("")
        P("| 规则 | 训练 n | 训练均值 | 训练 t | 样本外 n | 样本外均值 ± se | 样本外 t | 样本外 %ss | 单侧 p |" % h1)
        P("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
        for r in RS["carried"]:
            P("| %s | %d | %s | %s | %d | %s | %s | %s | %.3f |" % (r["name"], r["tr"][0], fm(r["tr"][1]), fm(r["tr"][3], 1), r["te"][0],
                                                            pm(r["te"]), fm(r["te"][3], 1), pm(r["te_alt"]) if r.get("te_alt") else "—", r["p"]))
        P("")
        P("通过 Holm（单侧 5%%，在 %d 条带出规则上）：%d 条。%s" % (len(RS["carried"]), len(RS["passed"]),
                                                       "".join("\n- PASS %s：%s" % (r["name"], pm(r["te"])) for r in RS["passed"])))
        P("")
    if "ols" in R:
        P("## 5. 合并 OLS（训练段拟合 9 个特征，样本外排序）")
        P("")
        P("每 1 标准差系数：" + "，".join("%s %s" % (f, fm(R["ols"]["beta"][i + 1] * R["ols"]["sd"][f])) for i, f in enumerate(FEATS)))
        P("")
        P("| 阈值 | 训练 n / 均值 | 样本外 n | 样本外 %ds | 样本外 %ss |" % (h0, h1))
        P("|---|---:|---:|---:|---:|")
        for q in sorted(R["ols"]["q"], reverse=True):
            x = R["ols"]["q"][q]
            P("| 预测 > 训练 p%d（%s bp 扣费前） | %d / %s | %d | %s | %s |" % (q * 100, fm(x["thr"]), x["train"][0], fm(x["train"][1]),
                                                                x["test"][0], pm(x["test"]), pm(x["test_alt"]) if x["test_alt"] else "—"))
        P("")
    P("## 6. 每合约（扣费前 = 打平所需 maker 费）")
    P("")
    P("| 合约 | taker 订单 | 成交 | 平均价差 bp | 触价扣费前 %ds | 触价扣费前 %ss | 穿价次数 | 穿价扣费前 %ds | id 缺失 |" % (h0, h1, h0))
    P("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for r in R["per_symbol"]:
        g = R["gaps"].get(r["s"], {})
        miss = g.get("missing", 0) if g.get("n_ids") else ("标记 %d" % g.get("legacy_flags", 0) if g.get("legacy_flags") else "—")
        P("| %s | %d | %d | %.2f | %s | %s | %d | %s | %s |" % (r["s"], r["orders"], r["trades"], r["spread"], pm(r["gross"]),
                                                          pm(r["alt"]) if r["alt"] else "—", r["through"][0], pm(r["through"]), miss))
    P("")
    P("## 7. 按 UTC 小时（扣费后 %d 秒，描述性，不能做样本外检验）" % h0)
    P("")
    P("| 小时 | n | 均值 ± se |")
    P("|---:|---:|---:|")
    for h, st in R["by_hour"]:
        P("| %02d | %d | %s |" % (h, st[0], pm(st)))
    P("")
    P("## 8. 口径与局限")
    P("")
    P("- 这是基于公开成交与 %s 秒级盘口快照的筛查，不是回测：没有自己的队列位置、下单/撤单延迟、库存上限、对冲或平仓成本、资金费。" % "约 5")
    P("- 触价口径假设排在队首，是乐观上界；保守穿价口径要求对手价穿过我们的价格，偏悲观，但没有考虑报价被提前打掉之后的再报价。")
    P("- 结论适用范围只限样本覆盖的时段与合约；负值可以排除“平均挂单”，正值只能列为候选。")
    return "\n".join(L) + "\n"


def summary_json(R):
    """Compact numbers for machine comparison (tests / reruns)."""
    k0 = "g%d" % R["horizons"][0]
    out = {"n_events": R["n_events"]}
    if R.get("error"):
        return out
    for nm in ("train", "test", "all"):
        out["touch_%s_net" % nm] = R["touch"][nm][k0]["net"][:3]
        out["touch_%s_gross" % nm] = R["touch"][nm][k0]["gross"][:3]
        out["through_%s_net" % nm] = R["quote"]["through"][nm][k0]["net"][:3]
        out["through_%s_gross" % nm] = R["quote"]["through"][nm][k0]["gross"][:3]
    out.update({"n_train": R["n_train"], "n_test": R["n_test"], "cut": R["cut"], "t0": R["t0"], "t1": R["t1"],
                "naive_se": R["naive_se"], "cluster_se": R["cluster_se"], "n_trades": R["n_trades"]})
    if "rules" in R:
        RS = R["rules"]
        out["rules"] = {"n_rules": RS["n_rules"], "n_eval": RS["n_eval"], "sig": RS["sig"], "sig_bonf": RS["sig_bonf"],
                        "carried": len(RS["carried"]), "passed": len(RS["passed"])}
    if "ols" in R and 0.9 in R["ols"]["q"]:
        out["ols_p90_test"] = R["ols"]["q"][0.9]["test"][:3]
    if R.get("diag"):
        out["diag"] = R["diag"]
    out["missing_ids"] = sum(g["missing"] for g in R["gaps"].values())
    out["legacy_flags"] = sum(g["legacy_flags"] for g in R["gaps"].values())
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = ap.add_mutually_exclusive_group(required=True)
    src.add_argument("--data", help="collect.py output directory (<out>/<venue>)")
    src.add_argument("--legacy-kraken", help="old kraken-census data/ directory (read-only)")
    ap.add_argument("--out", default="report.md")
    ap.add_argument("--json", help="also write summary numbers as JSON here")
    ap.add_argument("--fee-bp", type=float, default=2.0, help="maker fee in bp (negative = rebate)")
    ap.add_argument("--fees", default="2,1,0,-0.5,-1,-2", help="fee sensitivity grid (bp)")
    ap.add_argument("--horizons", default="60,300", help="primary,secondary horizon in seconds")
    ap.add_argument("--split", type=float, default=0.6)
    ap.add_argument("--block", type=int, default=300, help="cluster block length in seconds")
    ap.add_argument("--lat", type=float, default=0.3, help="quote latency for the trade-through model (s)")
    ap.add_argument("--min-n", type=int, default=150, help="min train events for a rule")
    ap.add_argument("--until", type=float, default=None, help="ignore records received after this epoch")
    ap.add_argument("--symbols", default=None, help="comma list to restrict trade symbols")
    ap.add_argument("--ref", default=None, help="reference symbol for the btc_m feature")
    ap.add_argument("--no-rules", action="store_true")
    ap.add_argument("--title", default=None)
    a = ap.parse_args(argv)
    syms = set(a.symbols.split(",")) if a.symbols else None
    hz = tuple(int(x) for x in a.horizons.split(","))
    t = time.time()
    if a.legacy_kraken:
        ds = dsmod.load_legacy_kraken(a.legacy_kraken, a.until, syms)
    else:
        ds = dsmod.load_unified(a.data, a.until, syms | {a.ref} if (syms and a.ref) else syms)
    print("loaded %d book symbols, %d trade symbols in %.1fs" % (len(ds.books), len(ds.trades), time.time() - t), file=sys.stderr)
    R, ev, fl = analyze(ds, fee=a.fee_bp, fees=tuple(float(x) for x in a.fees.split(",")), horizons=hz,
                        split=a.split, block=a.block, lat=a.lat, min_n=a.min_n, ref=a.ref, rules=not a.no_rules)
    with open(a.out, "w") as f:
        f.write(report(R, a.title))
    if a.json:
        with open(a.json, "w") as f:
            json.dump(summary_json(R), f, indent=1, default=lambda o: None)
    print("wrote %s (%d events) in %.1fs" % (a.out, R["n_events"], time.time() - t), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
