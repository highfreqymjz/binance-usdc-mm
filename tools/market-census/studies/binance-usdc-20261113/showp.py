import json,sys
d=json.load(open(sys.argv[1])); r=d['report']
print('hours %.3f blocks %d maker %d taker(assumed) %d'%(r['hours'],r['blocks'],r['maker_fee_millibp'],r['taker_fee_millibp_assumed']))
for s in r['strategies']:
    pf=' '.join('%s:%s'%(p['horizon_s'], 'na' if p['net_bp'] is None else '%+.2f±%.2f'%(p['net_bp'],p['net_se_bp'] or 0)) for p in s['per_fill'])
    inv=' '.join('%d:%.2f'%(int(k),v) for k,v in sorted(s['inventory_time_share'].items(), key=lambda x:int(x[0])))
    print('%-20s %-8s posts %6d fills %5d (%.0f/h) blind %d wealth_exit %+.3f (%+.3f/h) fees %.3f taker %.3f | %s | inv %s'%(s['strategy'],s['queue'],s['posts'],s['fills'],s['fills_per_hour'],s['blind_fills'],s['wealth_after_exit'],s['wealth_after_exit_per_hour'],s['fees'],s['taker_fees'],pf,inv))
for p in r['paired']:
    if p['baseline'] not in ('no_trade',) : continue
    bl=' '.join('L%d:%s'%(b['block_length'], 'na' if b['interval_95'] is None else '[%+.4f,%+.4f]'%tuple(b['interval_95'])) for b in p['by_block_length'])
    print('  %s - %s (%s): per block %+.4f per hour %+.3f total %+.3f | %s'%(p['strategy'],p['baseline'],p['queue'],p['mean_per_block'],p['per_hour'],p['total'],bl))
print(json.dumps({k:v for k,v in r['replay'].items() if 'marker' in k or 'gap' in k or 'invalid' in k or 'disconn' in k}))
