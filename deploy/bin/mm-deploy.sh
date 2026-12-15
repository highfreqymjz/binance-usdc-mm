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
# update   verify and stage before stopping. Resume the ledger in place.
# migrate separately seal a verified flat 232 epoch before starting 238.
#         Never delete old evidence or change the operating mandate.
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

# Serialize maintenance (including handback) on the target. Only the Rust
# authority grants a send permit. This lock just excludes another operator.
if [[ $1 != status ]]; then
  exec 9>/run/lock/mm-deploy-$instance.lock
  flock -n 9 || { echo "another mm operation is in progress" >&2; exit 75; }
fi
protect_on_exit=0
checked_config=
restore_protection() {
  local rc=$?
  trap - EXIT
  if (( protect_on_exit )); then
    echo "operation interrupted or refused; requesting independent watchdog" >&2
    systemctl start "$watchdog" || { echo "watchdog start failed" >&2; exit 3; }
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
# finished handback; running start again resumes from the marker.
record_bound() {
  python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["maximum_record_bytes"])' "$dir/config.json"
}

handback_verify() {
  as_mm "$bin/exchange-connectors" --venue "$(as_mm printenv VENUE)" \
      --environment live --symbol "$(as_mm printenv SYMBOL)" \
      --maximum-bytes "$(record_bound)" wal-verify --wal "$1" | python3 -I -c '
import json, sys
report = json.load(sys.stdin)
head = report["head_sequence"]
# "gap" is retention: segments before first_retained_segment were pruned
# behind a checkpoint. The chain is complete when a checkpoint verifies.
checkpoints = report["checkpoints"]
retained = report["gap"] is None or any(isinstance(result, dict) and "Ok" in result
                                        for _, result in checkpoints)
if type(head) is not int or head <= 0 or report["torn_tail"] is not None or not retained:
    sys.exit("ledger is not a complete verified chain")
print(head, report["head_sha256"])'
}

verify_exposure() {
  sudo -n -u mm "$bin/exchange-connectors" --venue "$(as_mm printenv VENUE)" \
      --environment live --symbol "$(as_mm printenv SYMBOL)" \
      --maximum-bytes "$(record_bound)" wal-exposure --wal "$1" | python3 -I -c '
import json, sys
e = json.load(sys.stdin)
print(e, file=sys.stderr)
flat = all(type(e.get(k)) is int and e[k] == 0 for k in ("position", "live_orders", "pending_commands"))
# A closed epoch is verified against its last reconciliation below.
sys.exit(0 if flat and type(e.get("position_confirmed")) is bool else 1)'
}

