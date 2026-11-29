#!/usr/bin/env bash
# Run on the build host. Install as the SSH user; activation requires stopped services.
set -euo pipefail
if (( $# < 3 )); then
  echo 'usage: bash mm-deploy.sh HOST OUT_DIR [--switch] [--check-shadow INSTANCE] --toolchain VERSION [cross-build options]' >&2
  exit 64
fi
host=$1
out=$2
shift 2
[[ $host =~ ^[A-Za-z0-9_][A-Za-z0-9_.@-]*$ ]] || exit 64
activate=
if [[ $1 == --switch ]]; then activate=--switch; shift; fi
instance=
if [[ ${1:-} == --check-shadow ]]; then
  instance=${2:?expected Shadow instance name}
  [[ $instance =~ ^[A-Za-z0-9_][A-Za-z0-9_.-]*$ && -n $activate ]] || { echo 'use --switch --check-shadow INSTANCE' >&2; exit 64; }
  shift 2
fi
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
check_shadow() {
  [[ -n $instance ]] || return 0
  local report_dir report_file
  report_dir="$out/checks/$host/$instance"
  mkdir -p "$report_dir"
  report_file=$(mktemp "$report_dir/$(date -u +%Y%m%dT%H%M%SZ)-XXXXXXXX")
  echo "Shadow observation: $report_file" >&2
  ssh -o BatchMode=yes "$host" "sudo -n python3 -I - '$instance' --startup --expected-release '$1'" < "$here/mm-check-shadow.py" | tee "$report_file"
}
if [[ -z $release ]]; then
  echo "unchanged release=$previous_release source=$previous_commit" >&2
  check_shadow "$previous_release"
  exit 0
fi
[[ $release =~ ^[0-9a-f]{64}$ ]] || { echo 'invalid build result' >&2; exit 1; }
dest=$(bash "$here/mm-release-upload.sh" "$out/$release" "$host")
[[ $dest =~ ^/var/tmp/mm-upload\.[A-Za-z0-9]{10}/[0-9a-f]{64}$ && ${dest##*/} == "$release" ]] || exit 1
cleanup_upload() {
  ssh -o BatchMode=yes "$host" "rm -rf -- '$(dirname "$dest")'" >/dev/null 2>&1 || true
}
trap cleanup_upload EXIT
if ssh -o BatchMode=yes "$host" "bash '$dest/bin/mm-release-install.sh' --release '$dest' $activate"; then
  :
else
  install_status=$?
  # Activation can fail after the installed release has become current.
  # Capture the selected release and any usable Shadow status in that case.
  if [[ -n $instance ]]; then
    check_shadow "$release" || true
  fi
  exit "$install_status"
fi
if [[ -n $activate ]]; then
  check_shadow "$release"
fi
