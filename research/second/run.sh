set -eu
umask 077
python3 - <<'PY'
import json,time
d=json.load(open('/tmp/publicstudy.RELwWT/study.json'))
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
set +e
date -u >started
(while test ! -e exit; do if test -s data/public-learner.json; then cat data/public-learner.json; echo; fi; sleep 2; done) >monitor &
timeout 240 python3 feed.py 2>feed.err | timeout 300 ./study --venue binance --environment live --symbol ETHUSDC --maximum-bytes 16777216 research --config study.json --output data >report 2>study.err
echo "${PIPESTATUS[@]}" >exit
wait
date -u >finished
cat started finished exit; wc -l report wire.tsv; tail -c 400 study.err; tail -c 280 feed.err
