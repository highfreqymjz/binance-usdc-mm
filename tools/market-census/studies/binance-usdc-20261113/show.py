import json,sys
e=json.load(open(sys.argv[1]))
meas=sys.argv[2] if len(sys.argv)>2 else 'from_price'
res=sys.argv[3] if len(sys.argv)>3 else 'gate_cells'
t=e[meas]
for c in sorted(t[res], key=lambda c:-c['samples'])[:40]:
    k=c['key']; h=c['horizons']
    print(k['side'],k['level_ticks'],k['spread_ticks'],k['imbalance_bin'],k.get('since_change_bin'),c['samples'],c['blocks'],' '.join('%+.2f(%s)'%(x['mean_bp'], 'na' if x['lower_bp'] is None else '%+.2f'%x['lower_bp']) for x in h))
