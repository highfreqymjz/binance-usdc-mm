import csv,statistics
rows=list(csv.DictReader(open('forecast.csv')))
for side in (0,1):
 for real,model in [('exit_ticks','exit_given_completion'),('exit_duration_ms','duration_ms'),('exit_area_lot2_seconds','area')]:
  a=[r for r in rows if float(r['side'])==side and float(r['strict']) and r[real] and r['book_'+model] and r['flow_'+model]]
  print(side,real,len(a),*[statistics.mean(abs(float(r[real])-float(r[k+'_'+model])) for r in a) for k in ('book','flow')])
