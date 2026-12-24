from pathlib import Path
import collections,json,sys,math
root=Path(__file__).parent
reports=[json.loads(l) for l in (root/'report10').open()]
mon=[json.loads(l) for l in (root/'monitor').open() if l.strip()]
first=reports[0]['as_of_ns']
installed=[r for r in reports if r['installed']]
p=reports[-1]['pipeline']
print('reports',len(reports),'installed',len(installed),'first s', (installed[0]['as_of_ns']-first)/1e9 if installed else None)
print('wire events',collections.Counter(l.split()[3] for l in (root/'wire10.tsv').open()))
print({k:p[k] for k in ('model_installs','parameter_installs','last_error','resynchronizations','last_resync_error')})
print({k:v for k,v in (p['cost'] or {}).items() if 'backlog_max' in k or 'overflow' in k})
print('paired',[(r['paired_events'],r['gain_nats_per_event_vs_frozen_hawkes']) for r in {m['trainer_parameters_sha256']:m for m in mon if m.get('paired_events')}.values()][-8:])
print('last', {k:mon[-1].get(k) for k in ('fits_started','fits_refused','last_refusal','trainer_qualified','selected_frozen')})
print('last fit',str(mon[-1].get('last_fit'))[:550])
for h in ['selected',50,100,250]:
 path=root/f'{h}.json'
 if not path.exists():continue
 d=json.load(path.open());t=d['total'];a=t['incremental'];v=a['losses']
 print(h,'labels',t['selected'],'moves',d['price_moves'],'inc n',a['n'],'inc moves',a['moves'],'skills', {k:round(100*(1-l/v['M0']),4) for k,l in v.items()} if v['M0'] else None,'delta', t['direct']['M1_residual_vs_M1'],'disjoint',d['nonoverlap']['direct']['M1_residual_vs_M1'])
 print('decomp',d['selected_attribution'],'gross',t['direct']['gross_vs_M2'])
 print('adverse',d['adverse']['coverage'])
 for s in ['bid','ask']:
  b=d['adverse'][s];vol=b['origin_price'];print(s,{k:vol.get(k) for k in ('n','consuming','effective_volume_windows','public_weighted_edge_ticks','signed_selection_ticks','largest_loss_share')})
  for k,m in b['incremental'].items():
   w=m['warnings'];print(k,w['warned']['n'],w['warned'].get('persistent_n',0),w['other']['n'],w['other'].get('persistent_n',0),m['volume'].get('adverse_residual_ticks'))
