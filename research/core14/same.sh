set -eu
gzip -1c ../core12/cuts.jsonl >fixed.gz
until grep -q 'test result:' bench; do sleep 10; done
cp ../binance-usdc-mm/target/release/build/mm-core/2a2e24a12e2e05b3/out/mm_core-2a2e24a12e2e05b3 current
for run in previous current current previous; do
    echo "$run"
    if test "$run" = previous; then
        ETH_CUTS=../core12/cuts.jsonl ../core13/final-test --ignored --exact engine::replay_public_cuts --nocapture
    else
        ETH_CUTS=fixed.gz ./current --ignored --exact engine::replay_public_cuts --nocapture
    fi
done
