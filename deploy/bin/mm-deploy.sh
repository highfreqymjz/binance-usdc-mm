#!/usr/bin/env bash
# Operate the one market-making instance on HOST. Run on the operator host.
#
#   bash mm-deploy.sh install HOST
#   bash mm-deploy.sh start   HOST
#   bash mm-deploy.sh status  HOST
#   bash mm-deploy.sh stop    HOST
#   bash mm-deploy.sh upgrade-watchdog HOST
#   bash mm-deploy.sh retire  HOST
#
# install prepares the host once. Only start builds and launches the Trader.
# upgrade-watchdog puts a new release under a watchdog that holds an
# unfinished takeover; it never hands back and never starts the Trader.
# retire sets a stopped instance aside whose account ends in a certified flat
# stop. The next start initializes a new account. Nothing is deleted.
#
# Every operation except status runs to its end on HOST even if this
# connection drops: its output is also appended to /var/log/mm-deploy-mm.log
# there. After a dropped connection run status, then the same operation again.
set -euo pipefail
usage() {
  sed -n '4,9p' "${BASH_SOURCE[0]}" | sed 's/^# *//' >&2
  exit 64
}
(( $# == 2 )) || usage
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
predecessor=$dir.stream-cut.json
real=mm-real@$instance.service
watchdog=mm-watchdog@$instance.service
bin=/opt/mm/current/bin

# An operation that changes the instance must not depend on the operator's
# connection. Without this, the first write after the connection closed
# killed the flow (SIGPIPE) wherever it stood, possibly before the exit
# handler restarted the watchdog. Output goes through relays that outlive the
# connection: each appends to a log on this host and forwards to the operator
# for as long as somebody is listening.
log=/var/log/mm-deploy-$instance.log
if [[ $1 != status ]]; then
  trap '' PIPE
  relay='
import os, signal, sys
for number in (signal.SIGPIPE, signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    signal.signal(number, signal.SIG_IGN)
def put(fd, data):
    while data:
        data = data[os.write(fd, data):]
try:
    log = os.open(sys.argv[1], os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW, 0o600)
except OSError:
    log = None
listening = True
while True:
    chunk = os.read(0, 65536)
    if not chunk:
        break
    if log is not None:
        try:
            put(log, chunk)
        except OSError:
            log = None
    if listening:
        try:
            put(1, chunk)
        except OSError:
            listening = False
'
  exec 7>&1 8>&2
  exec > >(exec python3 -I -c "$relay" "$log" >&7 7>&- 8>&-)
  exec 2> >(exec python3 -I -c "$relay" "$log" >&8 7>&- 8>&-)
  exec 7>&- 8>&-
  echo "== $(date -u +%Y-%m-%dT%H:%M:%SZ) mm-deploy $1 on $(hostname) (log: $log)" >&2
  # Serialize maintenance (including handback) on the target. Only the Rust
  # authority grants a send permit. This lock just excludes another operator.
  exec 9>/run/lock/mm-deploy-$instance.lock
  flock -n 9 || {
    echo "another mm operation is in progress on this host (one whose operator lost the connection still runs to its end): follow $log or run status, then repeat" >&2
    exit 75
  }
fi
protect_on_exit=0
# Set only while a watchdog switch is unconfirmed: the release to go back to
# and the published installer that repoints current.
rollback_release=
rollback_installer=
restore_protection() {
  local rc=$?
  trap - EXIT
  # Restoring protection is not interruptible.
  trap '' HUP INT TERM
  if [[ -n $rollback_release ]]; then
    echo "watchdog switch not confirmed; going back to releases/$rollback_release" >&2 || true
    systemctl stop "$watchdog" || echo "could not stop the unconfirmed watchdog" >&2 || true
    bash "$rollback_installer" takeover-activate "$rollback_release" >&2 ||
      echo "could not repoint current to releases/$rollback_release; it names $(readlink /opt/mm/current)" >&2 || true
    protect_on_exit=1
  fi
  if (( protect_on_exit )); then
    echo "operation interrupted or refused; requesting independent watchdog" >&2 || true
    systemctl start "$watchdog" || { echo "watchdog start failed: no watchdog is running; run status" >&2 || true; exit 3; }
    echo "watchdog requested on $(readlink /opt/mm/current); run status to see it renew" >&2 || true
  fi
  exit "$rc"
}
trap restore_protection EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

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
# finished handback; running stop again resumes from the marker.
record_bound() {
  python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["maximum_record_bytes"])' "$dir/config.json"
}

# The contract this instance trades. mm.env may already name the next one.
instance_symbol() {
  python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["binding"]["contract"]["identity"]["instrument"])' "$dir/config.json"
}

ledger_report() {
  as_mm "$bin/exchange-connectors" --venue "$(as_mm printenv VENUE)" \
      --environment live --symbol "$(instance_symbol)" \
      --maximum-bytes "$(record_bound)" wal-verify --wal "$1" "${@:2}"
}

handback_verify() {
  ledger_report "$@" | python3 -I -c '
import json, sys
report = json.load(sys.stdin)
head = report["head_sequence"]
if type(head) is not int or head <= 0:
    sys.exit("invalid account ledger sequence")
digest = report["head_sha256"]
if not isinstance(digest, str) or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
    sys.exit("invalid ledger head digest")
print(head, digest)'
}

verify_marker() {
  [[ -f $dir/handback.json && ! -L $dir/handback.json ]] &&
    printf '{"sequence":%s,"chain_sha256":"%s"}\n' "${1%% *}" "${1#* }" | cmp -s - "$dir/handback.json" ||
    handback_fail "handback marker differs from the promoted WAL"
}

handback_fail() {
  echo "$1: handback incomplete; the watchdog is restarted and keeps its ledger. Run stop again to resume. If the watchdog's release can never certify this ledger, put a fixed release under it with upgrade-watchdog first" >&2
  exit 3
}

# Release the shared lock before sleeping. Neither a torn read nor a
# previous boot's later monotonic sample can serve as a lease receipt.
start_primary() {
  confirm_writer "$real" primary "$1"
}

# confirm_writer UNIT primary|watchdog start|verify
# Start the unit if asked, then observe its own lease writes after this
# request. The primary must have let the previous lease expire first. A
# watchdog resuming its emergency ledger takes the expired term itself, then
# loads the ledger and reclaims the term: one write proves only the first
# step, so two distinct writes are required of it.
# Exit 1: the unit failed or the lease is unusable. Watchdog only, exit 4:
# still active when the unit's start budget ran out, no renewal seen yet;
# exit 5: it ended by itself with a successful result.
confirm_writer() {
  python3 -I - "$dir/config.json" "$1" "$3" "$2" <<'PY_LEASE'
import fcntl, hashlib, json, os, subprocess, sys, time
config, unit, action, role = sys.argv[1:]
execution = json.load(open(config))["execution"]
owner = execution["owner"] + ("/watchdog" if role == "watchdog" else "")
required = 2 if role == "watchdog" else 1
clock = time.monotonic_ns
def leave(code, message):
    print(message, file=sys.stderr)
    sys.exit(code)
def systemd(*args):
    data = json.loads(subprocess.check_output(["busctl", "--json=short", *args]))["data"]
    return data[0] if isinstance(data, list) else data
# The unit's own start timeout, including its manager default. The lease
# duration governs fencing only, not the time needed to authenticate the WAL.
manager = "org.freedesktop.systemd1"
path = systemd("call", manager, "/org/freedesktop/systemd1", manager + ".Manager", "LoadUnit", "s", unit)
timeout = systemd("get-property", manager, path, manager + ".Service", "TimeoutStartUSec")
if not 0 < timeout < 2**64 - 1:
    sys.exit("a finite systemd start timeout is required")
def read_lease():
    try:
        source = open(execution["authority"], "rb")
    except FileNotFoundError:
        if os.path.lexists(os.path.join(os.path.dirname(config), "core.wal")):
            sys.exit("existing ledger has no authority")
        return None
    with source:
        fcntl.flock(source, fcntl.LOCK_SH | fcntl.LOCK_NB)
        locked = os.fstat(source.fileno())
        if not os.path.samestat(locked, os.stat(execution["authority"], follow_symlinks=False)):
            raise BlockingIOError("lease replaced")
        if locked.st_nlink != 1:
            sys.exit("aliased authority")
        record = json.load(source)
    lease = record["lease"]
    encoded = json.dumps(lease, ensure_ascii=False, separators=(",", ":")).encode()
    if record["hash"] != hashlib.sha256(encoded).hexdigest() or lease["epoch"] != execution["clock_epoch"]:
        sys.exit("invalid authority hash or epoch")
    if lease["last_lower_ns"] > clock():
        sys.exit("fencing clock regressed; cannot establish lease expiry")
    return lease
def active(field="ActiveState"):
    return subprocess.check_output(["systemctl", "show", "--value", "-p", field, unit], text=True).strip()
def wait_for(mode, since):
    deadline = since + timeout * 1000
    writes = set()
    while clock() < deadline:
        try:
            lease = read_lease()
            if mode == "expired":
                if lease is None or lease["valid_until_ns"] <= clock():
                    return
            elif (lease and lease["owner"] == owner and lease["term"] > 0
                  and since <= lease["last_lower_ns"] and clock() < lease["valid_until_ns"]):
                writes.add((lease["term"], lease["last_lower_ns"]))
                if len(writes) >= required:
                    return
        except (BlockingIOError, json.JSONDecodeError):
            pass
        if mode == "held" and active() != "active":
            if role == "watchdog" and active() == "inactive" and active("Result") == "success":
                leave(5, unit + " ended by itself with a successful result before a lease renewal was seen")
            sys.exit(unit + " stopped before confirming its writer lease")
        time.sleep(0.2)
    if mode == "held" and role == "watchdog":
        leave(4, unit + " is active but no lease renewal was seen within its systemd start budget")
    sys.exit("systemd startup budget expired waiting for " + mode + " lease")
state = active()
if state in ("inactive", "failed") and action == "start":
    if role == "primary":
        wait_for("expired", clock())
    since = clock()
    subprocess.run(["systemctl", "start", unit], check=True)
elif state == "active":
    # A repeated start must observe renewal, not a term change. The
    # previous instance's unexpired lease cannot satisfy this check.
    since = clock()
else:
    sys.exit(unit + " changing state: " + state)
wait_for("held", since)
PY_LEASE
}

# The release whose exchange-connectors each process of a unit really
# executes, one id per line. The launcher starts the binary by its resolved
# path, so this is independent of where current points now.
running_release() {
  python3 -I - "$1" <<'PY_RUNNING'
import os, pathlib, re, sys
found = set()
for process in pathlib.Path("/proc").iterdir():
    if not process.name.isdecimal():
        continue
    try:
        groups = [part for line in (process / "cgroup").read_text().splitlines()
                  for part in line.split(":", 2)[-1].split("/")]
        if sys.argv[1] in groups:
            match = re.fullmatch("/opt/mm/releases/([0-9a-f]{64})/bin/exchange-connectors", os.readlink(process / "exe"))
            if match:
                found.add(match.group(1))
    except OSError:
        continue
print("\n".join(sorted(found)))
PY_RUNNING
}

# Put the uploaded release under a watchdog that holds an unfinished
# takeover. Everything is checked and the release directory published while
# the running watchdog still protects; the time without one is its own stop,
# one symlink replacement and the start. No handback, no Trader, no deletion:
# the previous release stays where it is as the way back.
do_upgrade_watchdog() {
  local upload=$1 id=${1##*/} previous target installer running rc=0
  [[ ! -L $dir && ! -L $dir/config.json && -f $dir/config.json ]] || { echo "no initialized instance" >&2; exit 78; }
  [[ -L /opt/mm/current ]] || { echo "no installed release: use start" >&2; exit 78; }
  previous=$(realpath -e /opt/mm/current)
  [[ $previous =~ ^/opt/mm/releases/[0-9a-f]{64}$ ]] || exit 78
  target=/opt/mm/releases/$id
  bash "$upload/bin/mm-release-install.sh" takeover-stage
  # From here use the published, root-owned copy: the upload may disappear
  # with the operator's connection.
  installer=$target/bin/mm-release-install.sh
  running=$(running_release "$watchdog")
  if [[ $previous == "$target" && $running == "$id" ]] && systemctl is-active --quiet "$watchdog"; then
    echo "watchdog already runs releases/$id; nothing switched"
    do_status
    return 0
  fi
  echo "switching the watchdog from ${previous#/opt/mm/} to releases/$id; the previous release stays for rollback"
  protect_on_exit=1
  if [[ $previous != "$target" ]]; then
    rollback_installer=$installer
    rollback_release=${previous##*/}
  fi
  systemctl stop "$watchdog"
  bash "$installer" takeover-activate "$id"
  confirm_writer "$watchdog" watchdog start || rc=$?
  running=$(running_release "$watchdog")
  if (( rc == 5 )); then
    # A clean end by itself is not a failure of the new release: no way back
    # is taken. The exit handler requests the watchdog again.
    rollback_release=
    echo "the watchdog on releases/$id ended by itself; it is requested again. Run status, then stop" >&2
    exit 5
  fi
  if (( rc == 4 )) && [[ $running == "$id" ]]; then
    # It protects on the new release and may still be loading its ledger.
    # Stopping a live watchdog to start another proves nothing.
    rollback_release=
    protect_on_exit=0
    echo "the watchdog runs releases/$id but its lease renewal is not confirmed yet: run status until it renews, then stop. Previous release kept: $previous" >&2
    exit 4
  fi
  if (( rc != 0 )) || [[ $running != "$id" ]]; then
    echo "the watchdog did not come up on releases/$id (running: ${running:-nothing})" >&2
    exit 1
  fi
  rollback_release=
  protect_on_exit=0
  echo "watchdog upgraded: it runs releases/$id and renews its lease. Nothing was handed back and no Trader was started; run stop when status shows it reconciled. Previous release kept: $previous"
  do_status
}

handback() {
  local active archive head identity promoted backup staging partial marker=$dir/handback.pending
  active=$(systemctl show --value -p ActiveState "$real")
  if [[ $active != inactive && $active != failed ]]; then
    echo "a watchdog takeover is present while the Trader runs: not handing back" >&2
    exit 3
  fi
  systemctl stop "$watchdog"
  if [[ -f $marker ]]; then
    archive=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["archive"])' "$marker")
    [[ $archive == "$dir/archive/handback-"* && $archive == "$(realpath -e -- "$archive")" &&
       ${archive##*/} =~ ^handback-[a-zA-Z0-9]+$ ]] || handback_fail "invalid handback archive"
  fi
  if [[ -f $marker && ! -e $dir/emergency/core.wal ]]; then
    # Interrupted after the emergency ledger was archived: the promoted
    # ledger and handback.json are already in place.
    [[ -f $dir/handback.json ]] || { echo "handback marker without its emergency ledger or handback.json: inspect $dir" >&2; exit 3; }
    identity=$(handback_verify "$archive/emergency/core.wal" --require-clean-stop)
    promoted=$(handback_verify "$dir/core.wal" --require-clean-stop)
    [[ $identity == "$promoted" ]] || handback_fail "archived and promoted ledgers differ"
    verify_marker "$promoted"
    mv -- "$marker" "$archive/handback.pending"
    sync -f -- "$dir"
    return 0
  fi
  # The head is read from the emergency ledger itself on every attempt: a
  # failed attempt restarts the watchdog, which may append to it before
  # the resume, so a head kept in the marker could be stale.
  identity=$(handback_verify "$dir/emergency/core.wal" --require-clean-stop) || handback_fail "the emergency ledger does not verify"
  head=${identity%% *}
  if [[ ! -f $marker || -e $archive/emergency ]]; then
    install -d -o mm -g mm -m 0750 "$dir/archive"
    archive=$(mktemp -d "$dir/archive/handback-XXXXXXXXXX")
    chown mm:mm "$archive"
  fi
  partial=$(mktemp "$dir/.pending-XXXXXXXXXX")
  printf '{"archive":"%s","head":%s}\n' "$archive" "$head" >"$partial"
  chown mm:mm "$partial"
  sync -- "$partial"
  mv -f -- "$partial" "$marker"
  sync -f -- "$dir"
  # Never reuse staged files: the emergency writer may have advanced
  # and reclaimed segments since a previous attempt. Keep every displaced
  # primary (including partial promotions) in a distinct archive directory.
  staging=$(mktemp -d "$dir/promoting-XXXXXXXXXX")
  chown mm:mm "$staging"
  install -o mm -g mm -m 0640 -- "$dir/emergency/core.wal" "$staging/core.wal"
  sync -f -- "$staging"
  promoted=$(handback_verify "$staging/core.wal" --require-clean-stop) || handback_fail "the promoted copy does not verify"
  [[ $promoted == "$identity" ]] || handback_fail "the WAL sequence or chain hash changed"
  backup=$(mktemp -d "$archive/primary-XXXXXXXXXX")
  find "$dir" -maxdepth 1 -name 'core.wal*' -exec mv -t "$backup" -- {} +
  sync -f -- "$backup"
  find "$staging" -maxdepth 1 -name 'core.wal*' -exec mv -t "$dir" -- {} +
  rmdir -- "$staging"
  sync -f -- "$dir"
  promoted=$(handback_verify "$dir/core.wal" --require-clean-stop) || handback_fail "published ledger does not verify"
  [[ $promoted == "$identity" ]] || handback_fail "published WAL differs from emergency ledger"
  partial=$(mktemp "$dir/.handback-XXXXXXXXXX")
  printf '{"sequence":%s,"chain_sha256":"%s"}\n' "$head" "${identity#* }" >"$partial"
  chown mm:mm "$partial"
  chmod 0640 "$partial"
  sync -- "$partial"
  mv -f -- "$partial" "$dir/handback.json"
  sync -f -- "$dir"
  verify_marker "$promoted"
  # Protection ownership moves only now: the promoted ledger is complete and
  # named. The emergency ledger is archived whole, then the marker leaves.
  mv -T -- "$dir/emergency" "$archive/emergency"
  sync -f -- "$dir"
  mv -- "$marker" "$archive/handback.pending"
  sync -f -- "$dir"
  echo "watchdog takeover handed back at record $head; primary segments archived in $archive"
}

check_env() {
  [[ -f $env && ! -L $env && $(stat -c %U:%G:%a "$env") == mm:mm:600 ]] || { echo "require regular $env owned by mm:mm with mode 0600" >&2; exit 78; }
}

do_start() {
  if [[ ! -f $dir/config.json ]]; then
    # No instance directory at all is a new instance, whatever ran before
    # under these unit names: retire moved the former one aside whole.
    [[ ! -L $dir && ! -L $dir/config.json ]] &&
      { [[ ! -e $dir ]] || { unit_never_started "$real" && unit_never_started "$watchdog"; }; } ||
      { echo "missing config on an existing instance" >&2; exit 78; }
    install -d -o mm -g mm -m 0750 "$dir"
    local -a carry=()
    if [[ -e $predecessor || -L $predecessor ]]; then
      [[ -f $predecessor && ! -L $predecessor && $(stat -c %U:%a "$predecessor") == root:600 ]] || exit 78
      carry=(--predecessor "$(<"$predecessor")")
    fi
    as_mm python3 -I "$bin/mm-mkconfig.py" "${carry[@]}" \
      --venue "$(as_mm printenv VENUE)" --symbol "$(as_mm printenv SYMBOL)" --out "$dir"
  fi
  # Config publication is durable. Never reapply the cut on WAL restart.
  if [[ -f $predecessor ]]; then
    mv -T -- "$predecessor" "$dir/stream-predecessor.json"
    sync -f -- "$dir"
  fi
  protect_on_exit=1
  start_primary start
  systemctl start "$watchdog"
  # Observe an actual renewal with protection online. Never restart on failure.
  start_primary verify
  systemctl is-active --quiet "$watchdog"
  systemctl is-active --quiet "$real"
  protect_on_exit=0
  do_status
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
  [[ -f $dir/config.json ]] || { echo "no initialized instance" >&2; exit 78; }
  protect_on_exit=1
  invocation=$(systemctl show --property=InvocationID --value "$real")
  # An inactive unit has no InvocationID: its last run's identity is in the
  # journal (systemd stamps every record of a run with it). Without this an
  # instance already stopped clean and flat was refused as unclean and the
  # switch could not proceed.
  if [[ -z $invocation || $invocation == 00000000000000000000000000000000 ]]; then
    invocation=$(journalctl -u "$real" -o json -n 1 --no-pager | python3 -I -c '
import json, sys
last = ""
for line in sys.stdin:
    record = json.loads(line)
    last = record.get("INVOCATION_ID") or record.get("_SYSTEMD_INVOCATION_ID") or ""
print(last)')
  fi
  systemctl stop "$real"
  active=$(systemctl show --property=ActiveState --value "$real")
  report=$dir/report.json
  if [[ $active == inactive && ! -e $dir/handback.pending && ! -e $dir/handback.json &&
        $invocation =~ ^[0-9a-f]{32}$ && $invocation != 00000000000000000000000000000000 &&
        -f $dir/report.invocation && $(<"$dir/report.invocation") == "$invocation" &&
        -f $report && ! -e $dir/emergency/core.wal ]] && python3 -I -c '
import json, sys
r = json.load(open(sys.argv[1]))
sys.exit(0 if r.get("clean_shutdown") is True and r.get("position") == 0 else 1)' "$report"; then
    systemctl stop "$watchdog"
    if [[ -e $dir/emergency/core.wal ]]; then
      handback
    else
      handback_verify "$dir/core.wal" --require-clean-stop >/dev/null
    fi
    protect_on_exit=0
    echo "stopped: flat and reconciled"
  elif [[ ( $active == inactive || $active == failed ) && ( -e $dir/emergency/core.wal || -f $dir/handback.pending ) ]]; then
    handback
    protect_on_exit=0
    echo "stopped: watchdog certified a clean stop and handed back the ledger"
  elif [[ ( $active == inactive || $active == failed ) && -f $dir/handback.json ]]; then
    # A previous stop finished handback but no Trader has consumed it yet.
    systemctl stop "$watchdog"
    if [[ -e $dir/emergency/core.wal ]]; then
      handback
    else
      local promoted
      promoted=$(handback_verify "$dir/core.wal" --require-clean-stop) || handback_fail "invalid promoted ledger"
      verify_marker "$promoted"
    fi
    protect_on_exit=0
  else
    echo "stop not certified flat; requesting independent protection ($watchdog). Once status shows the watchdog took over and reconciled, run stop again to hand back" >&2
    [[ -f $report ]] && python3 -I -c 'import json,sys; r=json.load(open(sys.argv[1])); print({k: r.get(k) for k in ("clean_shutdown","position","halted")})' "$report" >&2
    exit 1
  fi
}

do_retire() {
  local unit active retired
  [[ -d $dir && ! -L $dir && -f $dir/config.json && ! -L $dir/config.json ]] ||
    { echo "no initialized instance" >&2; exit 78; }
  for unit in "$real" "$watchdog"; do
    active=$(systemctl show --property=ActiveState --value "$unit")
    [[ $active == inactive ]] || { echo "$unit is $active; run stop first" >&2; exit 3; }
  done
  [[ -f $dir/core.wal && ! -L $dir/core.wal && ! -e $dir/emergency/core.wal && ! -e $dir/handback.pending ]] ||
    { echo "finish stop before retiring" >&2; exit 3; }
  # The account itself must end in a certified stop: flat, no order, no
  # unresolved command. A report file or an operator's belief is not that.
  local report staging
  report=$(ledger_report "$dir/core.wal" --require-clean-stop) ||
    { echo "the account does not end in a certified flat stop; instance retained" >&2; exit 3; }
  python3 -I -c '
import json, sys
r = json.load(sys.stdin)
if r["certified_stop"] is not True or not r.get("stream_cut", {}).get("limit"):
    sys.exit("verified connection counters required before retirement")' <<<"$report"
  retired=/var/lib/mm/retired-$instance-$(date -u +%Y%m%dT%H%M%SZ)
  [[ ! -e $retired && ! -L $retired ]] || exit 78
  # Publish before moving the old account. If interrupted while it still
  # exists, the WAL remains authoritative and the next retire recuts it.
  staging=$(mktemp "$predecessor.XXXXXXXX")
  printf '%s\n' "$report" >"$staging"
  sync -- "$staging"
  mv -T -- "$staging" "$predecessor"
  sync -f -- /var/lib/mm
  mv -T -- "$dir" "$retired"
  sync -f -- /var/lib/mm
  echo "retired to $retired; the next start initializes a new account"
}

clear_learning() {
  # A clean stop has no remaining execution duties. Only disposable model
  # files are removed. Never glob the ledger, authority or accounting logs.
  sudo -n -u mm python3 -I - "$dir" <<'PYCACHE'
import os, pathlib, re, sys
root = pathlib.Path(sys.argv[1])
for file in root.iterdir():
    if re.fullmatch(r"model_lifecycle\.json(?:\.partial)?", file.name):
        if file.is_file() and not file.is_symlink():
            file.unlink()
fd = os.open(root, os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    os.fsync(fd)
finally:
    os.close(fd)
PYCACHE
}

do_status() {
  sudo -n -u mm python3 -I - "$dir" "$real" "$watchdog" <<'PYSTATUS'
import json, os, pathlib, re, subprocess, sys, time
root, real, guard = sys.argv[1:]
def processes(unit):
    """Every process in the unit's cgroup with the file it really executes."""
    found = []
    for process in pathlib.Path("/proc").iterdir():
        if not process.name.isdecimal():
            continue
        try:
            groups = [part for line in (process/"cgroup").read_text().splitlines()
                      for part in line.split(":",2)[-1].split("/")]
            if unit not in groups:
                continue
            try:
                executable = os.readlink(process/"exe")
            except OSError:
                executable = None
            found.append({"pid":int(process.name),"exe":executable})
        except OSError:
            continue
    return sorted(found,key=lambda item:item["pid"])
def show(unit):
    fields = "ActiveState,SubState,MainPID,InvocationID,Result,MemoryCurrent,CPUUsageNSec"
    lines = subprocess.check_output(["systemctl","show","-p",fields,unit], text=True)
    return dict(line.split("=",1) for line in lines.splitlines())
def pick(data, names):
    return {key:data.get(key) for key in names.split()}
def emit(label, data):
    print(label, json.dumps(data,ensure_ascii=False,separators=(",",":")))
if not pathlib.Path("/opt/mm/current").is_symlink():
    sys.exit("no installed release; run start")
release = pathlib.Path("/opt/mm/current").resolve(strict=True)
emit("installed_git",json.loads((release/"manifest.json").read_bytes())["source_commit"])
emit("installed_release",release.name)
differing = []
for unit, folder, emergency in [(real,pathlib.Path(root),False),(guard,pathlib.Path(root)/"emergency",True)]:
    before = show(unit)
    emit(unit,before)
    # What the unit executes was fixed when it started. It follows a later
    # change of the installed release only after a restart.
    members = processes(unit)
    running = sorted({match.group(1) for item in members if item["exe"] for match in
                      [re.fullmatch(r"/opt/mm/releases/([0-9a-f]{64})/bin/exchange-connectors(?: \(deleted\))?",item["exe"])] if match})
    emit(unit+" processes",members)
    emit(unit+" running_release",running)
    if running and running != [release.name]:
        differing.append(unit)
    elif members and not running:
        print(unit+": executable of its processes not identified (see processes)")
    if before["ActiveState"] != "active":
        continue
    try:
        with (folder/"status.json").open("rb") as stream:
            stamp = os.fstat(stream.fileno()).st_mtime_ns
            doc = json.load(stream)
    except (OSError,ValueError):
        emit("snapshot","unavailable")
        continue
    runtime = doc.get("runtime") or {}
    after = show(unit)
    token = before.get("InvocationID")
    if (not token or not token.strip("0") or after["ActiveState"] != "active"
        or after["InvocationID"] != token or runtime.get("invocation_id") != token
        or runtime.get("emergency_only") is not emergency):
        emit("snapshot","no matching writer")
        continue
    emit("last_snapshot_age_ns",time.time_ns()-stamp)
    emit("live",pick(doc,"identity semantic phase sequence snapshot_ns clock_ns position active_orders pending_commands unknown_commands missing_fees public_age_ns book_valid market_degraded deadman_armed halt_reasons recovery_issues health_remaining_ns model_fault model_unavailable model_epoch feed_blocker"))
    emit("protection",pick(runtime,"watchdog_check retained_wal_bytes shed_records runlog_dropped_records"))
    op = runtime.get("operating") or {}
    emit("running_git",(op.get("service_identity") or {}).get("source_commit"))
    emit("economics",pick(op,"sequence as_of_ns account quote"))
    emit("last_decision",pick(doc.get("last_decision") or {},"sequence choice current chosen"))
    market = op.get("installed_market") or {}
    emit("market",pick(market,"family adaptive_joint adaptive_updates ladder_levels parameters_sha256 has_excitation live_missing"))
    emit("hawkes",pick(market.get("live") or {},"rates_per_second aggregate_excitation_share excitation_share"))
    emit("scan",pick(op.get("latest_scan") or {},"effective_milli max_weight_ppm weighted_paths robust_fifo"))
    emit("run",pick(op.get("run") or {},"surface_matured surface_retained trading_wealth_change_18 trading_cash_change_18 maker_notional_atoms"))
    emit("latency",[x for x in op.get("segments",[]) if x["segment"] in ("decision_compute","receive_to_decision")])
state = {name:os.path.lexists(os.path.join(root,path)) for name,path in
         [("emergency_ledger","emergency/core.wal"),("handback_pending","handback.pending"),("handback_ready","handback.json")]}
emit("takeover",state)
if state["emergency_ledger"]:
    print("TAKEOVER UNFINISHED: emergency ledger present. The watchdog owns protection and no Trader can start. Run stop to hand back"
          + (" (a handback was interrupted; stop resumes it)" if state["handback_pending"] else ""))
elif state["handback_pending"]:
    print("HANDBACK UNFINISHED: the emergency ledger is archived but the handback is not closed. Run stop to resume it")
elif state["handback_ready"]:
    print("handback complete: the next Trader start consumes it")
for unit in differing:
    print("RELEASE MISMATCH: "+unit+" does not execute the installed release "+release.name
          +"; see its running_release and processes above")
PYSTATUS
}

install_first() {
  [[ ! -e /opt/mm/current && ! -L /opt/mm/current && ! -e $dir && ! -L $dir ]] &&
    unit_never_started "$real" && unit_never_started "$watchdog" ||
    { echo "installation requires a fresh host; existing state retained" >&2; exit 78; }
  if ! id -u mm >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin mm
  fi
  [[ $(id -u mm) != 0 && $(id -gn mm) == mm ]] || exit 78
  install -d -o root -g mm -m 0750 /etc/mm /var/lib/mm
  echo "host ready; provision /etc/mm/mm.env (mm:mm, 0600), then start"
}

case $1 in
  stop) do_stop; clear_learning ;;
  install) install_first ;;
  status) do_status ;;
  retire)
    check_env
    do_retire ;;
  upgrade-watchdog)
    check_env
    [[ $(as_mm printenv ENVIRONMENT) == live && $(as_mm printenv VENUE) == binance ]] || exit 78
    do_upgrade_watchdog "$2" ;;
  start)
    check_env
    [[ $(as_mm printenv ENVIRONMENT) == live && $(as_mm printenv VENUE) == binance ]] || exit 78
    [[ ! -L $dir && ! -L $dir/config.json && ! -e $dir/emergency/core.wal && ! -e $dir/handback.pending ]] ||
      { echo "finish stop before starting a new Trader" >&2; exit 3; }
    [[ ! -f $dir/config.json || $(instance_symbol) == "$(as_mm printenv SYMBOL)" ]] ||
      { echo "$env names another symbol than the instance: retire it first" >&2; exit 78; }
    previous=
    if [[ -L /opt/mm/current ]]; then
      previous=$(realpath -e /opt/mm/current)
      [[ $previous =~ ^/opt/mm/releases/[0-9a-f]{64}$ ]] || exit 78
    fi
    bash "$2/bin/mm-release-install.sh"
    active_release=/opt/mm/releases/${2##*/}
    do_start
    [[ -n $previous && $previous != "$active_release" ]] || exit 0
    # Remove only the verified former installation. No arbitrary path, old
    # staging directory, or state directory is ever a deletion target.
    python3 -I - "$previous" "$active_release" <<'PYPRUNE'
import hashlib, json, pathlib, re, shutil, sys
old, active = map(pathlib.Path, sys.argv[1:])
root = pathlib.Path("/opt/mm/releases")
if (not shutil.rmtree.avoids_symlink_attacks or old == active
        or old.parent != root or old.resolve(strict=True) != old
        or not re.fullmatch("[0-9a-f]{64}",old.name)
        or pathlib.Path("/opt/mm/current").resolve(strict=True) != active):
    sys.exit("cannot establish previous release ownership")
raw = (old/"manifest.json").read_bytes()
if hashlib.sha256(raw).hexdigest() != old.name:
    sys.exit("previous manifest changed")
files = set(json.loads(raw)["files"]) | {"manifest.json"}
for entry in old.rglob("*"):
    relative = entry.relative_to(old).as_posix()
    if entry.is_symlink() or not ((entry.is_dir() and relative in {"bin","systemd"})
                                or (entry.is_file() and relative in files)):
        sys.exit("unmanaged previous release content; cleanup refused")
shutil.rmtree(old)
PYPRUNE
    ;;
  *) exit 64 ;;
esac
SERVER_SH

connection_lost=0
server() {
  # All arguments are validated host operations or restricted upload paths.
  local rc=0
  ssh -o BatchMode=yes "$host" "sudo -n bash -s -- $(printf '%q ' "$@")" <<<"$SERVER" || rc=$?
  # 255 is ssh's own failure: the connection, not the operation.
  if (( rc == 255 )) && [[ $1 != status ]]; then
    connection_lost=1
    detached_notice "$1"
  fi
  return "$rc"
}
detached_notice() {
  echo "mm-deploy: lost the connection to $host during $1. If the operation had started it keeps running on the host under its lock and ends by itself, restoring the watchdog on any failure. Its output is in /var/log/mm-deploy-mm.log there. Run status; while it still runs every other operation answers 'another mm operation is in progress'. Then run $1 again: it resumes or reports that nothing is left to do." >&2
}
case $operation in stop|start|upgrade-watchdog)
  trap 'connection_lost=1; detached_notice "$operation"; exit 129' HUP
  trap 'connection_lost=1; detached_notice "$operation"; exit 130' INT
  trap 'connection_lost=1; detached_notice "$operation"; exit 143' TERM ;;
