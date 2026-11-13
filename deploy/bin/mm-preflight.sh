#!/usr/bin/env bash
# Pre-launch checks of a server for the public shadow and census, one PASS/FAIL
# line each; exit 1 if any check fails.
#
# usage: mm-preflight.sh [--bin BIN] [--repo DIR] [--state-root /var/lib/mm]
#          [--instances 1] [--gb-per-instance 70] [--config FILE]... [--census-gb 2]
#          [--bench-records 100000] [--require-records-per-s 6400] [--skip-smoke]
#          [--user mm] [--prefix /opt/mm]
#
# Run it with sudo from the repository. As root it only reads system state and
# switches user: smoke runs as the user who called sudo (never a repository
# script as root), wal-bench as the service user --user, with the installed
# binary under --prefix when there is one. Without root both run as the caller.
#
#   time       chronyc tracking (leap status normal, |offset| <= 0.1 s) or, without
#              chrony, timedatectl NTPSynchronized=yes
#   disk       free space under --state-root >= instances x gb-per-instance + census-gb
#              (70 GB: one instance at the examples' in-place budgets and 32 GiB
#              archive caps, see deploy/README.md). With --config (once per
#              instance config.json) the per-instance need is that config's own
#              caps instead: maximum_core_wal_bytes + maximum_evidence_wal_bytes
#              + 2 x archive_retention.maximum_bytes + runlog.maximum_total_bytes,
#              rounded up to whole GiB; --instances/--gb-per-instance are then
#              ignored. --census-gb is the census's local retention (days kept on
#              the server x daily volume). Nothing is skipped: a cap missing
#              from a config fails the check.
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
configs=()
bench_records=100000
require_rate=6400
skip_smoke=0
user=mm
prefix=/opt/mm
while (($#)); do
  case $1 in
    --bin) bin=$2; shift ;;
    --repo) repo=$2; shift ;;
    --state-root) state_root=$2; shift ;;
    --instances) instances=$2; shift ;;
    --gb-per-instance) gb_per_instance=$2; shift ;;
    --census-gb) census_gb=$2; shift ;;
    --config) configs+=("$2"); shift ;;
    --bench-records) bench_records=$2; shift ;;
    --require-records-per-s) require_rate=$2; shift ;;
    --skip-smoke) skip_smoke=1 ;;
    --user) user=$2; shift ;;
    --prefix) prefix=$2; shift ;;
    -h | --help) sed -n '2,30p' "$0"; exit 0 ;;
    *) echo "mm-preflight: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
bin=${bin:-${CARGO_TARGET_DIR:-$repo/target}/release/exchange-connectors}

failed=0
pass() { printf 'PASS  %-9s %s\n' "$1" "$2"; }
fail() { printf 'FAIL  %-9s %s\n' "$1" "$2"; failed=1; }
# Run a command as another user (only ever called as root).
as_user() { # user command...
  local who=$1
  shift
  if command -v runuser >/dev/null 2>&1; then
    runuser -u "$who" -- "$@"
  else
    sudo -n -u "$who" -- "$@"
  fi
}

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
if ((${#configs[@]})); then
  # Each config's own steady-state ceiling (deploy/README.md section 11).
  if per=$(python3 -I - "${configs[@]}" <<'PY'
import json, sys
total = 0
for path in sys.argv[1:]:
    c = json.load(open(path))
    need = (int(c["maximum_core_wal_bytes"]) + int(c["maximum_evidence_wal_bytes"])
            + 2 * int(c["archive_retention"]["maximum_bytes"])
            + int(c["runlog"]["maximum_total_bytes"]))
    total += -(-need // (1 << 30))
print(total)
PY
  ); then
    instances_gb=$per
    basis="${#configs[@]} config(s): $per"
  else
    instances_gb=
    fail disk "cannot read the WAL, archive and runlog caps of ${configs[*]}"
  fi
else
  instances_gb=$((instances * gb_per_instance))
  basis="$instances x $gb_per_instance"
fi
need_gb=$(( ${instances_gb:-0} + census_gb ))
probe=$state_root
while [[ ! -d $probe && $probe != / ]]; do probe=$(dirname "$probe"); done
free_kb=$(df -Pk "$probe" 2>/dev/null | awk 'NR == 2 { print $4 }')
if [[ -z $instances_gb ]]; then
  :
elif [[ -n $free_kb ]]; then
  free_gb=$((free_kb / 1024 / 1024))
  if ((free_gb >= need_gb)); then
    pass disk "$free_gb GiB free under $probe, need $need_gb GiB ($basis + census $census_gb)"
  else
    fail disk "$free_gb GiB free under $probe, need $need_gb GiB ($basis + census $census_gb)"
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
elif ((EUID == 0)) && [[ -z ${SUDO_USER:-} || ${SUDO_USER:-} == root ]]; then
  # The smoke script belongs to whoever owns the checkout: never run it as root.
  fail smoke "not run as root: call this script through sudo from your own user, or pass --skip-smoke"
else
  if ((EUID == 0)); then
    out=$(cd "$repo" && as_user "$SUDO_USER" ./scripts/smoke.sh "$bin" 2>&1)
    rc=$?
    who=$SUDO_USER
  else
    out=$(cd "$repo" && ./scripts/smoke.sh "$bin" 2>&1)
    rc=$?
    who=$(id -un)
  fi
  if ((rc == 0)); then
    pass smoke "$(tail -1 <<<"$out") (as $who)"
  else
    fail smoke "as $who: $(tail -3 <<<"$out" | tr '\n' ' ')"
  fi
fi

# wal-bench: with the installed binary when there is one, as the user that
# will write the WALs.
bench_bin=$bin
if [[ -x $prefix/bin/exchange-connectors ]]; then
  bench_bin=$prefix/bin/exchange-connectors
fi
bench=("$bench_bin" --venue kraken --symbol PF_XBTUSD wal-bench --dir "$state_root"
  --records "$bench_records" --require-records-per-s "$require_rate")
if [[ ! -x $bench_bin ]]; then
  fail wal-bench "$bench_bin not found"
elif [[ ! -d $state_root ]]; then
  fail wal-bench "$state_root is missing; create it (mm-install.sh)"
elif ((EUID == 0)) && ! id -u "$user" >/dev/null 2>&1; then
  fail wal-bench "service user '$user' does not exist (see mm-install.sh)"
elif ((EUID != 0)) && [[ ! -w $state_root ]]; then
  fail wal-bench "$state_root is not writable by $(id -un); run this script through sudo"
else
  if ((EUID == 0)); then
    report=$(as_user "$user" "${bench[@]}" 2>/dev/null)
    rc=$?
    who=$user
  else
    report=$("${bench[@]}" 2>/dev/null)
    rc=$?
    who=$(id -un)
  fi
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
    pass wal-bench "$line (as $who)"
  else
    fail wal-bench "as $who: ${line:-wal-bench failed (exit $rc)}"
  fi
fi

if ((failed)); then
  echo "preflight: FAILED"
  exit 1
fi
echo "preflight: all checks passed"
