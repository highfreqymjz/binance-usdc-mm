#!/usr/bin/env bash
# Offline smoke test for the documented CLI commands (README).
# No network, no credentials, synthetic data only. Works on Linux and macOS.
# Adapted from scripts/smoke.sh on branch claude/quirky-gates-k1vxpb (commit 6861fa0).
set -euo pipefail

BIN="${1:-target/debug/binance-mm}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fail() { echo "smoke: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null || fail "missing tool: $1"; }
need jq
[[ -x "$BIN" ]] || fail "binary not found: $BIN"

digest() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi
}
size_of() { wc -c <"$1" | tr -d ' '; }

echo "== replay"
out="$("$BIN" replay --symbol TESTUSDC --snapshot examples/snapshot.json \
  --deltas examples/depth.ndjson --units examples/units.json)"
echo "$out"
jq -e '.ready == true and .last_update_id == 11 and .best_bid == [99,12] and .best_ask == [101,10]' \
  <<<"$out" >/dev/null || fail "replay output changed"

echo "== scenario"
wal="$WORK/run.wal"
scenario="$("$BIN" scenario --config examples/lifecycle-config.json \
  --events examples/lifecycle.ndjson --journal "$wal" --max-record-bytes 65536)"
jq -c '.state.ledger | {position, cash_product_atoms}' <<<"$scenario"
jq -e '.state.ledger.position == 20 and .state.ledger.cash_product_atoms == 997997
  and .state.orders["test-1"].pending == "UnknownCancel"' <<<"$scenario" >/dev/null \
  || fail "scenario state changed"

echo "== recover"
recovered="$("$BIN" recover --journal "$wal" --max-record-bytes 65536)"
[[ "$(jq -c '.state.ledger' <<<"$scenario")" == "$(jq -c '.state.ledger' <<<"$recovered")" ]] \
  || fail "recovered ledger differs from scenario ledger"
[[ "$(jq -c '.state.orders' <<<"$scenario")" == "$(jq -c '.state.orders' <<<"$recovered")" ]] \
  || fail "recovered orders differ from scenario orders"

echo "== replay-private (expects the documented orphan:external-example issue)"
pwal="$WORK/private.wal"
private="$("$BIN" replay-private --config examples/private-config.json \
  --frames examples/private-frames.ndjson --journal "$pwal" --max-record-bytes 65536)"
jq -e '.state.evidence.issues | index("orphan:external-example") != null' <<<"$private" >/dev/null \
  || fail "replay-private no longer reports the example orphan"
precovered="$("$BIN" recover --journal "$pwal" --max-record-bytes 65536)"
[[ "$(jq -c '.state' <<<"$private")" == "$(jq -c '.state' <<<"$precovered")" ]] \
  || fail "recovered private state differs from replay-private state"

echo "== existing journal must not be overwritten"
before="$(digest "$wal")"
if "$BIN" scenario --config examples/lifecycle-config.json --events examples/lifecycle.ndjson \
  --journal "$wal" --max-record-bytes 65536 >/dev/null 2>&1; then
  fail "scenario overwrote an existing journal"
fi
[[ "$before" == "$(digest "$wal")" ]] || fail "existing journal was modified"

echo "== tampered journal must be rejected"
cp "$wal" "$WORK/tampered.wal"
size="$(size_of "$WORK/tampered.wal")"
printf 'X' | dd of="$WORK/tampered.wal" bs=1 seek=$((size / 2)) conv=notrunc status=none
if "$BIN" recover --journal "$WORK/tampered.wal" --max-record-bytes 65536 >/dev/null 2>&1; then
  fail "recover accepted a tampered journal"
fi

echo "smoke: ok"