esac

case $operation in
  status|stop|install|retire)
    server "$operation" ;;
  start|upgrade-watchdog)
    platform=$(ssh -o BatchMode=yes "$host" 'set -eu
      test "$(uname -s)" = Linux
      test -d /run/systemd/system
      for tool in python3 rsync busctl flock systemctl sudo cmp; do command -v "$tool" >/dev/null; done
      printf "%s %s" "$(uname -m)" "$(getconf GNU_LIBC_VERSION)"')
    [[ $platform =~ ^(x86_64|aarch64)[[:space:]]glibc[[:space:]]([0-9]+[.][0-9]+)$ ]] ||
      { echo "unsupported target platform" >&2; exit 78; }
    triple=${BASH_REMATCH[1]}-unknown-linux-gnu
    glibc=${BASH_REMATCH[2]}
    out=$here/../../target/mm-releases
    if [[ -n ${MM_RELEASE_ID:-} ]]; then
      release=$MM_RELEASE_ID
      [[ $release =~ ^[0-9a-f]{64}$ ]] || exit 1
      python3 -I "$here/mm-release-manifest.py" "$out/$release" --expected "$release" --machine "${triple%%-*}" --production >/dev/null
      python3 -I - "$out/$release/manifest.json" "$(git -C "$here" rev-parse refs/heads/main)" "$triple" "$glibc" <<'PIN'
import json, pathlib, sys
path, commit, triple, libc = sys.argv[1:]
manifest = json.loads(pathlib.Path(path).read_bytes())
if manifest["source_commit"] != commit or manifest["target_triple"] != triple:
    sys.exit("release does not match committed main and requested host")
info = json.loads(pathlib.Path(path).with_name("build-provenance.json").read_bytes())
if info["build_target"] not in (triple, triple+"."+libc):
    sys.exit("wrong release ABI")
PIN
    else
      release=$(bash "$here/mm-release-build.sh" "$triple" "$glibc")
    fi
    [[ $release =~ ^[0-9a-f]{64}$ ]] || { echo 'invalid build result' >&2; exit 1; }
    dest=$(bash "$here/mm-release-upload.sh" "$out/$release" "$host")
    [[ $dest =~ ^/var/tmp/mm-upload\.[A-Za-z0-9]{10}/[0-9a-f]{64}$ && ${dest##*/} == "$release" ]] || exit 1
    # Drop only the fresh, verified upload as its SSH owner.
    cleanup_upload() {
      ssh -o BatchMode=yes "$host" "python3 -I - '$dest'" <<'PYCLEAN'
import pathlib, shutil, sys
path = pathlib.Path(sys.argv[1])
if path.parent.is_symlink() or path.is_symlink() or not shutil.rmtree.avoids_symlink_attacks:
    sys.exit("unsafe upload path")
for folder in (path, path / "bin", path / "systemd"):
    if folder.is_symlink():
        sys.exit("unsafe upload directory")
    folder.chmod(0o700)
shutil.rmtree(path)
path.parent.rmdir()
PYCLEAN
    }
    # A server-side flow that outlived this connection may still read the
    # upload: leave it then.
    trap 'if (( connection_lost )); then echo "upload left on $host: $dest" >&2; else cleanup_upload || echo "upload cleanup failed" >&2; fi' EXIT
    server "$operation" "$dest"
    ;;
  *) usage ;;
esac
