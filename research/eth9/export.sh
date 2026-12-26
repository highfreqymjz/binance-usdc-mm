#!/bin/sh
set -eu
dest=$1
python3 -B research/eth8/prepare.py .. "$dest"
cargo test --release -p mm-core --lib --locked --offline >"$dest/build.log" 2>&1
exe=$(awk '/Running unittests/{print $NF;exit}' "$dest/build.log"|tr -d '()')
ETH8="$dest" ETH9=1 "$exe" --ignored continuous_eth --nocapture
