#!/bin/bash
# Signal screen: markout-estimate (estimate span) -> markout-estimate (held-out hour) ->
# markout-validate (maker 0, margin 0.1 bp) per signal/symbol/queue/span; decision-to-live
# latency 10 ms; own bookTicker as the reference stream for the t* signals. Binary ec-bin3.
set -u
P=$HOME/Projects/kraken-census/study2/pairs; O=$P/sig/out; mkdir -p $O
D=$HOME/Projects/kraken-census/l2/server-bn
B=$P/ec-bin3
one() {
  g=$1 s=$2 q=$3 sp=$4
  if [ $sp = a ]; then R=r1794542482; E="20261113-04 20261113-05"; C="20261113-06";
  else R=r1794609123; E="20261113-22 20261113-23"; C="20261114-00"; fi
  X="$B --venue binance --environment live --symbol $s --maximum-bytes 1073741824"
  l2e=""; mke=""; for h in $E; do l2e="$l2e $D/bn-$h-$R.ndjson.gz"; mke="$mke $D/bnm-$h-$R.ndjson.gz"; done
  k=$g-$s-$q-$sp
  case $g in t*|f500tdev)
    $X markout-estimate --plan $P/sig/plans/$g-$s-$q-$sp-est.json --l2 <(gzip -dc $l2e) --market <(gzip -dc $mke) \
      --reference-l2 <(gzip -dc $l2e) --reference-symbol $s --output $O/est-$k.json --gate $O/gate-$k.json > $O/est-$k.log 2>&1 || { echo "est $k failed"; return 1; }
    $X markout-estimate --plan $P/sig/plans/$g-$s-$q-$sp-ctl.json --l2 <(gzip -dc $D/bn-$C-$R.ndjson.gz) --market <(gzip -dc $D/bnm-$C-$R.ndjson.gz) \
      --reference-l2 <(gzip -dc $D/bn-$C-$R.ndjson.gz) --reference-symbol $s --output $O/ctl-$k.json --gate $O/ctlgate-$k.json > $O/ctl-$k.log 2>&1 || { echo "ctl $k failed"; return 1; } ;;
  *)
    $X markout-estimate --plan $P/sig/plans/$g-$s-$q-$sp-est.json --l2 <(gzip -dc $l2e) --market <(gzip -dc $mke) \
      --output $O/est-$k.json --gate $O/gate-$k.json > $O/est-$k.log 2>&1 || { echo "est $k failed"; return 1; }
    $X markout-estimate --plan $P/sig/plans/$g-$s-$q-$sp-ctl.json --l2 <(gzip -dc $D/bn-$C-$R.ndjson.gz) --market <(gzip -dc $D/bnm-$C-$R.ndjson.gz) \
      --output $O/ctl-$k.json --gate $O/ctlgate-$k.json > $O/ctl-$k.log 2>&1 || { echo "ctl $k failed"; return 1; } ;;
  esac
  $X markout-validate --estimate $O/est-$k.json --control $O/ctl-$k.json --maker-fee-millibp=0 --margin-millibp=100 \
    --output $O/val-$k.json > $O/val-$k.log 2>&1 || echo "val $k failed"
  echo "$k done $(date -u +%FT%TZ)"
}
for g in "$@"; do for s in SOLUSDC BTCUSDC ETHUSDC XRPUSDC BNBUSDC DOGEUSDC; do for sp in a b; do for q in front back; do
  one $g $s $q $sp &
  while [ $(jobs -rp | wc -l) -ge 2 ]; do sleep 2; done
done; done; done; done
wait