# Confirm exposure at the last connected state. Service teardown always
# trips private_connection_lost, invalidating position_confirmed. Only a
# verified, non-trading teardown may separate this cut from the live head.
# Never truncate the authority WAL. Promote the full chain, including any
# unclean stop and the takeover halt, and require recovery on restart.
verify_watchdog_cut() {
  as_mm python3 -I - "$dir/emergency" "$1" "$bin/exchange-connectors" "$(record_bound)" <<'PYWATCH'
import collections, hashlib, json, os, pathlib, shutil, stat, subprocess, sys, tempfile
directory, head, binary, limit = sys.argv[1:]
source = pathlib.Path(directory)
seq, digest = head.split()
args = [binary, "--venue", os.environ["VENUE"], "--environment", "live",
        "--symbol", os.environ["SYMBOL"], "--maximum-bytes", limit]
with tempfile.TemporaryDirectory(dir=source, prefix=".verify-") as scratch:
    prefix = pathlib.Path(scratch) / "core.wal"
    for item in source.glob("core.wal*"):
        if not stat.S_ISREG(item.lstat().st_mode):
            sys.exit("unexpected emergency ledger file")
        shutil.copyfile(item, prefix.parent / item.name)
    last = max([prefix, *prefix.parent.glob("core.wal.seg*")],
               key=lambda p: int(p.suffix[4:]) if p != prefix else 0)
    suffix = collections.deque(maxlen=3)
    requested = flat = False
    with last.open("rb+") as wal:
        wal.seek(48)
        while size := wal.read(4):
            n = int.from_bytes(size, "little")
            if len(size) != 4 or not 0 < n <= int(limit):
                sys.exit("invalid emergency frame")
            start = wal.tell() - 4
            body = wal.read(n)
            sha = wal.read(32)
            if len(body) != n or hashlib.sha256(body).digest() != sha:
                sys.exit("emergency frame hash mismatch")
            row = json.loads(body)
            event = row["payload"]
            if event == "Restart":
                requested = flat = False
            if event == {"Trip":{"reason":"shutdown_requested"}}:
                requested, flat = True, False
            if isinstance(event, dict) and "Reconciliation" in event:
                r = event["Reconciliation"]
                flat = requested and r["position"] == 0 and r["orders"] == [] and all(
                    r[k] is True for k in ("complete_orders", "complete_fills", "complete_cash"))
            suffix.append((start, row, sha.hex()))
        if not flat or len(suffix) != 3:
            sys.exit("no complete flat reconciliation during watchdog stop")
        for i, (_, row, sha) in enumerate(reversed(suffix)):
            if sha != digest or row["sequence"] != int(seq) - i:
                sys.exit("watchdog teardown differs from verified head")
            digest = row["previous_hash"]
        book, trip, stop = [row["payload"] for _, row, _ in suffix]
        if (book != {"BookInvalid":{"reason":"service_stopped"}}
                or trip != {"Trip":{"reason":"private_connection_lost"}}
                or not isinstance(stop, dict) or list(stop) != ["ServiceStopped"]):
            sys.exit("unexpected watchdog teardown")
        wal.truncate(suffix[0][0])
    def inspect(command):
        return json.loads(subprocess.check_output(args + [command, "--wal", str(prefix)]))
    cut = inspect("wal-verify")
    if (cut["head_sequence"] != int(seq) - 3 or cut["head_sha256"] != digest
            or cut["torn_tail"] is not None):
        sys.exit("invalid watchdog connected cut")
    exposure = inspect("wal-exposure")
    if exposure["position_confirmed"] is not True or any(
            exposure[k] != 0 for k in ("position", "live_orders", "pending_commands")):
        sys.exit("watchdog has not confirmed a flat connected cut")
    print("verified flat watchdog cut", cut["head_sequence"], digest)
PYWATCH
}

handback_fail() {
  echo "$1: handback incomplete; run start again to resume" >&2
  exit 3
}

# Release the shared lock before sleeping. Neither a torn read nor a
# previous boot's later monotonic sample can serve as a lease receipt.
start_primary() {
  python3 -I - "$dir/config.json" "$real" "$1" <<'PY_LEASE'
import fcntl, hashlib, json, subprocess, sys, time
config, unit, action = sys.argv[1:]
execution = json.load(open(config))["execution"]
clock = time.monotonic_ns
def systemd(*args):
    data = json.loads(subprocess.check_output(["busctl", "--json=short", *args]))["data"]
    return data[0] if isinstance(data, list) else data
# The unit's own start timeout, including its manager default. The lease
# duration governs fencing only, not the time needed to replay the WAL.
manager = "org.freedesktop.systemd1"
path = systemd("call", manager, "/org/freedesktop/systemd1", manager + ".Manager", "LoadUnit", "s", unit)
timeout = systemd("get-property", manager, path, manager + ".Service", "TimeoutStartUSec")
if not 0 < timeout < 2**64 - 1:
    sys.exit("a finite systemd start timeout is required")
def read_lease():
    try:
        source = open(execution["authority"], "rb")
    except FileNotFoundError:
        return None
    with source:
        fcntl.flock(source, fcntl.LOCK_SH | fcntl.LOCK_NB)
        record = json.load(source)
    lease = record["lease"]
    encoded = json.dumps(lease, ensure_ascii=False, separators=(",", ":")).encode()
    if record["hash"] != hashlib.sha256(encoded).hexdigest() or lease["epoch"] != execution["clock_epoch"]:
        sys.exit("invalid authority hash or epoch")
    if lease["last_lower_ns"] > clock():
        sys.exit("fencing clock regressed; cannot establish lease expiry")
    return lease
def active():
    return subprocess.check_output(["systemctl", "show", "--value", "-p", "ActiveState", unit], text=True).strip()
def wait_for(mode, since):
    deadline = since + timeout * 1000
    while clock() < deadline:
        try:
            lease = read_lease()
            if mode == "expired":
                if lease is None or lease["valid_until_ns"] <= clock():
                    return
            elif (lease and lease["owner"] == execution["owner"] and lease["term"] > 0
                  and since <= lease["last_lower_ns"] and clock() < lease["valid_until_ns"]):
                return
        except (BlockingIOError, json.JSONDecodeError):
            pass
        if mode == "primary" and active() != "active":
            sys.exit("Trader stopped before confirming its writer lease")
        time.sleep(0.2)
    sys.exit("systemd startup budget expired waiting for " + mode + " lease")
state = active()
if state in ("inactive", "failed") and action == "start":
    wait_for("expired", clock())
    since = clock()
    subprocess.run(["systemctl", "start", unit], check=True)
elif state == "active":
    # A repeated start must observe renewal, not a term change. The
    # previous instance's unexpired lease cannot satisfy this check.
    since = clock()
else:
    sys.exit("Trader changing state: " + state)
wait_for("primary", since)
PY_LEASE
}

