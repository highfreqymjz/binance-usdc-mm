#!/bin/bash
# fixed_spread (depth touch) and fixed_spread_ticker (bookTicker touch), aggregate trades
# re-timed to exchange trade time + 2.4 ms (bookTicker median receive lag), 1 lot,
# place/cancel latency L ms (report 0.4 L), held-out hours. Binary ec-bin3.
set -u
P=$HOME/Projects/kraken-census/study2/pairs; O=$P/lat/tout; mkdir -p $O
D=$HOME/Projects/kraken-census/l2/server-bn
one() {
  s=$1 h=$2 L=$3
  if [ $h = 06 ]; then f=20261113-06-r1794542482; else f=20261114-00-r1794609123; fi
  rm -rf $O/scratch-$s-$h-$L $O/rt-L$L-$s-$h.json
  timeout 7200 $P/ec-bin3 --venue binance --environment live --symbol $s --maximum-bytes 1073741824 sim-replay \
    --service $P/service/service-$s.json --options $P/lat/rtopts-L$L-fixed1-$s.json \
    --l2 <(gzip -dc $D/bn-$f.ndjson.gz) --market <(gzip -dc $D/bnm-$f.ndjson.gz) \
    --output $O/rt-L$L-$s-$h.json --scratch $O/scratch-$s-$h-$L > $O/rt-L$L-$s-$h.log 2>&1 || echo "rt $s $h $L failed"
  echo "$s $h L$L done"
}
for L in 50 20 10 5; do for s in BTCUSDC ETHUSDC SOLUSDC XRPUSDC BNBUSDC DOGEUSDC; do for h in 06 00; do
  one $s $h $L &
  while [ $(jobs -rp | wc -l) -ge 2 ]; do sleep 2; done
done; done; done
wait
