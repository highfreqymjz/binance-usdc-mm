#!/usr/bin/env bash
# Pre-launch checks of a server for the public shadow and census, one PASS/FAIL
# line each; exit 1 if any check fails.
#
# usage: mm-preflight.sh [--bin BIN] [--repo DIR] [--state-root /var/lib/mm]
#          [--instances 1] [--gb-per-instance 70] [--census-gb 2]
#          [--bench-records 100000] [--require-records-per-s 6400] [--skip-smoke]
#
#   time       chronyc tracking (leap status normal, |offset| <= 0.1 s) or, without
#              chrony, timedatectl NTPSynchronized=yes
#   disk       free space under --state-root >= instances x gb-per-instance + census-gb
#              (70 GB: one PF_XBTUSD instance at the example's in-place budgets and
#              archive caps, see deploy/README.md)
#   fds        hard open-file limit >= 4096 and fs.file-max >= 65536 (the unit sets
#              LimitNOFILE=65536)
#   python3    >= 3.9 (census, mm-mkconfig, mm-report, the wrappers)
#   smoke      scripts/smoke.sh BIN in --repo (offline; needs account-economics beside BIN,
#              as the cargo build leaves it)
#   wal-bench  BIN wal-bench on --state-root, the disk the WALs will use; it must
#              reach --require-records-per-s (default 6400: twice the 3 200/s bursts
#              seen on live PF_XBTUSD) and it removes its files afterwards
set -uo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
bin=
state_root=/var/lib/mm
instances=1
gb_per_instance=70
census_gb=2
bench_records=100000
require_rate=6400
skip_smoke=0
while (($#)); do
  case $1 in
    --bin) bin=$2; shift ;;
    --repo) repo=$2; shift ;;
    --state-root) state_root=$2; shift ;;
    --instances) instances=$2; shift ;;
    --gb-per-instance) gb_per_instance=$2; shift ;;
    --census-gb) census_gb=$2; shift ;;
    --bench-records) bench_records=$2; shift ;;
    --require-records-per-s) require_rate=$2; shift ;;
    --skip-smoke) skip_smoke=1 ;;
    -h | --help) sed -n '2,24p' "$0"; exit 0 ;;
    *) echo "mm-preflight: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
bin=${bin:-${CARGO_TARGET_DIR:-$repo/target}/release/exchange-connectors}

failed=0
pass() { printf 'PASS  %-9s %s\n' "$1" "$2"; }
fail() { printf 'FAIL  %-9s %s\n' "$1" "$2"; failed=1; }

# time
if command -v chronyc >/dev/null 2>&1; then
  tracking=$(chronyc tracking 2>&1) || tracking=
  leap=$(sed -n 's/^Leap status *: *//p' <<<"$tracking")
  offset=$(sed -n 's/^System time *: *\([0-9.]*\) seconds.*/\1/p' <<<"$tracking")
  if [[ $leap == Normal && -n $offset ]] && awk -v o="$offset" 'BEGIN { exit !(o <= 0.1) }'; then
    pass time "chrony: leap status Normal, system time offset ${offset} s"
  else
    fail time "chrony: leap status '${leap:-?}', offset '${offset:-?}' s (need Normal and <= 0.1 s; see deploy/README.md)"
  fi
elif command -v timedatectl >/dev/null 2>&1; then
  synced=$(timedatectl show -p NTPSynchronized --value 2>/dev/null)
  if [[ $synced == yes ]]; then
    pass time "timedatectl: NTPSynchronized=yes (offset not reported; chrony gives it)"
  else
    fail time "timedatectl: NTPSynchronized=${synced:-unknown}; enable NTP (timedatectl set-ntp true) or install chrony"
  fi
else
  fail time "neither chronyc nor timedatectl found; install chrony"
fi

# disk
need_gb=$((instances * gb_per_instance + census_gb))
probe=$state_root
while [[ ! -d $probe && $probe != / ]]; do probe=$(dirname "$probe"); done
free_kb=$(df -Pk "$probe" 2>/dev/null | awk 'NR == 2 { print $4 }')
if [[ -n $free_kb ]]; then
  free_gb=$((free_kb / 1024 / 1024))
  if ((free_gb >= need_gb)); then
    pass disk "$free_gb GiB free under $probe, need $need_gb GiB ($instances x $gb_per_instance + $census_gb)"
  else
    fail disk "$free_gb GiB free under $probe, need $need_gb GiB ($instances x $gb_per_instance + $census_gb)"
  fi
else
  fail disk "cannot read free space of $probe"
fi

# fds
hard=$(ulimit -Hn)
file_max=$(cat /proc/sys/fs/file-max 2>/dev/null || echo unknown)
if [[ $hard != unlimited ]] && ((hard < 4096)); then
  fail fds "hard open-file limit $hard < 4096"
elif [[ $file_max != unknown ]] && ((file_max < 65536)); then
  fail fds "fs.file-max $file_max < 65536"
else
  pass fds "hard limit $hard, fs.file-max $file_max (unit sets LimitNOFILE=65536)"
fi

# python3
if version=$(python3 -c 'import sys; print("%d.%d" % sys.version_info[:2]); sys.exit(sys.version_info < (3, 9))' 2>/dev/null); then
  pass python3 "python3 $version"
else
  fail python3 "python3 >= 3.9 not found (got '${version:-none}')"
fi

# smoke
if ((skip_smoke)); then
  echo "SKIP  smoke     --skip-smoke"
elif [[ ! -x $repo/scripts/smoke.sh || ! -x $bin ]]; then
  fail smoke "need $repo/scripts/smoke.sh and $bin (pass --repo/--bin)"
elif out=$(cd "$repo" && ./scripts/smoke.sh "$bin" 2>&1); then
  pass smoke "$(tail -1 <<<"$out")"
else
  fail smoke "$(tail -3 <<<"$out" | tr '\n' ' ')"
fi

# wal-bench
if [[ ! -x $bin ]]; then
  fail wal-bench "$bin not found"
elif [[ ! -d $state_root || ! -w $state_root ]]; then
  fail wal-bench "$state_root missing or not writable by $(id -un); create it (mm-install.sh) and run as the service user"
else
  report=$("$bin" --venue kraken --symbol PF_XBTUSD wal-bench --dir "$state_root" \
    --records "$bench_records" --require-records-per-s "$require_rate" 2>/dev/null)
  rc=$?
  line=$(python3 -c '
import json, sys
try:
    r = json.loads(sys.stdin.readline())
except ValueError:
    sys.exit(0)
l = r["commit_latency_ms"]
print("%.0f records/s (need %s); commit p50/p99/max %.1f/%.1f/%.1f ms; %d+%d fsyncs" % (
    r["records_per_s"], sys.argv[1], l["p50"], l["p99"], l["max"], r["fsyncs"]["evidence"], r["fsyncs"]["core"]))
' "$require_rate" <<<"$report")
  if ((rc == 0)); then
    pass wal-bench "$line"
  else
    fail wal-bench "${line:-wal-bench failed (exit $rc)}"
  fi
fi

if ((failed)); then
  echo "preflight: FAILED"
  exit 1
fi
echo "preflight: all checks passed"