handback() {
  local active archive head identity promoted backup staging marker=$dir/handback.pending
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
    identity=$(handback_verify "$archive/emergency/core.wal")
    promoted=$(handback_verify "$dir/core.wal")
    [[ $identity == "$promoted" ]] || handback_fail "archived and promoted ledgers differ"
    mv -- "$marker" "$archive/handback.pending"
    sync -f -- "$dir"
    return 0
  fi
  # The head is read from the emergency ledger itself on every attempt: a
  # failed attempt restarts the watchdog, which may append to it before
  # the resume, so a head kept in the marker could be stale.
  identity=$(handback_verify "$dir/emergency/core.wal") || handback_fail "the emergency ledger does not verify"
  # The Trader holds no lease while it reads its WAL and restores its
  # statistics, and the watchdog only starts once it does: whatever the
  # emergency ledger still holds would be unprotected for that time. The
  # watchdog's authorized exit (cancel, reduce-only) is finished first; until
  # then it keeps protecting and the start is refused.
  verify_exposure "$dir/emergency/core.wal" && verify_watchdog_cut "$identity" ||
    handback_fail "the watchdog ledger still holds inventory, live orders or unresolved commands; it keeps protecting until they are closed"
  head=${identity%% *}
  if [[ ! -f $marker || -e $archive/emergency ]]; then
    install -d -o mm -g mm -m 0750 "$dir/archive"
    archive=$(mktemp -d "$dir/archive/handback-XXXXXXXXXX")
    chown mm:mm "$archive"
  fi
  printf '{"archive":"%s","head":%s}\n' "$archive" "$head" >"$marker.new"
  chown mm:mm "$marker.new"
  sync -- "$marker.new"
  mv -f -- "$marker.new" "$marker"
  sync -f -- "$dir"
  # Never reuse staged files: the emergency writer may have advanced
  # and reclaimed segments since a previous attempt. Keep every displaced
  # primary (including partial promotions) in a distinct archive directory.
  staging=$(mktemp -d "$dir/promoting-XXXXXXXXXX")
  chown mm:mm "$staging"
  for segment in "$dir"/emergency/core.wal*; do
    [[ -e $segment ]] || continue
    install -o mm -g mm -m 0640 -- "$segment" "$staging/$(basename -- "$segment")"
  done
  sync -f -- "$staging"
  promoted=$(handback_verify "$staging/core.wal") || handback_fail "the promoted copy does not verify"
  [[ $promoted == "$identity" ]] || handback_fail "the WAL sequence or chain hash changed"
  backup=$(mktemp -d "$archive/primary-XXXXXXXXXX")
  find "$dir" -maxdepth 1 -name 'core.wal*' -exec mv -t "$backup" -- {} +
  sync -f -- "$backup"
  find "$staging" -maxdepth 1 -name 'core.wal*' -exec mv -t "$dir" -- {} +
  rmdir -- "$staging"
  sync -f -- "$dir"
  printf '{"schema":"mm-handback-v1","last_sequence":%s}\n' "$head" >"$dir/handback.json.new"
  chown mm:mm "$dir/handback.json.new"
  chmod 0640 "$dir/handback.json.new"
  sync -- "$dir/handback.json.new"
  mv -f -- "$dir/handback.json.new" "$dir/handback.json"
  sync -f -- "$dir"
  # Protection ownership moves only now: the promoted ledger is complete and
  # named. The emergency ledger is archived whole, then the marker leaves.
  mv -T -- "$dir/emergency" "$archive/emergency"
  sync -f -- "$dir"
  mv -- "$marker" "$archive/handback.pending"
  sync -f -- "$dir"
  echo "watchdog takeover handed back at record $head; primary segments archived in $archive"
}

