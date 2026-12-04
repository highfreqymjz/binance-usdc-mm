"""(5) Post touch on a closed model (exact, no sampling).

One price level. Events, independent Poisson: a trade of one lot against the
order's side (rate lt), each lot ahead leaves without a trade (rate kappa per
lot), the order's own touch changes (rate lc), a new lot arrives at the level
(rate alpha; behind an order already in the book, ahead of one not yet in).
The model's order M is in the book from the cut with n0 lots ahead. The real
order R enters at s_P (a discrete law, independent) behind what the level then
holds. The law read at v: (lots filled, running or ended); the order ends at
its own touch's change or when its Q lots are filled. An own-touch change
before R enters ends R too (any other convention only moves mass that the
bound already counts).

Joint state of the coupled pair on one event stream: (m_ahead, m_filled,
m_ended, r_ahead, r_filled, r_ended); before s_P, r_ahead is the level R would
join (m's lots ahead plus the arrivals since the cut, less what left).
"""
import itertools, sys
import numpy as np

def run(n0, Q, lt, kappa, lc, alpha, sP, v, cap=None):
    cap = cap if cap is not None else n0 + 12          # arrivals truncated; mass past it reported
    # state before entry: (a, f, e, extra) a = M's lots ahead, f = M's fills, e = M ended, extra = arrivals standing ahead of R only
    # state after entry: (a, f, e, b, g, h) b = R's lots ahead, g = R's fills, h = R ended
    # M and R are the same order in two worlds on one stream of events: the
    # lots ahead of M (a) are ahead of R too; the arrivals since the cut (x)
    # stand ahead of R alone. `c` = the own touch has changed (ends both).
    def trade(ahead, filled):
        if ahead > 0: return ahead - 1, filled
        return ahead, min(filled + 1, Q)
    def step_before(state):
        a, f, c, x = state
        if c: return []
        out = []
        # a trade of one lot: the oldest lot at the level, in each world
        na, nf = trade(a, f)
        nx = x - 1 if (a == 0 and x > 0) else x          # without M, it serves the arrivals
        out.append((lt, (na, nf, c, nx)))
        if a > 0: out.append((kappa * a, (a - 1, f, c, x)))
        if x > 0: out.append((kappa * x, (a, f, c, x - 1)))
        out.append((lc, (a, f, True, x)))
        if x < cap: out.append((alpha, (a, f, c, x + 1)))
        return out
    def step_after(state):
        a, f, c, b, g = state                              # b = R's lots ahead = a + arrivals still standing
        if c: return []
        out = []
        na, nf = trade(a, f)
        nb, ng = trade(b, g)
        out.append((lt, (na, nf, c, nb, ng)))
        if a > 0: out.append((kappa * a, (a - 1, f, c, b - 1, g)))
        if b > a: out.append((kappa * (b - a), (a, f, c, b - 1, g)))
        out.append((lc, (a, f, True, b, g)))
        return out
    def evolve(dist, step, t):
        # uniformization
        if t <= 0: return dist
        rate = lt + kappa * (2 * cap + n0 + Q) + lc + alpha + 1e-9
        k_max = int(rate * t + 12 * np.sqrt(rate * t + 1) + 30)
        term = dict(dist); total = {}; w = np.exp(-rate * t)
        for k in range(k_max + 1):
            for s, p in term.items(): total[s] = total.get(s, 0.0) + w * p
            nxt = {}
            for s, p in term.items():
                moved = 0.0
                for r, s2 in step(s):
                    nxt[s2] = nxt.get(s2, 0.0) + p * r / rate; moved += r
                nxt[s] = nxt.get(s, 0.0) + p * (1 - moved / rate)
            term = nxt; w *= rate * t / (k + 1)
        return total
    law_m, law_r, touched_new, touched_old = {}, {}, 0.0, 0.0
    for s, ps in sP:
        t1 = min(s, v)
        before = evolve({(n0, 0, False, 0): 1.0}, step_before, t1)
        ended = lambda filled, changed: changed or filled == Q
        if v <= s:
            # R is not in the book yet: running with nothing filled, unless the touch changed.
            for (a, f, c, x), p in before.items():
                law_m[(f, ended(f, c))] = law_m.get((f, ended(f, c)), 0.0) + ps * p
                law_r[(0, c)] = law_r.get((0, c), 0.0) + ps * p
        else:
            entered = {}
            for (a, f, c, x), p in before.items():
                key = (a, f, c, a + x, 0)
                entered[key] = entered.get(key, 0.0) + p
            for (a, f, c, b, g), p in evolve(entered, step_after, v - s).items():
                law_m[(f, ended(f, c))] = law_m.get((f, ended(f, c)), 0.0) + ps * p
                law_r[(g, ended(g, c))] = law_r.get((g, ended(g, c)), 0.0) + ps * p
        # the bounds: P(an event of the kind by min(s_P, v)), the first-event law of the level from the cut
        # new: the own touch changes, or a trade reaches M (all n0 ahead gone and one more trade)
        reach = sum(p for (a, f, c, x), p in before.items() if c or f > 0)
        touched_new += ps * reach
        touched_old += ps * (1 - np.exp(-(lt + lc + kappa * n0) * t1))   # any trade, change, or removal ahead (rate at the cut)
    keys = set(law_m) | set(law_r)
    tv = 0.5 * sum(abs(law_m.get(k, 0.0) - law_r.get(k, 0.0)) for k in keys)
    return tv, touched_new, touched_old

if __name__ == "__main__":
    sP = [(0.004, 0.3), (0.012, 0.4), (0.030, 0.25), (0.120, 0.05)]
    print("columns: v, total variation of the two laws read at v, new bound (own touch change or a trade reaching the order before min(s_P, v)), old bound (any trade, change or removal ahead)")
    for name, (n0, Q, lt, kappa, lc, alpha) in {
        "deep queue, no arrivals": (40, 3, 30.0, 0.4, 2.0, 0.0),
        "short queue, no arrivals": (2, 3, 30.0, 0.4, 2.0, 0.0),
        "front of the queue, no arrivals": (0, 3, 30.0, 0.4, 2.0, 0.0),
        "short queue, arrivals 20/s": (2, 3, 30.0, 0.4, 2.0, 20.0),
        "front of the queue, arrivals 20/s": (0, 3, 30.0, 0.4, 2.0, 20.0),
        "deep queue, arrivals 20/s": (40, 3, 30.0, 0.4, 2.0, 20.0),
        "deep queue, no touch change, no arrivals": (40, 3, 30.0, 0.4, 0.0, 0.0),
        "deep queue, no touch change, arrivals 20/s": (40, 3, 30.0, 0.4, 0.0, 20.0),
        "short queue, no touch change, no arrivals": (2, 3, 30.0, 0.4, 0.0, 0.0),
        "short queue, no touch change, arrivals 20/s": (2, 3, 30.0, 0.4, 0.0, 20.0),
    }.items():
        print(name, f"(n0 {n0}, Q {Q}, trades {lt}/s, removal {kappa}/lot/s, own-touch change {lc}/s, arrivals {alpha}/s)")
        for v in (0.003, 0.01, 0.05, 0.5, 5.0):
            tv, new, old = run(n0, Q, lt, kappa, lc, alpha, sP, v)
            flag = "" if tv <= new + 1e-9 else "  <-- past the new bound"
            arrivals = alpha * sum(p * min(t, v) for t, p in sP)
            print(f"  v {v:6.3f}  tv {tv:.4e}  new {new:.4e}  old {old:.4e}  expected arrivals before entry {arrivals:.3e}{flag}")
