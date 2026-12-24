set -eu
umask 077
python3 - <<'PY'
import json,time
d=json.load(open('/tmp/eth-filter.YOfn9ej7/study.json'))
for k in ('binding','core'):
 c=d[k]['contract']
 c['identity']['instrument']='ETHUSDC'
 for j in ('limits','market_limits'):
  a=c[j]
  a.update(symbol='ETHUSDC',units=dict(price_decimals=2,quantity_decimals=3,tick=1,lot=1),min_price=1,max_price=10000000,min_quantity=1,max_quantity=20000000 if j=='limits' else 800000,min_notional_product_atoms=2000000)
d['public_learning']['time_origin_ns']=time.time_ns()
json.dump(d,open('study.json','x'))
PY
export MM_QUOTE_READ_ONLY=1
export MM_PUBLIC_PACKET_ROWS="$PWD/rows.json"
set +e
date -u >started
python3 -B calibrate.py 2>clock.err &
monitor=$!
MM_PUBLIC_SECONDS=2100 timeout 2400 ./study --venue binance --environment live --symbol ETHUSDC --maximum-bytes 16777216 research --config study.json --output data </dev/null >report 2>study.err
rc=$?
echo "$rc" >exit
date -u >finished
wait "$monitor"
cat started finished exit; wc -l report data/*.tsv; tail -c 420 study.err
exit "$rc"
