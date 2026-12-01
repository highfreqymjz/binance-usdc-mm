#!/usr/bin/env bash
# Run on the operator host. Deployment activation requires stopped services.
set -euo pipefail
usage() {
  echo 'usage: bash mm-deploy.sh deploy HOST OUT_DIR [--switch] --toolchain VERSION [cross-build options]' >&2
  echo '       bash mm-deploy.sh {start|status|stop} HOST INSTANCE' >&2
  exit 64
}
(( $# >= 2 )) || usage
operation=$1
host=$2
shift 2
[[ $host =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || exit 64
case "$operation" in
  start|status|stop)
    (( $# == 1 )) || usage
    instance=$1
    [[ $instance =~ ^[A-Za-z0-9][A-Za-z0-9_-]*$ ]] || usage
    real="mm-real@$instance.service"
    learner="mm-learner@$instance.service"
    watchdog="mm-watchdog@$instance.service"
    if [[ $operation == status ]]; then
      exec ssh -o BatchMode=yes "$host" "python3 -I - '$real' '$learner' '$watchdog'" <<'PY_STATUS'
import os
from pathlib import Path
import subprocess
import sys

print(os.readlink("/opt/mm/current"), flush=True)
properties = (
    "Id,ActiveState,SubState,MainPID,ExecMainStartTimestampMonotonic,"
    "Result,ControlGroup,CPUUsageNSec,MemoryCurrent,MemoryPeak"
)
output = subprocess.run(
    ["systemctl", "show", "--property", properties, *sys.argv[1:]],
    check=True, text=True, stdout=subprocess.PIPE,
).stdout
for block in output.strip().split("\n\n"):
    fields = dict(line.split("=", 1) for line in block.splitlines())
    rss = peak_rss = "unavailable"
    pid = fields.get("MainPID", "")
    if pid.isdecimal() and int(pid) > 0 and fields.get("ControlGroup"):
        process = Path("/proc") / pid
        try:
            groups = (process / "cgroup").read_text().splitlines()
            if any(group.rsplit(":", 1)[-1] == fields["ControlGroup"] for group in groups):
                memory = {}
                for line in (process / "status").read_text().splitlines():
                    key, _, value = line.partition(":")
                    if key in ("VmRSS", "VmHWM"):
                        number, unit = value.split()
                        if unit == "kB":
                            memory[key] = int(number) * 1024
                rss = memory.get("VmRSS", rss)
                peak_rss = memory.get("VmHWM", peak_rss)
        except OSError:
            pass
    print(block)
    print(f"MainRSSBytes={rss}\nMainPeakRSSBytes={peak_rss}\n")
PY_STATUS
    fi
    exec ssh -o BatchMode=yes "$host" "sudo -n systemctl '$operation' '$real'"
    ;;
  deploy)
    (( $# >= 2 )) || usage
    ;;
  *) usage ;;
esac
out=$1
shift
activate=
if [[ $1 == --switch ]]; then activate=--switch; shift; fi
(( $# > 0 )) || usage
for arg in "$@"; do
  case $arg in --out|--deployed-commit|--deployed-build-key|-h|--help) echo "invalid build argument: $arg" >&2; exit 64;; esac
done
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
previous=$(ssh -o BatchMode=yes "$host" 'python3 -I -' <<'PY'
import hashlib, json, os, re
from pathlib import Path
current = Path('/opt/mm/current')
if os.path.lexists(current):
    if not current.is_symlink():
        raise SystemExit('current must be a release symlink')
    release = current.resolve(strict=True)
    if release.parent != Path('/opt/mm/releases') or not re.fullmatch('[0-9a-f]{64}', release.name):
        raise SystemExit('unexpected current release path')
    raw = (release / 'manifest.json').read_bytes()
    if hashlib.sha256(raw).hexdigest() != release.name:
        raise SystemExit('current manifest digest mismatch')
    data = json.loads(raw)
    commit = data['source_commit']
    if data.get('source_clean') is not True or not re.fullmatch('[0-9a-f]{40}|[0-9a-f]{64}', commit):
        raise SystemExit('current manifest lacks clean source identity')
    def verified(name):
        raw = (release / name).read_bytes()
        if hashlib.sha256(raw).hexdigest() != data['files'][name]:
            raise SystemExit('build metadata digest mismatch')
        return json.loads(raw)
    if {'abi.json', 'build-provenance.json'} <= data['files'].keys():
        abi = verified('abi.json')
        build = verified('build-provenance.json')
        if build.get('schema') != 'mm-build-provenance-v3' or build.get('cargo_profile') != 'release':
            raise SystemExit(0)
        values = [data['rustc'], data['target_triple'], abi['glibc_ceiling'],
                  build['host_triple'], '1' if build['cross_zig'] else '0',
                  build['zig_version'] or '', build['cargo_zigbuild_version'] or '',
                  build['cargo_profile']]
        print(release.name, commit, hashlib.sha256('\n'.join(values).encode()).hexdigest())
PY
)
base=()
if [[ -n $previous ]]; then
  read -r previous_release previous_commit previous_key <<<"$previous"
  [[ $previous_key =~ ^[0-9a-f]{64}$ ]] || exit 1
  base=(--deployed-commit "$previous_commit" --deployed-build-key "$previous_key")
fi
release=$(bash "$here/mm-release-build.sh" --out "$out" ${base[@]+"${base[@]}"} "$@")
if [[ -z $release ]]; then
  echo "unchanged release=$previous_release source=$previous_commit" >&2
  exit 0
fi
[[ $release =~ ^[0-9a-f]{64}$ ]] || { echo 'invalid build result' >&2; exit 1; }
dest=$(bash "$here/mm-release-upload.sh" "$out/$release" "$host")
[[ $dest =~ ^/var/tmp/mm-upload\.[A-Za-z0-9]{10}/[0-9a-f]{64}$ && ${dest##*/} == "$release" ]] || exit 1
cleanup_upload() {
  ssh -o BatchMode=yes "$host" "rm -rf -- '$(dirname "$dest")'" >/dev/null 2>&1 || true
}
trap cleanup_upload EXIT
ssh -o BatchMode=yes "$host" "bash '$dest/bin/mm-release-install.sh' --release '$dest' $activate"
