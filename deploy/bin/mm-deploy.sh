#!/usr/bin/env bash
# Operate the one market-making instance on HOST. Run on the operator host.
#
#   bash mm-deploy.sh install HOST
#   bash mm-deploy.sh update  HOST
#   bash mm-deploy.sh start   HOST
#   bash mm-deploy.sh status  HOST [--handoff STAGED_RELEASE_SHA256]
#   bash mm-deploy.sh stop    HOST
#
# Installation never starts trading. A deploy preserves the existing instance.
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
  as_mm python3 -I "$release_bin/mm-mkconfig.py" \
      --venue "$venue" --symbol "$symbol" --out "$dir" "$@"
}

check_instance() {
  checked_config=$(instance_config "$1" --check-existing)
  [[ $checked_config =~ ^[0-9a-f]{64}$ ]] || { echo "invalid config preflight result" >&2; return 78; }
}

verify_instance() {
  local current
  current=$(as_mm sha256sum -- "$dir/config.json")
  [[ ${current%% *} == "$checked_config" ]] || { echo "config changed since preflight" >&2; return 78; }
}

do_start() {
  [[ -x $bin/mm-service ]] || { echo "install a live release first" >&2; exit 78; }
  [[ -f $env ]] || { echo "missing $env (VENUE, SYMBOL, ENVIRONMENT=live, credentials)" >&2; exit 78; }
  if [[ ! -f $dir/config.json ]]; then
    [[ ! -L $dir && ! -L $dir/config.json ]] && unit_never_started "$real" && unit_never_started "$watchdog" ||
      { echo "missing config on an existing instance" >&2; exit 78; }
    install -d -o mm -g mm -m 0750 "$dir"
    instance_config "$bin"
  elif [[ -z $checked_config ]]; then
    protect_on_exit=1
    check_instance "$bin"
  fi
  protect_on_exit=1
  if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then
    handback
  fi
  if [[ -n $checked_config ]]; then verify_instance; fi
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
      echo "takeover during stop; no flat receipt for the emergency WAL" >&2
      exit 3
    fi
    protect_on_exit=0
    echo "stopped: flat and reconciled"
  elif [[ ( $active == inactive || $active == failed ) && -e $dir/emergency/core.wal ]] &&
       systemctl is-active --quiet "$watchdog"; then
    # The watchdog has taken over the stopped Trader and protects on its
    # own ledger: the instance is stopped, and the next start hands the
    # verified emergency ledger back.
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

# Validate the actual persistent format contract before stopping either writer.
stage_release() {
  local dest=$1
  bash "$dest/bin/mm-release-install.sh" --release "$dest"
  staged=/opt/mm/releases/$(basename "$dest")
}

install_first() {
  [[ ! -e /opt/mm/current && ! -L /opt/mm/current && ! -e $dir && ! -L $dir ]] &&
    unit_never_started "$real" && unit_never_started "$watchdog" ||
    { echo "installation requires a fresh host; existing state retained" >&2; exit 78; }
  stage_release "$1"
  if ! id -u mm >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin mm
  fi
  [[ $(id -u mm) != 0 && $(id -gn mm) == mm ]] || exit 78
  install -d -o root -g mm -m 0750 /etc/mm /var/lib/mm
  bash "$staged/bin/mm-release-install.sh" --release "$staged" --switch
  echo "installed; provision /etc/mm/mm.env (mm:mm, 0600), then start"
}

preflight() {
  local old new source
  [[ -f $dir/config.json && -L /opt/mm/current ]] ||
    { echo "update requires an initialized instance" >&2; exit 78; }
  source=$(realpath -e /opt/mm/current)
  [[ $source =~ ^/opt/mm/releases/[0-9a-f]{64}$ ]] || exit 78
  python3 -I "$source/bin/mm-release-manifest.py" "$source" --expected "${source##*/}" \
    --machine "$(uname -m)" --production >/dev/null
  stage_release "$1"
  old=$(versions "$bin/exchange-connectors")
  new=$(versions "$staged/bin/exchange-connectors")
  python3 -I - "$old" "$new" <<'PYVERS'
import json, re, sys
old, new = map(json.loads, sys.argv[1:])
for v in (old, new):
    if not all(type(v.get(k)) is int for k in ("state", "snapshot", "model", "online_stats")):
        sys.exit("persistent versions unavailable")
    if not re.fullmatch(r"trader-learning-v[0-9]+\.json\.gz", v.get("learning_checkpoint", "")):
        sys.exit("invalid learning checkpoint identity")
if old != new:
    changed = sorted(k for k in old.keys() | new.keys() if old.get(k) != new.get(k))
    sys.exit("switch refused before stop; persistent format changed: " + ", ".join(changed))
PYVERS
  check_instance "$staged/bin"
  # Build timestamps and elapsed seconds change on a rebuild. Compare the
  # verified runtime file digests, including policy, launcher and unit files.
  local change
  change=$(python3 -I - "$source" "$staged" <<'PYFILES'
import json, pathlib, sys
def runtime(root):
    files = json.loads((pathlib.Path(root) / "manifest.json").read_bytes())["files"]
    return {k:v for k,v in files.items() if k != "build-provenance.json"}
print("same" if runtime(sys.argv[1]) == runtime(sys.argv[2]) else "changed")
PYFILES
  )
  if [[ $change == same ]]; then
    verify_instance
    echo "runtime unchanged; services and ledger untouched"
    do_status
    exit 0
  fi
  [[ $change == changed ]] || exit 78
}

# Offline, read-only evidence inspection. No promotion, ledger conversion,
# service control or permission to use a different state format.
audit_handoff() {
  local release=$1 source target old new primary emergency report
  [[ $release =~ ^[0-9a-f]{64}$ ]] || return 64
  source=$(realpath -e /opt/mm/current)
  target=/opt/mm/releases/$release
  [[ $source =~ ^/opt/mm/releases/[0-9a-f]{64}$ && $target == "$(realpath -e "$target")" ]] || return 3
  for unit in "$real" "$watchdog"; do
    [[ $(systemctl show "$unit" -p ActiveState --value) =~ ^(inactive|failed)$ &&
       $(systemctl show "$unit" -p MainPID --value) == 0 ]] || {
      echo "writer still active; keep protecting; audit requires a stopped cut" >&2
      return 3
    }
  done
  [[ ! -e $dir/handback.pending && ! -e $dir/compliance_halt.json &&
     -f $dir/emergency/core.wal && -f $dir/core.wal ]] || return 3
  for path in "$source" "$target"; do
    # Each installed release verifies its own immutable file set and schema.
    python3 -I "$path/bin/mm-release-manifest.py" "$path" --expected "$(basename "$path")" \
      --machine "$(uname -m)" --production >/dev/null
  done
  old=$(versions "$source/bin/exchange-connectors")
  new=$(versions "$target/bin/exchange-connectors")
  check_instance "$target/bin"
  primary=$(handback_verify "$dir/core.wal")
  emergency=$(handback_verify "$dir/emergency/core.wal")
  verify_exposure "$dir/core.wal"
  verify_exposure "$dir/emergency/core.wal"
  verify_watchdog_cut "$emergency"
  verify_instance
  report=$(as_mm python3 -I - "$dir" "$primary" "$emergency" "$old" "$new" "$checked_config" \
    "$(basename "$source")" "$release" <<'PYAUDIT'
import gzip, hashlib, json, pathlib, re, stat, sys, time
root, primary, emergency, old, new, config_hash, source, target = sys.argv[1:]
root = pathlib.Path(root)
old, new = json.loads(old), json.loads(new)
def check(ok, error):
    if not ok:
        sys.exit(error)
def regular(path):
    check(stat.S_ISREG(path.lstat().st_mode), "unexpected evidence file type")
    return path
def read(path):
    return json.loads(regular(path).read_bytes())
def digest(path):
    h = hashlib.sha256()
    with regular(path).open("rb") as stream:
        for part in iter(lambda: stream.read(65536), b""):
            h.update(part)
    return h.hexdigest()
config = read(root / "config.json")
check(digest(root / "config.json") == config_hash, "config changed")
execution = config["execution"]
authority = read(pathlib.Path(execution["authority"]))
lease = authority["lease"]
check(hashlib.sha256(json.dumps(lease, ensure_ascii=False, separators=(",", ":")).encode()).hexdigest()
      == authority["hash"] and lease["epoch"] == execution["clock_epoch"]
      and lease["last_lower_ns"] <= lease["valid_until_ns"] <= time.monotonic_ns(),
      "writer lease not expired or identity mismatch")
for folder in (root, root / "emergency"):
    status = read(folder / "status.json")
    check(all(type(status[k]) is int and status[k] == 0 for k in
          ("position", "active_orders", "pending_commands", "unknown_commands", "missing_fees", "consumed_loss"))
          and status["recovery_issues"] == [], "unresolved exposure, accounting or mandate consumption")
for versions in (old, new):
    check(re.fullmatch(r"trader-learning-v[0-9]+\.json\.gz", versions["learning_checkpoint"]),
          "invalid checkpoint identity")
path = regular(root / old["learning_checkpoint"])
check(path.stat().st_size <= 256 << 20, "unbounded checkpoint")
with gzip.open(path, "rb") as raw:
    # The checkpoint writer emits the watermark before the learner state.
    # Check the gzip trailer without retaining either learner in memory.
    header = raw.read(65536)
    match = re.match(rb'^\{"schema":(\d+),"binding":"([0-9a-f]+)","progress":\{"sequence":(\d+),"chain_hash":"([0-9a-f]{64})",', header)
    check(match, "checkpoint header not identified")
    size = len(header)
    while chunk := raw.read(65536):
        size += len(chunk)
        check(size <= 2 << 30, "unbounded decoded checkpoint")
cut = int(match[3])
check(0 < cut <= int(primary.split()[0]), "learning cut outside primary chain")
# Verify the learning cut against a retained original record. A pruned
# watermark needs independent archive evidence, never assume it matches.
def at_cut():
    for segment in [root / "core.wal", *sorted(root.glob("core.wal.seg*"))]:
        with regular(segment).open("rb") as stream:
            stream.seek(48)
            while length := stream.read(4):
                n = int.from_bytes(length, "little")
                check(len(length) == 4 and 0 < n <= config["maximum_record_bytes"], "invalid frame")
                body, sha = stream.read(n), stream.read(32)
                check(len(body) == n and hashlib.sha256(body).digest() == sha, "frame hash mismatch")
                if sha.hex() == match[4].decode():
                    return json.loads(body)["sequence"] == cut
    return False
check(at_cut(), "checkpoint chain anchor unavailable")
print(json.dumps(dict(source=source, target=target, source_formats=old, target_formats=new,
      primary=primary, emergency=emergency, config_sha256=config_hash,
      authority_term=lease["term"], learning_sequence=cut, learning_schema=int(match[1]),
      learning_sha256=digest(path), same_format=old == new, activation_authorized=False)))
PYAUDIT
  ) || return 3
  [[ $(handback_verify "$dir/core.wal") == "$primary" &&
     $(handback_verify "$dir/emergency/core.wal") == "$emergency" ]] || return 3
  verify_instance || return 3
  [[ $(realpath -e /opt/mm/current) == "$source" ]] || return 3
  for unit in "$real" "$watchdog"; do
    [[ $(systemctl show "$unit" -p ActiveState --value) =~ ^(inactive|failed)$ &&
       $(systemctl show "$unit" -p MainPID --value) == 0 ]] || return 3
  done
  printf '%s\n' "$report"
}

operation=$1
shift
case $operation in
  audit-handoff) audit_handoff "$1" ;;
  start) do_start ;;
  stop) do_stop ;;
  install) install_first "$1" ;;
  status) do_status ;;
  # A takeover is handed back before the install, which runs with every mm
  # unit stopped. The trap remains armed from handback through startup.
  update)
    preflight "$1"
    do_stop
    if [[ -e $dir/emergency/core.wal || -f $dir/handback.pending ]]; then
      protect_on_exit=1
      handback
    fi
    if [[ -n $checked_config ]]; then verify_instance; fi
    bash "$staged/bin/mm-release-install.sh" --release "$staged" --switch
    do_start ;;
  *) exit 64 ;;
