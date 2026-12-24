import json,collections,statistics
reports=list(map(json.loads,open('report')))
first=next((r for r in reports if r['installed']),None)
r=reports[-1];p=r['pipeline'];t0=int(open('wire10.tsv').readline().split()[1])
print(len(reports),(first['installed_ns']-t0)/1e9 if first else None)
print({k:p[k] for k in ('resynchronizations','model_installs','parameter_installs','last_error','refusal','solves')})
print('max levels',max(x.get('ladder_levels',0) or 0 for x in reports))
print(str(p['cost'])[:700])
print('math',str(r['math_cost'])[:550])
print('missing',r.get('missing_operation_clocks'),r.get('live_missing'))
print('report errors',collections.Counter(str(x['pipeline']['last_error'])[:150] for x in reports))
for k in ('reference','depth_coverage','mark'):
 print(k,sum(bool(r['study_inputs'].get(k)) for r in reports))
print('control',str(r['control'])[:250])
