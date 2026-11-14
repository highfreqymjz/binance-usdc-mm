# sim-replay fixed_spread baselines on the held-out hours (06 of r1794542482, 00 of
# r1794609123). fixed_spread posts one order per side at the touch while the inventory
# has room, so with max inventory = one order an open position is closed by a PASSIVE
# order on the other side: inventory_path gives the passive-exit wait, net / fills the
# realized value per fill of a passive round trip. It closes by a taker sweep only at
# the end of the session (close_usdc), not at a 6 s horizon.
# Rebate sensitivity (hypothetical fees): net + rebate * maker notional, notional =
# volume_lots * lot * hour mark (bnm markPrice); the fixed_spread path does not depend
# on the maker fee.
import json, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs'); O = P + '/baseline'
LOT = {'BTCUSDC':0.001,'ETHUSDC':0.001,'SOLUSDC':0.01,'XRPUSDC':0.1,'BNBUSDC':0.01,'DOGEUSDC':1.0}
MARK = {'06': {'BTCUSDC':68258.3,'ETHUSDC':1912.5,'BNBUSDC':627.5,'SOLUSDC':78.504,'XRPUSDC':1.01254,'DOGEUSDC':0.06381},
        '00': {'BTCUSDC':68356.8,'ETHUSDC':1933.49,'BNBUSDC':631.75,'SOLUSDC':78.32,'XRPUSDC':1.012,'DOGEUSDC':0.064656}}
rows = []
for size in ('fixed1', 'fixed'):
    for s in LOT:
        for h in ('06', '00'):
            d = json.load(open(f'{O}/{size}-{s}-{h}.json')); r = d['report']; hrs = r['seconds_replayed'] / 3600
            for x in r['runs']:
                if x['strategy'] != 'fixed_spread': continue
                path = x['inventory_path']; waits = []; t0 = None
                for t, inv in path:
                    if inv != 0 and t0 is None: t0 = t
                    elif inv == 0 and t0 is not None: waits.append(t - t0); t0 = None
                notional = x['volume_lots'] * LOT[s] * MARK[h][s]
                fills = x['maker_fills']
                row = {'size': size, 'symbol': s, 'hour': h, 'queue': x['queue'], 'hours': round(hrs, 4),
                       'inputs': [(i['sha256'], i['bytes']) for i in d['inputs']],
                       'maker_fills_per_h': fills / hrs, 'volume_lots': x['volume_lots'],
                       'net_per_h_usdc': x['net_usdc'] / hrs, 'close_usdc': x['close_usdc'],
                       'net_before_close_per_h': x['net_before_close_usdc'] / hrs,
                       'per_fill_usdc': x['net_before_close_usdc'] / fills if fills else None,
                       'per_fill_bp': x['net_before_close_usdc'] / notional * 1e4 if notional else None,
                       'flat_share': x['inventory_time_share'].get('0', 0.0),
                       'round_trips': len(waits),
                       'exit_wait_mean_s': sum(waits) / len(waits) if waits else None,
                       'exit_wait_median_s': sorted(waits)[len(waits) // 2] if waits else None,
                       'rebate_0.5bp_per_h': (x['net_usdc'] + 0.5e-4 * notional) / hrs,
                       'rebate_1bp_per_h': (x['net_usdc'] + 1e-4 * notional) / hrs}
                rows.append(row)
json.dump(rows, open(P + '/baseline-summary.json', 'w'), indent=1)
for r in rows:
    print(f"{r['size']:6s} {r['symbol']:9s} {r['hour']} {r['queue']:5s} fills/h {r['maker_fills_per_h']:6.0f} net/h {r['net_per_h_usdc']:+9.4f} "
          f"perfill {r['per_fill_bp'] if r['per_fill_bp'] is None else round(r['per_fill_bp'],3)} bp ({r['per_fill_usdc'] and r['per_fill_usdc']:.2e} USDC) "
          f"flat {r['flat_share']:.2f} trips {r['round_trips']} wait mean {r['exit_wait_mean_s'] and round(r['exit_wait_mean_s'],1)} med {r['exit_wait_median_s'] and round(r['exit_wait_median_s'],1)} "
          f"| -0.5bp {r['rebate_0.5bp_per_h']:+.4f} -1bp {r['rebate_1bp_per_h']:+.4f}")
