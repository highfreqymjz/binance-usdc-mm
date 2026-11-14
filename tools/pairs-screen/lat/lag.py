# Receive minus exchange transaction time (ms, recorder wall clock w) of the
# symbol's bookTicker (/public, field T) and aggTrade (/market, field T) frames.
import sys, json, gzip, statistics
sym = sys.argv[1].lower()
def lags(path, stream, n=400000):
    out = []
    with gzip.open(path, 'rt') as fh:
        for line in fh:
            if f'"{sym}@{stream}"' not in line: continue
            d = json.loads(line); out.append(d['w'] / 1e6 - d['r']['data']['T'])
            if len(out) >= n: break
    return out
for path, stream in ((sys.argv[2], 'bookTicker'), (sys.argv[3], 'aggTrade')):
    v = sorted(lags(path, stream)); q = lambda p: v[int(p * (len(v) - 1))]
    print(sym, stream, 'n', len(v), 'p5 %.1f p50 %.1f p95 %.1f p99 %.1f' % (q(.05), q(.5), q(.95), q(.99)))
