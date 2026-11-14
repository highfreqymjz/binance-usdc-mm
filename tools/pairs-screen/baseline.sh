#!/bin/bash
# sim-replay fixed_spread / no_trade baselines on the held-out hours (no release),
# order size = the plan's order_lots (~78 USDC notional), maker fee 0, taker 4 bp.
set -u
P=$HOME/Projects/kraken-census/study2/pairs; O=$P/baseline; mkdir -p $O
D=$HOME/Projects/kraken-census/l2/server-bn
one() {
  s=$1 h=$2
  if [ $h = 06 ]; then f=20261113-06-r1794542482; else f=20261114-00-r1794609123; fi
  rm -rf $O/scratch-$s-$h
  timeout 7200 $P/ec-bin --venue binance --environment live --symbol $s --maximum-bytes 1073741824 sim-replay \
    --service $P/service/service-$s.json --options $P/opts/fixed-$s.json \
    --l2 <(gzip -dc $D/bn-$f.ndjson.gz) --market <(gzip -dc $D/bnm-$f.ndjson.gz) \
    --output $O/fixed-$s-$h.json --scratch $O/scratch-$s-$h > $O/fixed-$s-$h.log 2>&1 || echo "fixed $s $h failed"
  echo "$s $h done $(date -u +%FT%TZ)"
}
for s in "$@"; do for h in 06 00; do
  one $s $h &
  while [ $(jobs -rp | wc -l) -ge 2 ]; do sleep 5; done
done; done
wait
