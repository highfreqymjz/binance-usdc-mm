#!/usr/bin/env bash
# Operate the one market-making instance on HOST. Run on the operator host.
#
#   bash mm-deploy.sh start   HOST
#   bash mm-deploy.sh stop    HOST
#   bash mm-deploy.sh restart HOST
#   bash mm-deploy.sh status  HOST
#   bash mm-deploy.sh update  HOST OUT_DIR --toolchain VERSION [cross-build options]
#
# One fixed instance ("mm"): one Trader (mm-real@mm) and its independent
# Watchdog (mm-watchdog@mm). The operator provides only /etc/mm/mm.env
# (VENUE, SYMBOL, ENVIRONMENT=live and the API credentials, mode 0600,
# owner mm). Operation is continuous: no deadline, policy or approval file.
#
# start    first start generates the config from the venue (fresh instance,
#          inception now); a later start resumes the same WAL and state.
# stop     cancel every order, reduce the position to zero with reduce-only
#          orders, reconcile and exit. The Watchdog is stopped only after a
#          clean flat stop; otherwise it keeps protecting what is left.
# restart  stop, then start.
# update   cold upgrade: build and upload the release, stop, install and
#          switch, then start. Same persistent versions: the state resumes.
#          A changed model/snapshot/statistics version: the learning cache is
#          set aside and relearned. A changed Core state version: the stopped
#          (flat) instance directory is archived whole (WAL and accounting
#          kept) and a new instance starts with a new WAL.
# status   release, services, memory and the last stop report.
set -euo pipefail
usage() {
  sed -n '4,8p' "${BASH_SOURCE[0]}" | sed 's/^# *//' >&2
  exit 64
}
(( $# >= 2 )) || usage
operation=$1
host=$2
shift 2
[[ $host =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || exit 64
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

# The server-side operations, shared by every command.
read -r -d '' SERVER <<'SERVER_SH' || true
set -euo pipefail
instance=mm
env=/etc/mm/$instance.env
dir=/var/lib/mm/$instance
real=mm-real@$instance.service
watchdog=mm-watchdog@$instance.service
bin=/opt/mm/current/bin

as_mm() {
  sudo -n -u mm bash -c 'set -a; . "$1"; set +a; shift; exec "$@"' _ "$env" "$@"
}

# Hand a watchdog takeover back to the Trader. The emergency ledger is a
# verified continuation of the primary chain (the watchdog forked it after
# fencing the primary) carrying every protective action and open
# obligation. It becomes the Trader's WAL; the replaced primary segments are
# archived, never deleted. handback.json names the promoted ledger's last
# record: the Trader resumes it with the takeover halt latched, and only its
# first complete venue reconciliation clears what the takeover left.
# The handback is resumable. Its progress is in handback.pending
# (archive path and verified head), written atomically before anything
# moves. The emergency ledger stays whole until the promoted copy verifies
# and handback.json is durable, so an interruption at any step leaves either
# the watchdog's ledger intact (it is restarted on any failure) or a
# finished handback; running start again resumes from the marker.
handback_verify() {
  as_mm "$bin/exchange-connectors" --venue "$(set -a; . "$env"; echo "$VENUE")" \
      --environment live --symbol "$(set -a; . "$env"; echo "$SYMBOL")" \
      wal-verify --wal "$1" | python3 -I -c '
import json, sys
report = json.load(sys.stdin)
head = report["head_sequence"]
# "gap" is retention: segments before first_retained_segment were pruned
# behind a checkpoint. The chain is complete when a checkpoint verifies.
checkpoints = report.get("checkpoints") or []
retained = not report.get("gap") or any(isinstance(result, dict) and "Ok" in result
                                        for _, result in checkpoints)
if type(head) is not int or head <= 0 or report.get("torn_tail") or not retained:
    sys.exit("ledger is not a complete verified chain")
print(head)'
}

handback_fail() {
  echo "$1: the watchdog keeps protecting on $dir/emergency; run start again to resume" >&2
  systemctl start "$watchdog"
  exit 3
}

# The stopped watchdog's writer lease (authority.json, CLOCK_MONOTONIC)
# must have provably expired before the Trader acquires it; otherwise the
# Trader refuses to start and the watchdog takes over again. Every branch
# that ends a handback passes here.
handback_lease_expired() {
  python3 -I -c '
import json, sys, time
lease = json.load(open(sys.argv[1]))["lease"]
while time.clock_gettime_ns(time.CLOCK_MONOTONIC) <= lease["valid_until_ns"]:
    time.sleep(0.2)' "$dir/authority.json"
}

handback() {
  local stamp archive head promoted marker=$dir/handback.pending
  if systemctl is-active --quiet "$real"; then
    echo "a watchdog takeover is present while the Trader runs: not handing back" >&2
    exit 3
  fi
  systemctl stop "$watchdog"
  if [[ -f $marker && ! -e $dir/emergency/core.wal ]]; then
    # Interrupted after the emergency ledger was archived: the promoted
    # ledger and handback.json are already in place.
    [[ -f $dir/handback.json ]] || { echo "handback marker without its emergency ledger or handback.json: inspect $dir" >&2; exit 3; }
    archive=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["archive"])' "$marker")
    mv -- "$marker" "$archive/handback.pending"
    sync -f -- "$dir"
    handback_lease_expired
    return 0
  fi
  # The head is read from the emergency ledger itself on every attempt: a
  # failed attempt restarts the watchdog, which may append to it before
  # the resume, so a head kept in the marker could be stale.
  head=$(handback_verify "$dir/emergency/core.wal") || handback_fail "the emergency ledger does not verify"
  if [[ -f $marker ]]; then
    archive=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["archive"])' "$marker")
  else
    stamp=$(date -u +%Y%m%dT%H%M%SZ)
    archive=$dir/archive/handback-$stamp
  fi
  printf '{"archive":"%s","head":%s}\n' "$archive" "$head" >"$marker.new"
  chown mm:mm "$marker.new"
  sync -- "$marker.new"
  mv -f -- "$marker.new" "$marker"
  sync -f -- "$dir"
  install -d -o mm -g mm -m 0750 "$dir/archive" "$archive" "$archive/primary"
  # Primary segments leave for the archive (resumable: what is left moves).
  # Copies carry the .promoted suffix or sit in promoting/ until the whole
  # promoted ledger verifies; a resume after a partial promotion archives
  # those partial segments too and copies again from the intact emergency
  # ledger, so nothing is lost.
  find "$dir" -maxdepth 1 -name 'core.wal*' ! -name '*.promoted' -exec mv -t "$archive/primary" -- {} +
  sync -f -- "$archive/primary"
  # Copy, never move, the emergency ledger, and verify the copy.
  for segment in "$dir"/emergency/core.wal*; do
    [[ -e $segment ]] || continue
    install -o mm -g mm -m 0640 -- "$segment" "$dir/$(basename -- "$segment").promoted" \
      || handback_fail "copying $segment failed"
  done
  sync -f -- "$dir"
  install -d -o mm -g mm -m 0750 "$dir/promoting"
  for segment in "$dir"/core.wal*.promoted; do
    mv -f -- "$segment" "$dir/promoting/$(basename -- "${segment%.promoted}")"
  done
  promoted=$(handback_verify "$dir/promoting/core.wal") || handback_fail "the promoted copy does not verify"
  [[ $promoted == "$head" ]] || handback_fail "the promoted copy ends at $promoted, not $head"
  find "$dir/promoting" -maxdepth 1 -name 'core.wal*' -exec mv -t "$dir" -- {} +
  rmdir -- "$dir/promoting"
  sync -f -- "$dir"
  printf '{"schema":"mm-handback-v1","last_sequence":%s}\n' "$head" >"$dir/handback.json.new"
  chown mm:mm "$dir/handback.json.new"
  chmod 0640 "$dir/handback.json.new"
  sync -- "$dir/handback.json.new"
  mv -f -- "$dir/handback.json.new" "$dir/handback.json"
  sync -f -- "$dir"
  # Protection ownership moves only now: the promoted ledger is complete and
  # named. The emergency ledger is archived whole, then the marker leaves.
  mv -- "$dir/emergency" "$archive/emergency"
  mv -- "$marker" "$archive/handback.pending"
  sync -f -- "$dir"
  handback_lease_expired
  echo "watchdog takeover handed back at record $head; primary segments archived in $archive"
}

do_start() {
  [[ -f $env ]] || { echo "missing $env (VENUE, SYMBOL, ENVIRONMENT=live, credentials)" >&2; exit 78; }
  if [[ ! -f $dir/config.json ]]; then
    install -d -o mm -g mm -m 0750 "$dir"
    # shellcheck disable=SC1090
    symbol=$(set -a; . "$env"; echo "$SYMBOL")
    venue=$(set -a; . "$env"; echo "$VENUE")
    as_mm python3 -I "$bin/mm-mkconfig.py" --venue "$venue" --symbol "$symbol" --out "$dir"
  fi
  if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then
    handback
  fi
  # The Trader takes the writer lease before the watchdog starts. The
  # watchdog takes over the moment it sees an expired lease
  # (watchdog.rs: no grace), and every start begins with one: after a stop
  # or a handback nobody renews it. Started first, the watchdog won that
  # race while the Trader was still reading its WAL, and the Trader then
  # refused the watchdog's fresh lease (Tokyo, 2026-12-13 06:37:46 UTC).
  # The watchdog starts once the Trader holds a newer term, or once the
  # Trader has stopped, in which case it takes over and protects.
  local term
  term=$(lease_term)
  systemctl start "$real"
  while systemctl is-active --quiet "$real" && (( $(lease_term) <= term )); do
    sleep 0.2
  done
  systemctl start "$watchdog"
  systemctl --no-pager --lines=0 status "$real" "$watchdog" || true
}

# The writer lease's term (authority.json), 0 before the first lease and -1
# while a write in progress leaves the record unreadable (read again).
lease_term() {
  python3 -I -c '
import json, os, sys
if not os.path.exists(sys.argv[1]):
    print(0)
else:
    try:
        print(int(json.load(open(sys.argv[1]))["lease"]["term"]))
    except (ValueError, KeyError, TypeError):
        print(-1)' "$dir/authority.json"
}

unit_never_started() {
  local load active started
  load=$(systemctl show --property=LoadState --value "$1") || return 1
  [[ $load != not-found ]] || return 0
  [[ $load == loaded ]] || return 1
  active=$(systemctl show --property=ActiveState --value "$1") || return 1
  started=$(systemctl show --property=ExecMainStartTimestampMonotonic --value "$1") || return 1
  [[ $active == inactive && $started == 0 ]]
}

do_stop() {
  local invocation report active
  if [[ ! -e $dir && ! -L $dir ]] &&
     unit_never_started "$real" && unit_never_started "$watchdog"; then
    echo "no previous instance to stop"
    return 0
  fi
  invocation=$(systemctl show --property=InvocationID --value "$real")
  # An inactive unit has no InvocationID: its last run's identity is in the
  # journal (systemd stamps every record of a run with it). Without this an
  # instance already stopped clean and flat was refused as unclean and the
  # update stopped before switching (Tokyo, 2026-12-13).
  if [[ -z $invocation ]]; then
    invocation=$(journalctl -u "$real" -o json -n 50 --no-pager | python3 -I -c '
import json, sys
last = ""
for line in sys.stdin:
    record = json.loads(line)
    last = record.get("INVOCATION_ID") or record.get("_SYSTEMD_INVOCATION_ID") or last
print(last)')
  fi
  systemctl stop "$real"
  active=$(systemctl show --property=ActiveState --value "$real")
  report=$dir/report.json
  if [[ $active == inactive &&
        $invocation =~ ^[0-9a-f]{32}$ && $invocation != 00000000000000000000000000000000 &&
        -f $dir/report.invocation && $(<"$dir/report.invocation") == "$invocation" &&
        -f $report && ! -e $dir/emergency/core.wal ]] && python3 -I -c '
import json, sys
r = json.load(open(sys.argv[1]))
sys.exit(0 if r.get("clean_shutdown") is True and r.get("position") == 0 else 1)' "$report"; then
    systemctl stop "$watchdog"
    echo "stopped: flat and reconciled"
  elif [[ ( $active == inactive || $active == failed ) && -e $dir/emergency/core.wal ]] &&
       systemctl is-active --quiet "$watchdog"; then
    # The watchdog has taken over the stopped Trader and protects on its
    # own ledger: the instance is stopped, and the next start hands the
    # verified emergency ledger back (`handback`). A release from before the
    # stop receipt (report.invocation), or a Trader that failed and was taken
    # over, ends here.
    echo "stopped: the watchdog has taken over and keeps protecting; start hands back"
  else
    echo "stopped unclean or with inventory: the watchdog keeps protecting ($watchdog)" >&2
    [[ -f $report ]] && python3 -I -c 'import json,sys; r=json.load(open(sys.argv[1])); print({k: r.get(k) for k in ("clean_shutdown","position","halted")})' "$report" >&2
    exit 1
  fi
}

do_status() {
  readlink /opt/mm/current || true
  properties="Id,ActiveState,SubState,MainPID,Result,CPUUsageNSec,MemoryCurrent,MemoryPeak"
  systemctl show --property "$properties" "$real" "$watchdog" || true
  for f in report.json watchdog-report.json; do
    if [[ -f $dir/$f ]]; then
      python3 -I -c 'import json,sys; r=json.load(open(sys.argv[1])); print(sys.argv[2], {k: r.get(k) for k in ("clean_shutdown","position","halted","decisions","failures","peak_rss_bytes")})' "$dir/$f" "$f"
    fi
  done
  [[ -e $dir/emergency/core.wal ]] && echo "watchdog takeover present: $dir/emergency/core.wal"
  return 0
}

# Versions of the persistent formats of a binary, as one JSON line.
versions() {
  "$1" --venue binance --environment live --symbol VERSIONS versions 2>/dev/null || echo '{}'
}

# Install the uploaded release and handle persistent-format changes. The
# instance is stopped (flat) before this runs.
do_switch() {
  dest=$1
  old=$(versions "$bin/exchange-connectors")
  new=$(versions "$dest/bin/exchange-connectors")
  stamp=$(date -u +%Y%m%dT%H%M%SZ)
  change=$(python3 -I -c '
import json, sys
old, new = json.loads(sys.argv[1]), json.loads(sys.argv[2])
if not old or old.get("state") != new.get("state") or old.get("snapshot") != new.get("snapshot"):
    print("state")
elif any(old.get(k) != new.get(k) for k in ("model", "online_stats")):
    print("model")
else:
    print("same")' "$old" "$new")
  # A watchdog takeover is handed back by the new release's start; a Core
  # state version change would archive the ledger the watchdog protects on.
  if [[ $change == state && -e $dir/emergency/core.wal ]]; then
    echo "the Core state version changes while a watchdog takeover is present: not switching" >&2
    exit 3
  fi
  bash "$dest/bin/mm-release-install.sh" --release "$dest" --switch
  [[ -d $dir ]] || return 0
  case $change in
    state)
      install -d -m 0700 /var/lib/mm-retired
      mv -- "$dir" "/var/lib/mm-retired/$instance-$stamp"
      echo "Core state version changed: archived the instance to /var/lib/mm-retired/$instance-$stamp; a new instance starts with a new WAL"
      ;;
    model)
      if [[ -f $dir/model_lifecycle.json ]]; then
        install -d -o mm -g mm -m 0750 "$dir/archive"
        mv -- "$dir/model_lifecycle.json" "$dir/archive/model_lifecycle.$stamp.json"
      fi
      echo "model version changed: learning cache set aside; the model is relearned"
      ;;
    same) echo "persistent versions unchanged: the state resumes" ;;
  esac
}

operation=$1
shift
case $operation in
  start) do_start ;;
  stop) do_stop ;;
  restart) do_stop; do_start ;;
  status) do_status ;;
  # A takeover is handed back before the install, which runs with every mm
  # unit stopped: the watchdog stops only once the promoted ledger and
  # handback.json are durable, and start brings both units back on it.
  switch)
    do_stop
    if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then handback; fi
    do_switch "$1"
    do_start ;;
  *) exit 64 ;;
esac
SERVER_SH

server() {
  ssh -o BatchMode=yes "$host" "sudo -n bash -c $(printf '%q' "$SERVER") _ $(printf '%q ' "$@")"
}

case $operation in
  start|stop|restart|status)
    (( $# == 0 )) || usage
    server "$operation"
    ;;
  update)
    (( $# >= 2 )) || usage
    out=$1
    shift
    for arg in "$@"; do
      case $arg in --out|--deployed-commit|--deployed-build-key|-h|--help) echo "invalid build argument: $arg" >&2; exit 64;; esac
    done
    # Always a full release from this source: never old binaries under new scripts.
    release=$(bash "$here/mm-release-build.sh" --out "$out" "$@")
    [[ $release =~ ^[0-9a-f]{64}$ ]] || { echo 'invalid build result' >&2; exit 1; }
    dest=$(bash "$here/mm-release-upload.sh" "$out/$release" "$host")
    [[ $dest =~ ^/var/tmp/mm-upload\.[A-Za-z0-9]{10}/[0-9a-f]{64}$ && ${dest##*/} == "$release" ]] || exit 1
    server switch "$dest"
    ;;
  *) usage ;;
esac
