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
"$BIN" --venue kraken --symbol PF_XBTUSD wal-verify --help >/dev/null
"$BIN" --venue kraken --symbol PF_XBTUSD wal-checkpoint --help >/dev/null
ECON_BIN="$(dirname "$BIN")/account-economics"
"$ECON_BIN" --input examples/account-economics-synthetic.json --output "$SMOKE_DIR/economics.json"
# (1001-1000)/100 = 100 bp before the 0.2 operating cost, 80 bp after.
python3 - "$SMOKE_DIR/economics.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
close = lambda a, b: abs(a - b) < 1e-9
assert r["windows"] == 1 and not r["provisional"], r
assert close(r["aggregate_e_all_bp"], 100.0), r
assert close(r["aggregate_e_all_after_operating_cost_bp"], 80.0), r
assert close(r["net_wealth_change"], 0.8) and close(r["break_even_volume_usdc"], 20.0), r
PY
# A second window that starts a day later with 110 less wealth must not be
# summed as if nothing happened in between.
python3 - examples/account-economics-synthetic.json "$SMOKE_DIR/economics-gap.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
w = dict(r["windows"][0], id="after-gap", start_ns=86400 * 10**9, end_ns=86401 * 10**9,
         start_close_wealth=891.0, end_close_wealth=892.0)
r["windows"].append(w)
json.dump(r, open(sys.argv[2], "w"))
PY
if "$ECON_BIN" --input "$SMOKE_DIR/economics-gap.json" --output "$SMOKE_DIR/economics-gap-out.json" 2>"$SMOKE_DIR/economics-gap.err"; then
  echo 'smoke: undeclared window gap was accepted' >&2; exit 1
fi
# Rejected for the gap itself, not for some unrelated input error.
grep -q 'undeclared gap' "$SMOKE_DIR/economics-gap.err"
printf 'Unified entry smoke passed\n'
