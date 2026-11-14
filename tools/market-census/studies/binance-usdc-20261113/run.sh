#!/bin/bash
# Binance USDC perpetual passive-order study: estimate on 04-05 h, control on 06 h.
set -u
S=<local>/bn
D=${BINANCE_RECORD_DIR:-$HOME/market-data/binance/l2/server-bn}
B=<local>/target-p8/release/exchange-connectors
R=r1794542482
O=$S/${OUT:-out}; mkdir -p $O; git -C $S/../wt-p8 rev-parse HEAD > $O/commit.txt
cd $S
shasum -a 256 $D/*.gz > $O/inputs.sha256
for s in BTCUSDC ETHUSDC SOLUSDC XRPUSDC BNBUSDC DOGEUSDC; do
  X="$B --venue binance --environment live --symbol $s --maximum-bytes 268435456"
  for q in estimate back front; do
    $X markout-estimate --plan cfg/plan-$s-$q.json \
      --l2 <(gzip -dc $D/bn-20261113-04-$R.ndjson.gz $D/bn-20261113-05-$R.ndjson.gz) \
      --market <(gzip -dc $D/bnm-20261113-04-$R.ndjson.gz $D/bnm-20261113-05-$R.ndjson.gz) \
      --output $O/est-$s-$q.json --gate $O/gate-$s-$q.json > $O/est-$s-$q.log 2>&1; echo "est $s $q rc=$?"
    $X markout-estimate --plan cfg/plan-ctl-$s-$q.json \
      --l2 <(gzip -dc $D/bn-20261113-06-$R.ndjson.gz) --market <(gzip -dc $D/bnm-20261113-06-$R.ndjson.gz) \
      --output $O/ctl-$s-$q.json --gate $O/ctlgate-$s-$q.json > $O/ctl-$s-$q.log 2>&1; echo "ctl $s $q rc=$?"
    for fee in 0 500; do
      $X markout-validate --estimate $O/est-$s-$q.json --control $O/ctl-$s-$q.json --maker-fee-millibp $fee \
        --margin-millibp 100 --output $O/val-$s-$q-fee$fee.json > $O/val-$s-$q-fee$fee.log 2>&1; echo "val $s $q $fee rc=$?"
    done
  done
  start=$(date +%s)
  $X export-training --service cfg/service-$s.json --spec cfg/spec-$s.json \
    --l2 <(gzip -dc $D/bn-20261113-04-$R.ndjson.gz $D/bn-20261113-05-$R.ndjson.gz $D/bn-20261113-06-$R.ndjson.gz) \
    --market <(gzip -dc $D/bnm-20261113-04-$R.ndjson.gz $D/bnm-20261113-05-$R.ndjson.gz $D/bnm-20261113-06-$R.ndjson.gz) \
    --output $O/dataset-$s.json --scratch $O/scratch-$s > $O/export-$s.log 2>&1; echo "export $s rc=$? seconds=$(( $(date +%s) - start ))"
  rm -f $O/dataset-$s.json
  for fee in 0 500; do
    $X paired-baseline --options cfg/paired-$s-fee$fee.json \
      --l2 <(gzip -dc $D/bn-20261113-06-$R.ndjson.gz) --market <(gzip -dc $D/bnm-20261113-06-$R.ndjson.gz) \
      --gate $O/gate-$s-back.json --estimate $O/est-$s-back.json --output $O/paired-$s-fee$fee.json > $O/paired-$s-fee$fee.log 2>&1
    echo "paired $s $fee rc=$?"
  done
done
echo done