# Always run the release's own parser as the service user. No live discovery
# is performed for an existing config, including on a cold restart.
instance_config() {
  local release_bin=$1 venue symbol
  shift
  venue=$(as_mm printenv VENUE)
  symbol=$(as_mm printenv SYMBOL)
  [[ $(as_mm printenv ENVIRONMENT) == live ]] || { echo "ENVIRONMENT must be live" >&2; return 78; }
  as_mm python3 -I "$release_bin/mm-mkconfig.py" --policy "$release_bin/../live.json" \
      --venue "$venue" --symbol "$symbol" --out "$dir" "$@"
}

check_instance() {
  checked_config=$(instance_config "$1" --check-upgrade)
  [[ $checked_config =~ ^[0-9a-f]{64}:[0-9a-f]{64}$ ]] || { echo "invalid config preflight result" >&2; return 78; }
}

verify_instance() {
  local current
  current=$(as_mm sha256sum -- "$dir/config.json")
  [[ ${current%% *} == "${checked_config%:*}" ]] || { echo "config changed since preflight" >&2; return 78; }
}

apply_instance() {
  local unit state
  for unit in "$real" "$watchdog"; do
    state=$(systemctl show --property=ActiveState --value "$unit")
    [[ $state == inactive || $state == failed ]] || { echo "cannot replace config while $unit is $state" >&2; return 78; }
  done
  instance_config "$1" --apply-upgrade "$checked_config" >/dev/null
}

do_start() {
  protect_on_exit=1
  [[ -f $env ]] || { echo "missing $env (VENUE, SYMBOL, ENVIRONMENT=live, credentials)" >&2; exit 78; }
  if [[ ! -f $dir/config.json ]]; then
    install -d -o mm -g mm -m 0750 "$dir"
    instance_config "$bin"
  elif [[ -z $checked_config ]]; then
    check_instance "$bin"
  fi
  if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then
    handback
  fi
  if [[ -n $checked_config ]]; then
    if [[ ${checked_config%:*} != "${checked_config#*:}" ]]; then
      apply_instance "$bin"
    else
      verify_instance
    fi
  fi
  start_primary start
  systemctl start "$watchdog"
  # Observe an actual renewal with protection online. Never restart on failure.
  start_primary verify
  systemctl is-active --quiet "$watchdog"
  systemctl is-active --quiet "$real"
  protect_on_exit=0
  systemctl --no-pager --lines=0 status "$real" "$watchdog" || true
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
  closed=0
  local invocation report active
  if [[ ! -e $dir && ! -L $dir ]] &&
     unit_never_started "$real" && unit_never_started "$watchdog"; then
    echo "no previous instance to stop"
    return 0
  fi
  protect_on_exit=1
  invocation=$(systemctl show --property=InvocationID --value "$real")
  # An inactive unit has no InvocationID: its last run's identity is in the
  # journal (systemd stamps every record of a run with it). Without this an
  # instance already stopped clean and flat was refused as unclean and the
  # update stopped before switching (Tokyo, 2026-12-13).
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
      echo "takeover during stop; no flat receipt for the emergency WAL" >&2
      exit 3
    fi
    protect_on_exit=0
    closed=1
    echo "stopped: flat and reconciled"
  elif [[ ( $active == inactive || $active == failed ) && -e $dir/emergency/core.wal ]] &&
       systemctl is-active --quiet "$watchdog"; then
    # The watchdog has taken over the stopped Trader and protects on its
    # own ledger: the instance is stopped, and the next start hands the
    # verified emergency ledger back (`handback`). A release from before the
    # stop receipt (report.invocation), or a Trader that failed and was taken
    # over, ends here.
    protect_on_exit=0
    echo "stopped: the watchdog has taken over and keeps protecting; start hands back"
  else
    echo "stop not certified flat; requesting independent protection ($watchdog)" >&2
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
  "$1" --venue "$(as_mm printenv VENUE)" --environment live --symbol "$(as_mm printenv SYMBOL)" versions
}

