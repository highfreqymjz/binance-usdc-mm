#!/usr/bin/env python3
"""Structural residual of a release on a hold-out replay (FINAL_SYSTEM_DESIGN 7.2-7.4).

Reads the event lines of `exchange-connectors sim-replay --events` and, for one
run (strategy, queue), the release's decisions in order. Between two
consecutive decisions with no own command or report in between, the model's
one-step consistency is V(s_k) = E[dW_k + V(s_k+1)]; with no own order dW = 0,
so the residual is r_k = V(s_k+1) - V(s_k). Its rate per second, summed over
accounting blocks of the receive clock, is resampled by the circular block
bootstrap; the bound is the horizon times the upper quantile of |rate|.

It covers only the states the run visited without own orders (waiting). It
does not test the fill, queue or adverse-selection laws of a resting order:
when the run never posted, the posting values have no residual and the
term must stay unknown (`declarable` false).
"""
import argparse, hashlib, json, random, sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--events", required=True)
    ap.add_argument("--strategy", default="release_with_recovery")
    ap.add_argument("--queue", default="Front")
    ap.add_argument("--horizon-seconds", type=float, required=True)
    ap.add_argument("--block-seconds", type=float, default=60.0)
    ap.add_argument("--gap-seconds", type=float, default=1.0)
    ap.add_argument("--resamples", type=int, default=2000)
    ap.add_argument("--block-lengths", default="1,5,10,20")
    ap.add_argument("--quantile", type=float, default=0.975)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--output", required=True)
    a = ap.parse_args()
    h = hashlib.sha256()
    last = None  # (t, value)
    own = 0
    blocks = {}
    pairs = dropped_own = dropped_gap = 0
    with open(a.events, "rb") as f:
        for raw in f:
            h.update(raw)
            parts = raw.decode().rstrip("\n").split("\t")
            if len(parts) != 3 or parts[0] != a.strategy or parts[1] != a.queue:
                continue
            words = parts[2].split(" ")
            t = int(words[0]) * 1e-9
            if words[1] != "decide":
                own += 1
                last = None
                continue
            v = float(words[-1])
            if last is not None:
                dt = t - last[0]
                if dt <= 0 or dt > a.gap_seconds:
                    dropped_gap += 1
                else:
                    b = int(t // a.block_seconds)
                    s = blocks.setdefault(b, [0.0, 0.0, 0])
                    s[0] += v - last[1]
                    s[1] += dt
                    s[2] += 1
                    pairs += 1
            elif own:
                dropped_own += 1
            last = (t, v)
    keys = sorted(blocks)
    rate = [blocks[k][0] / blocks[k][1] for k in keys if blocks[k][1] > 0]
    weight = [blocks[k][1] for k in keys if blocks[k][1] > 0]
    out = {"term": "structural", "events_sha256": h.hexdigest(), "strategy": a.strategy,
           "queue": a.queue, "pairs": pairs, "blocks": len(rate), "own_events": own,
           "dropped_after_own": dropped_own, "dropped_gap": dropped_gap,
           "horizon_seconds": a.horizon_seconds, "command": sys.argv}
    if len(rate) >= 4:
        n = len(rate)
        mean = sum(r * w for r, w in zip(rate, weight)) / sum(weight)
        rng = random.Random(a.seed)
        widest = 0.0
        by = {}
        for length in [int(x) for x in a.block_lengths.split(",")]:
            if n < 2 * length:
                continue
            means = []
            for _ in range(a.resamples):
                num = den = 0.0
                taken = 0
                while taken < n:
                    s0 = rng.randrange(n)
                    for k in range(min(length, n - taken)):
                        i = (s0 + k) % n
                        num += rate[i] * weight[i]
                        den += weight[i]
                    taken += min(length, n - taken)
                means.append(abs(num / den))
            means.sort()
            q = means[int(round((len(means) - 1) * a.quantile))]
            by[length] = q
            widest = max(widest, q)
        out.update({"mean_residual_per_second": mean, "upper_abs_rate_by_block_length": by,
                    "wait_path_bound_money": a.horizon_seconds * widest})
    # Never declared from waiting states alone (see the module docstring).
    out["declarable"] = False
    out["missing"] = ("the run placed no own order: no residual of a state with a resting or "
                      "pending order, so the fill, queue, cancel-race and adverse-selection laws are "
                      "untested; needs a run that posts (own fills, D2) before structural can be declared")
    if own > 0:
        out["missing"] = ("own orders present: extend this tool with the realized wealth change "
                          "of fills between reviews before declaring")
    json.dump(out, open(a.output, "w"), indent=1)
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main()
