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
"$BIN" --venue kraken --symbol PF_XBTUSD wal-bench --help >/dev/null
"$BIN" --venue kraken --symbol PF_XBTUSD evidence-report --help >/dev/null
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
# Deploy tools against this binary, offline. A zero-length public shadow run
# writes both WALs and stops its stream worker before any connection; then
# mm-report runs wal-verify and evidence-report on them, and the bundle it
# packs holds no WAL bytes.
DEPLOY="$SMOKE_DIR/deploy"
python3 -I deploy/bin/mm-mkconfig.py --venue kraken --symbol PF_XBTUSD \
  --instruments deploy/tests/fixtures/kraken-instruments.json \
  --example examples/kraken-shadow.json --out "$DEPLOY/run" >/dev/null
"$BIN" --venue kraken --environment live --symbol PF_XBTUSD serve \
  --config "$DEPLOY/run/config.json" --seconds 0 >"$DEPLOY/run/report.json"
python3 -I deploy/bin/mm-report.py "$DEPLOY/run" --bin "$BIN" --out "$DEPLOY/report" --pack >/dev/null 2>&1
python3 - "$DEPLOY/report" <<'PY'
import json, sys, tarfile
out = sys.argv[1]
s = json.load(open(out + "/summary.json"))
assert s["verdict"]["status"] == "healthy", s["verdict"]
assert s["wal_verify"]["exit_code"] == 0 and s["wal_verify"]["report"]["resumable"], s["wal_verify"]
e = s["evidence_report"]
assert e["exit_code"] == 0 and e["report"]["chain"]["verified"] and e["report"]["chain"]["complete"], e
names = tarfile.open(out + ".tar.gz").getnames()
assert any(n.endswith("summary.md") for n in names) and not any(".wal" in n for n in names), names
PY
"$BIN" --venue kraken --symbol PF_XBTUSD wal-bench --dir "$DEPLOY" --records 2000 \
  --require-records-per-s 1 >/dev/null
if ls "$DEPLOY" | grep -q wal-bench; then echo 'smoke: wal-bench left files behind' >&2; exit 1; fi
# The Binance shadow's placeholder grid is rewritten from exchangeInfo (the
# documentation sample, made USDC); the result stays public-only.
python3 - crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json "$DEPLOY/info.json" <<'PY'
import json, sys
info = json.load(open(sys.argv[1]))
info["symbols"][0].update(symbol="BTCUSDC", pair="BTCUSDC", quoteAsset="USDC", marginAsset="USDC")
json.dump(info, open(sys.argv[2], "w"))
PY
python3 -I deploy/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC --instruments "$DEPLOY/info.json" \
  --example examples/binance-shadow.json --out "$DEPLOY/binance" >/dev/null 2>&1
python3 - "$DEPLOY/binance/config.json" <<'PY'
import json, sys
c = json.load(open(sys.argv[1]))
assert c["private"] is False and c.get("execution") is None and c.get("control_socket") is None
assert c["binding"]["contract"]["limits"]["units"] == {"price_decimals": 4, "quantity_decimals": 0, "tick": 1, "lot": 1}
PY
printf 'Unified entry smoke passed\n'
