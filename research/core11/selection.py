import csv
for folder in ('../core10','.'):
 rows=list(csv.DictReader(open(folder+'/forecast.csv')))
 for name in ('book','flow','tail','visible','joint'):
  a=[r for r in rows if float(r[name+'_strict_forecast'])>0 and float(r['strict'])]
  b=[r for r in a if r['exit_ticks']]
  print(folder,name,len(a),len(b),sum(float(r['edge']) for r in b),sum(float(r['exit_ticks']) for r in b))
