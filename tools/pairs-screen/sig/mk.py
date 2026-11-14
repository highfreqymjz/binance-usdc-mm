# Signal plans: the step-1 plans (horizons 1/5/30/60 s) with since_change bins replaced by
# one pre-quote condition (decision-time, receive clock, nothing after the decision):
#  q100/q500: own-side touch quantity change over 100/500 ms (q_now/q_then - 1; touch moved = own bin)
#  f100/f500: net taker volume into the order's side over 100/500 ms, in order sizes
#  tdev: own bookTicker mid vs depth@100ms mid (reference deviation, bp)
#  t100/t500: own bookTicker mid change over 100/500 ms (bp)
#  f500tdev: f500 and tdev together
import json, glob, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
TBP = {'BTCUSDC':0.0146,'ETHUSDC':0.052,'SOLUSDC':1.276,'XRPUSDC':0.988,'BNBUSDC':0.159,'DOGEUSDC':1.555}
SIG = {
 'q100': {'local_signal': {'touch_quantity_change': {'window_ms': 100}}, 'signal_edges': [-0.5, -0.1, 0.1, 0.5]},
 'q500': {'local_signal': {'touch_quantity_change': {'window_ms': 500}}, 'signal_edges': [-0.5, -0.1, 0.1, 0.5]},
 'f100': {'local_signal': {'taker_flow': {'window_ms': 100}}, 'signal_edges': [-5.0, -0.5, 0.5, 5.0]},
 'f500': {'local_signal': {'taker_flow': {'window_ms': 500}}, 'signal_edges': [-5.0, -0.5, 0.5, 5.0]},
 'tdev': {'reference_signal': 'deviation', 'ref': True},
 't100': {'reference_signal': {'change': {'window_ms': 100}}, 'ref': True},
 't500': {'reference_signal': {'change': {'window_ms': 500}}, 'ref': True},
 'f500tdev': {'local_signal': {'taker_flow': {'window_ms': 500}}, 'signal_edges': [-5.0, -0.5, 0.5, 5.0],
              'reference_signal': 'deviation', 'ref': True},
}
for f in glob.glob(P + '/plans/*.json'):
    base = json.load(open(f)); s = base['sampling']['symbol']; t = TBP[s]
    for name, cfg in SIG.items():
        p = json.loads(json.dumps(base)); sm = p['sampling']
        sm['bins'].pop('since_change_ms', None)
        if 'local_signal' in cfg:
            sm['local_signal'] = cfg['local_signal']; sm['bins']['signal_edges'] = cfg['signal_edges']
        if cfg.get('ref'):
            sm['reference_signal'] = cfg['reference_signal']
            sm['bins']['reference_bp'] = [-1.5 * t, -0.25 * t, 0.25 * t, 1.5 * t]
        json.dump(p, open(f'{P}/sig/plans/{name}-' + os.path.basename(f), 'w'), indent=1)
json.dump(SIG, open(P + '/sig/signals.json', 'w'), indent=1)