# Compare the installed bytes before interrupting either authority.
check_versions() {
  python3 -I - "$@" <<'PYVERS'
import json, re, sys
old, new = map(json.loads, sys.argv[1:3])
for v in ([old, new] if sys.argv[3] == "existing" else [new]):
    if not all(type(v.get(k)) is int for k in ("state", "snapshot", "model", "online_stats")):
        sys.exit("persistent versions unavailable")
if old and old["state"] != new["state"]:
    sys.exit("incompatible ledger format: reconcile and migrate before switching, WAL retained")
checkpoint = new.get("learning_checkpoint")
if not isinstance(checkpoint, str) or not re.fullmatch(r"trader-learning-v[0-9]+\.json\.gz", checkpoint):
    sys.exit("invalid learning checkpoint identity")
# Only same-format restarts can reuse this instance. Never reset
# learning, retire a ledger or remove an archive as part of switching.
if old and any(old.get(k) != new[k] for k in ("model", "snapshot", "online_stats", "learning_checkpoint")):
    sys.exit("incompatible persistent evidence; existing WAL and learning checkpoint retained")
PYVERS
}

seal_epoch() {
  [[ $mode == migrate ]] || return 0
  [[ $closed == 1 && ! -e $dir/handback.pending && ! -e $dir/handback.json &&
     ! -e $dir/emergency/core.wal && ! -e $dir/compliance_halt.json &&
     -f $dir/core.wal && ! -L $dir/core.wal ]] || return 3
  local head bin=$outgoing
  head=$(handback_verify "$dir/core.wal") || return 3
  verify_exposure "$dir/core.wal" || return 3
  if [[ $1 == check ]]; then
    retired_head=$head
  else
    [[ $1 == archive && -n ${retired_head:-} && $head == "$retired_head" ]] || return 3
  fi
  python3 -I - "$dir" "$head" "$1" <<'PYRETIRE'
import fcntl, json, os, re, stat, sys
directory, head, mode = sys.argv[1:]
fd = os.open(directory, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
def read(name):
    with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)) as f:
        return json.load(f)
r, c = read("report.json"), read("config.json")
if (set(read("status.json")["halt_reasons"]) != {"shutdown_requested"}
        or r.get("clean_shutdown") is not True or type(r.get("position")) is not int or r["position"] != 0
        or not {"shutdown_requested", "private_connection_lost"} <= set(r["halted"])
        or set(r["halted"]) - {"shutdown_requested", "private_connection_lost", "watchdog_unavailable", "server_clock_offset"}
        or r.get("failures") != 0 or r.get("decisions_chosen") != 0
        or r.get("repaired_tails") != [] or r.get("clock_jumps") != 0
        or c["core"]["mandate"].get("operating") != {}
        or c["binding"]["contract"]["identity"]["instrument"] != "SOLUSDC"
        or c["core_wal"] != os.path.join(directory, "core.wal")
        or r["deployment"] != c["binding"]["deployment"]):
    sys.exit("unsettled, halted or mismatched instance")
