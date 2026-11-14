# Latency variants: sim-replay options (place/cancel L ms, report 0.4 L as 20/50 before)
# and markout plans (decision-to-live latency_ms L) for L = 5, 10, 20 ms.
import json, glob, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
for L in (5, 10, 20):
    for f in glob.glob(f'{P}/opts/fixed1-*.json'):
        o = json.load(open(f)); o.update(place_latency_ms=L, cancel_latency_ms=L, report_latency_ms=0.4 * L)
        json.dump(o, open(f'{P}/lat/opts-L{L}-' + os.path.basename(f), 'w'))
    for f in glob.glob(f'{P}/plans/*.json'):
        p = json.load(open(f)); p['sampling']['latency_ms'] = L
        json.dump(p, open(f'{P}/lat/plan-L{L}-' + os.path.basename(f), 'w'), indent=1)
