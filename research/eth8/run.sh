#!/bin/sh
# Run from the repository root. $1 is the parent with trusted local captures.
set -eu
dest=$(mktemp -d)
echo "logs $dest"
python3 -B research/eth8/prepare.py "$1" "$dest" > "$dest/inputs"
cargo test -p mm-core --release --locked --offline --lib > "$dest/core" 2>&1
core=$(awk '/Running unittests/{print $NF;exit}' "$dest/core"|tr -d '()')
ETH8="$dest" "$core" --ignored continuous_eth --nocapture > "$dest/trace" 2>&1
python3 -B research/eth8/report.py "$dest"
cargo test -p exchange-connectors --release --locked --offline --lib > "$dest/build" 2>&1
host=$(awk '/Running unittests/{print $NF;exit}' "$dest/build"|tr -d '()')
test "$(wc -l < "$1/core14/data/native.tsv")" -eq 616917
export MM_NATIVE="$1/core14/data" MM_ROWS=616917
"$host" --ignored recorded_native_learning --nocapture > "$dest/host" 2>&1
grep '^processed ' "$dest/host"
"$host" --ignored recorded_native_lossless --nocapture > "$dest/strict" 2>&1
grep -E '^processed |^learner head ' "$dest/strict"
"$host" --ignored recorded_budgeted_twins --nocapture > "$dest/learning" 2>&1
grep '^rows ' "$dest/learning"
