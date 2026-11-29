#!/usr/bin/env bash
# Pre-launch checks of a server for the shadow service, one PASS/FAIL
# line each; exit 1 if any check fails.
#
# usage: mm-preflight.sh --required-free-gb N
#          [--bin BIN] [--repo DIR] [--state-root /var/lib/mm]
#          [--user mm] [--prefix /opt/mm]
#
# Run through sudo to test state-directory writes as the service user.
# Without root the write check runs as the caller.
#
#   time       chronyc tracking (leap status normal, |offset| <= 0.1 s) or, without
#              chrony, timedatectl NTPSynchronized=yes
#   disk       free space under --state-root >= required-free-gb;
#              size the reserve for checkpoint writes and consumer lag
#   fds        hard open-file limit >= 4096 and fs.file-max >= 65536 (the unit sets
#              LimitNOFILE=65536)
#   python3    >= 3.9 (mm-mkconfig, mm-report, the wrappers)
#   binaries   BIN starts on this host (--help, no network)
#   state      create, sync and remove a temporary file under --state-root
set -uo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
bin=
state_root=/var/lib/mm
required_free_gb=
user=mm
prefix=/opt/mm
while (($#)); do
  if [[ $1 != -h && $1 != --help && $# -lt 2 ]]; then
    echo "mm-preflight: missing value for $1" >&2
    exit 64
  fi
  case $1 in
    --bin) bin=$2; shift ;;
    --repo) repo=$2; shift ;;
    --state-root) state_root=$2; shift ;;
    --required-free-gb) required_free_gb=${2:-}; shift ;;
    --user) user=$2; shift ;;
    --prefix) prefix=$2; shift ;;
    -h | --help) sed -n '2,/^set /{ /^set /!p; }' "$0"; exit 0 ;;
    *) echo "mm-preflight: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
if [[ ! $required_free_gb =~ ^[1-9][0-9]*$ ]]; then
  echo "mm-preflight: --required-free-gb requires a positive integer in GiB" >&2
  exit 64
fi
if [[ -z $bin ]]; then
  bin=$prefix/current/bin/exchange-connectors
  [[ -x $bin ]] || bin=${CARGO_TARGET_DIR:-$repo/target}/release/exchange-connectors
fi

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
need_gb=$required_free_gb
probe=$state_root
while [[ ! -d $probe && $probe != / ]]; do probe=$(dirname "$probe"); done
free_kb=$(df -Pk "$probe" 2>/dev/null | awk 'NR == 2 { print $4 }')
if [[ -n $free_kb ]]; then
  free_gb=$((free_kb / 1024 / 1024))
  if python3 -I -c 'import sys; sys.exit(int(sys.argv[1]) < int(sys.argv[2]))' "$free_gb" "$need_gb"; then
    pass disk "$free_gb GiB free under $probe, need $need_gb GiB"
  else
    fail disk "$free_gb GiB free under $probe, need $need_gb GiB"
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

if "$bin" --help >/dev/null 2>&1; then
  pass binaries "$bin starts"
else
  fail binaries "$bin could not start"
fi

# Probe the same filesystem and user as the service.
probe_file=(python3 -c '
import os
import sys
import tempfile

with tempfile.NamedTemporaryFile(prefix=".mm-preflight-", dir=sys.argv[1]) as probe:
    probe.write(b"mm-preflight")
    probe.flush()
    os.fsync(probe.fileno())
' "$state_root")
if [[ ! -d $state_root ]]; then
  fail state "$state_root is missing; provision the service state directory"
elif ((EUID == 0)); then
  if id -u "$user" >/dev/null 2>&1 && as_user "$user" "${probe_file[@]}"; then
    pass state "$state_root is writable by $user"
  else
    fail state "could not write and sync a temporary file under $state_root as $user"
  fi
elif "${probe_file[@]}"; then
  pass state "$state_root is writable by $(id -un)"
else
  fail state "could not write and sync a temporary file under $state_root as $(id -un)"
fi

if ((failed)); then
  echo "preflight: FAILED"
  exit 1
fi
echo "preflight: all checks passed"
