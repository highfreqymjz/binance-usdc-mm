#!/bin/bash
# fixed_spread (follows the depth touch: an order no longer at the touch is cancelled and
# re-posted at the new touch) at place/cancel latency L ms, 1 lot, held-out hours.
set -u
P=$HOME/Projects/kraken-census/study2/pairs; O=$P/lat/out; mkdir -p $O
D=$HOME/Projects/kraken-census/l2/server-bn
one() {
  s=$1 h=$2 L=$3
  if [ $h = 06 ]; then f=20261113-06-r1794542482; else f=20261114-00-r1794609123; fi
  rm -rf $O/scratch-$s-$h-$L
  timeout 7200 $P/ec-bin --venue binance --environment live --symbol $s --maximum-bytes 1073741824 sim-replay \
    --service $P/service/service-$s.json --options $P/lat/opts-L$L-fixed1-$s.json \
    --l2 <(gzip -dc $D/bn-$f.ndjson.gz) --market <(gzip -dc $D/bnm-$f.ndjson.gz) \
    --output $O/fixed1-L$L-$s-$h.json --scratch $O/scratch-$s-$h-$L > $O/fixed1-L$L-$s-$h.log 2>&1 || echo "fixed $s $h $L failed"
  echo "$s $h L$L done"
}
for L in 5 10 20; do for s in BTCUSDC ETHUSDC SOLUSDC XRPUSDC BNBUSDC DOGEUSDC; do for h in 06 00; do
  one $s $h $L &
  while [ $(jobs -rp | wc -l) -ge 2 ]; do sleep 2; done
done; done; done
wait
