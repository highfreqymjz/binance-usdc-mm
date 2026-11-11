#!/usr/bin/env bash
# Single-entry offline smoke. Synthetic fixtures; no network or credentials.
set -euo pipefail
BIN="${1:-target/debug/exchange-connectors}"
SMOKE_DIR="$(mktemp -d)"
trap 'rm -rf "$SMOKE_DIR"' EXIT
for venue in kraken binance; do
  symbol=PF_XBTUSD
  if [[ "$venue" == binance ]]; then symbol=BTCUSDC; fi
  "$BIN" --venue "$venue" --symbol "$symbol" replay \
    --input "examples/$venue-connection.ndjson" --binding "examples/$venue-connection.json" \
    --output "$SMOKE_DIR/$venue.ndjson"
  [[ $(wc -l < "$SMOKE_DIR/$venue.ndjson") -eq 2 ]]
  if "$BIN" --venue "$venue" --symbol "$symbol" replay \
    --input "examples/$venue-connection.ndjson" --binding "examples/$venue-connection.json" \
    --output "$SMOKE_DIR/$venue.ndjson" 2>/dev/null; then
    echo 'smoke: existing output was overwritten' >&2; exit 1
  fi
done
"$BIN" --venue kraken --symbol PF_XBTUSD model --input examples/fit-observed-local.json --output "$SMOKE_DIR/model.json"
"$BIN" --venue kraken --symbol PF_XBTUSD serve --help >/dev/null
ECON_BIN="$(dirname "$BIN")/account-economics"
"$ECON_BIN" --input examples/account-economics-synthetic.json --output "$SMOKE_DIR/economics.json"
[[ $(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["windows"])' "$SMOKE_DIR/economics.json") -eq 1 ]]
printf 'Unified entry smoke passed\n'