status = read("status.json")
if (status["position"] != 0 or status["consumed_loss"] != 0 or status["missing_fees"] != 0
        or status["active_orders"] or status["pending_commands"]):
    sys.exit("closed transition requires zero consumed loss, fees due and obligations")
targets = []
locks = []
for name in sorted(os.listdir(fd)):
    if not name.startswith("core.wal"):
        continue
    if not re.fullmatch(r"core\.wal(?:\.seg[0-9]{6,}|\.ckpt[0-9]{20}(?:\.tmp|\.rejected(?:\.[0-9]+)?)?)?", name):
        sys.exit("unexpected WAL path")
    info = os.stat(name, dir_fd=fd, follow_symlinks=False)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        sys.exit("unexpected WAL file type")
    lock = os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    locks.append(lock)
    targets.append(name)
if not targets or targets[0] != "core.wal":
    sys.exit("missing WAL")
# Trader tears down the private connection *after* reconciliation.
# Authenticate the complete suffix at the verified head. No intervening
# order, account change, execution or emergency takeover is admissible.
import collections, hashlib
tail = collections.deque(maxlen=6)
for name in reversed(targets):
    if name != "core.wal" and ".seg" not in name:
        continue
    frames = collections.deque(maxlen=6)
    with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd), "rb") as wal:
        wal.seek(48)
        while length := wal.read(4):
            size = int.from_bytes(length, "little")
            if len(length) != 4 or not 0 < size <= c["maximum_record_bytes"]:
                sys.exit("invalid closed WAL frame")
            body = wal.read(size)
            digest = wal.read(32)
            if len(body) != size or len(digest) != 32:
                sys.exit("short closed WAL frame")
            frames.append((body, digest.hex()))
    tail.extendleft(reversed(list(frames)[-(6-len(tail)):]))
    if len(tail) == 6:
        break
sequence, expected = head.split()
events = []
for body, digest in reversed(tail):
    row = json.loads(body)
    if (hashlib.sha256(body).hexdigest() != expected or digest != expected
            or row["sequence"] != int(sequence) - len(events)):
        sys.exit("closed WAL suffix does not match verified head")
    expected = row["previous_hash"]
    events.append(row["payload"])
recon, history, health, book, trip, stop = reversed(events)
account = recon["Reconciliation"]
frame = history["EvidenceFrame"]
if (any(account[k] is not True for k in ("complete_orders", "complete_cash", "complete_fills"))
        or account["position"] != 0 or account["orders"] != []
        or frame["source"] != "recovery/history"
        or any(list(fact) != ["FundingHistory"] for fact in frame["facts"])
        or health["Health"]["reconciled_position"] != 0
        or health["Health"]["facts_version"] + 4 != r["core_sequence"]
        or book != {"BookInvalid": {"reason": "service_stopped"}}
        or trip != {"Trip": {"reason": "private_connection_lost"}}
        or stop != {"ServiceStopped": {"clean": True}}):
    sys.exit("missing final flat reconciliation or unexpected shutdown sequence")
if mode == "archive":
    # Retain the closing account report independently of report.json,
    # which is overwritten at the next shutdown. No WAL bytes are copied.
    archive = "closed-" + hashlib.sha256(head.encode()).hexdigest() + ".json"
    receipt = dict(head=head, report=r)
    try:
        saved = os.open(archive, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600, dir_fd=fd)
    except FileExistsError:
        if read(archive) != receipt:
            sys.exit("conflicting retirement receipt")
    else:
        with os.fdopen(saved, "w") as stream:
            json.dump(receipt, stream, allow_nan=False)
            stream.flush()
            os.fsync(stream.fileno())
        os.fsync(fd)
    # Keep the verified chain outside the live WAL namespace. Move the
    # primary last so an incomplete archive cannot signal a fresh boot.
    folder = archive.removesuffix(".json")
    os.mkdir(folder, 0o700, dir_fd=fd)
    dest = os.open(folder, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd)
    os.fsync(fd)
    # Keep evidence and the approved configuration under the sealed
    # head. The mandate, fencing authority and request history stay in
    # force. The outgoing executable is the sole reader of old state.
    for name in ("config.json", "report.json", "report.invocation", "status.json"):
        import shutil
        with os.fdopen(os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=fd), "rb") as src, \
             os.fdopen(os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=dest), "wb") as dst:
            shutil.copyfileobj(src, dst)
            dst.flush()
            os.fsync(dst)
    for name in ("trader-learning-v44.json.gz", "public-learner.json", "control-learner.json", "model_lifecycle.json"):
        if name in os.listdir(fd):
            os.rename(name, name, src_dir_fd=fd, dst_dir_fd=dest)
    for name in targets[1:]:
        os.rename(name, name, src_dir_fd=fd, dst_dir_fd=dest)
    os.fsync(dest)
    os.fsync(fd)
    os.rename("core.wal", "core.wal", src_dir_fd=fd, dst_dir_fd=dest)
    os.fsync(dest)
    os.fsync(fd)
    print("archived closed WAL", head)
