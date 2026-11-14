#!/bin/bash
# Latency variant (LAT env: decision-to-live ms) of step 1 per symbol/queue/span: markout-estimate (estimate span) -> markout-estimate
# (held-out hour, from_ms) -> markout-validate at maker 0, -0.5 bp, -1 bp (margin 0.1 bp).
# Spans: a = est 2026-11-13 04-05, holdout 06 (run r1794542482);
#        b = est 2026-11-13 22-23, holdout 2026-11-14 00 (run r1794609123).
set -u
P=$HOME/Projects/kraken-census/study2/pairs; O=$P/lat/markout; L=$LAT; mkdir -p $O
D=$HOME/Projects/kraken-census/l2/server-bn
B=$P/ec-bin
one() {
  s=$1 q=$2 sp=$3
  if [ $sp = a ]; then R=r1794542482; E="20261113-04 20261113-05"; C="20261113-06";
  else R=r1794609123; E="20261113-22 20261113-23"; C="20261114-00"; fi
  X="$B --venue binance --environment live --symbol $s --maximum-bytes 1073741824"
  l2e=""; mke=""; for h in $E; do l2e="$l2e $D/bn-$h-$R.ndjson.gz"; mke="$mke $D/bnm-$h-$R.ndjson.gz"; done
  k=$s-$q-$sp; o=L$L-$k
  $X markout-estimate --plan $P/lat/plan-L$L-$k-est.json --l2 <(gzip -dc $l2e) --market <(gzip -dc $mke) \
    --output $O/est-$o.json --gate $O/gate-$o.json > $O/est-$o.log 2>&1 || { echo "est $k failed"; return 1; }
  $X markout-estimate --plan $P/lat/plan-L$L-$k-ctl.json --l2 <(gzip -dc $D/bn-$C-$R.ndjson.gz) --market <(gzip -dc $D/bnm-$C-$R.ndjson.gz) \
    --output $O/ctl-$o.json --gate $O/ctlgate-$o.json > $O/ctl-$o.log 2>&1 || { echo "ctl $k failed"; return 1; }
  for f in 0; do
    $X markout-validate --estimate $O/est-$o.json --control $O/ctl-$o.json --maker-fee-millibp=$f --margin-millibp=100 \
      --output $O/val-$o-f$f.json > $O/val-$o-f$f.log 2>&1 || echo "val $k $f failed"
  done
  echo "$o done $(date -u +%FT%TZ)"
}
jobs=()
for s in "$@"; do for sp in a b; do for q in front back; do
  one $s $q $sp &
  while [ $(jobs -rp | wc -l) -ge 2 ]; do sleep 2; done
done; done; done
wait