esac
SERVER_SH

server() {
  ssh -o BatchMode=yes "$host" "sudo -n bash -c $(printf '%q' "$SERVER") _ $(printf '%q ' "$@")"
}

case $operation in
  status)
    if (( $# == 0 )); then server status
    elif (( $# == 2 )) && [[ $1 == --handoff && $2 =~ ^[0-9a-f]{64}$ ]]; then
      server audit-handoff "$2"
    else usage; fi ;;
  start|stop)
    (( $# == 0 )) || usage
    server "$operation" ;;
  install|update)
    (( $# == 0 )) || usage
    platform=$(ssh -o BatchMode=yes "$host" 'set -eu
      test "$(uname -s)" = Linux
      test -d /run/systemd/system
      for tool in python3 rsync busctl flock systemctl sudo; do command -v "$tool" >/dev/null; done
      printf "%s %s" "$(uname -m)" "$(getconf GNU_LIBC_VERSION)"')
    [[ $platform =~ ^(x86_64|aarch64)[[:space:]]glibc[[:space:]]([0-9]+[.][0-9]+)$ ]] ||
      { echo "unsupported target platform" >&2; exit 78; }
    triple=${BASH_REMATCH[1]}-unknown-linux-gnu
    glibc=${BASH_REMATCH[2]}
    out=$here/../../target/mm-releases
    release=$(bash "$here/mm-release-build.sh" "$triple" "$glibc")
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
    server "$operation" "$dest"
    ;;
  *) usage ;;
esac