PYRETIRE
}

stage_release() {
  local dest=$1 old='{}' state=fresh new
  bash "$dest/bin/mm-release-install.sh" --release "$dest"
  staged=/opt/mm/releases/$(basename "$dest")
  if [[ -d $dir ]]; then
    state=existing
    old=$(versions "$bin/exchange-connectors")
  fi
  new=$(versions "$staged/bin/exchange-connectors")
  if [[ $state == existing ]]; then outgoing=$(realpath -e -- "$bin"); fi
  if [[ $mode == migrate ]]; then
    [[ $state == existing && -f $dir/core.wal && ! -e $dir/compliance_halt.json ]]
    python3 -I - "$old" "$new" "$dir" "$outgoing" <<'PYGATE'
import json,sys,pathlib
old,new=map(json.loads,sys.argv[1:3])
def epoch(v):
    return tuple(v[k] for k in ("state","model","snapshot","online_stats","learning_checkpoint"))
if epoch(old)!=(232,73,144,15,"trader-learning-v44.json.gz") or epoch(new)!=(238,74,145,15,"trader-learning-v45.json.gz"):
    sys.exit("unknown closed epoch transition")
root=pathlib.Path(sys.argv[3])
s=json.loads((root/'status.json').read_bytes())
c=json.loads((root/'config.json').read_bytes())
manifest=json.loads((pathlib.Path(sys.argv[4]).parent/'manifest.json').read_bytes())
if (manifest["source_commit"]!="14067bd3d25716617d6279248778721168436551"
    or c["binding"]["contract"]["identity"]["instrument"]!="SOLUSDC"
    or c["core"]["mandate"].get("operating")!={}
    or s["consumed_loss"]!=0 or s["missing_fees"]!=0 or s["position"]!=0
    or s["active_orders"] or s["pending_commands"] or s["runtime"]["decisions_chosen"]!=0
    or set(s["halt_reasons"])!={"shutdown_requested"}):
    sys.exit("source epoch not eligible for flat closure")
PYGATE
  else
    check_versions "$old" "$new" "$state"
  fi
  if [[ $state == existing ]]; then
    check_instance "$staged/bin"
  fi
}

operation=$1
shift
case $operation in
  start) do_start ;;
  stop) do_stop ;;
  restart)
    if [[ -f $dir/config.json ]]; then check_instance "$bin"; fi
    do_stop
    do_start ;;
  status) do_status ;;
  # A takeover is handed back before the install, which runs with every mm
  # unit stopped. The trap remains armed from handback through startup.
  switch)
    mode=$2
    stage_release "$1"
    do_stop
    if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then
      protect_on_exit=1
      handback
    fi
    seal_epoch check
    if [[ -n $checked_config ]]; then verify_instance; fi
    bash "$staged/bin/mm-release-install.sh" --release "$staged" --switch
    if [[ -n $checked_config ]]; then
      apply_instance "$staged/bin"
      checked_config="${checked_config#*:}:${checked_config#*:}"
    fi
    seal_epoch archive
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
  update|migrate)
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
    trap 'cleanup_upload || echo "upload cleanup failed" >&2' EXIT
    server switch "$dest" "$operation"
    ;;
  *) usage ;;
esac
