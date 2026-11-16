#!/usr/bin/env bash
# Install an immutable release on the server and switch `current` to it
# atomically (final design §15.6). Never builds; never overwrites a release.
#
# usage: mm-release-install.sh --release DIR [--prefix /opt/mm] [--switch] [--unit-dir /etc/systemd/system]
#        mm-release-install.sh --rollback SHA [--prefix /opt/mm]
#
# 1. verifies DIR/manifest.json: every listed file's sha256, the release sha
#    (sha256 of manifest.json = the directory name) and the host architecture;
# 2. copies it to PREFIX/releases/<sha>/ (refused if present and different);
# 3. with --switch: PREFIX/current -> releases/<sha> by an atomic rename, and
#    installs the systemd units from the release. It never stops or starts a
#    service: stop Real first (cancel/reconcile, §15.6 step 2), switch, then
#    start Shadow; Real only after its separate authorization.
set -euo pipefail
prefix=/opt/mm
unit_dir=/etc/systemd/system
release=
rollback=
switch=0
while (($#)); do
  case $1 in
    --release) release=$2; shift ;;
    --rollback) rollback=$2; shift ;;
    --prefix) prefix=$2; shift ;;
    --unit-dir) unit_dir=$2; shift ;;
    --switch) switch=1 ;;
    -h | --help) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "mm-release-install: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
atomic_link() { # target link
  ln -sfn "$1" "$2.new"
  mv -T "$2.new" "$2"
}
if [[ -n $rollback ]]; then
  [[ -d $prefix/releases/$rollback ]] || { echo "mm-release-install: no release $rollback" >&2; exit 1; }
  atomic_link "releases/$rollback" "$prefix/current"
  echo "current -> releases/$rollback (orders, accounts and WAL are not rolled back)"
  exit 0
fi
[[ -n $release && -f $release/manifest.json ]] || { echo "mm-release-install: --release DIR with manifest.json required" >&2; exit 64; }
sha=$(sha256sum "$release/manifest.json" | cut -d' ' -f1)
python3 -I - "$release" "$(uname -m)" <<'PY'
import hashlib, json, os, sys
root, machine = sys.argv[1], sys.argv[2]
m = json.load(open(os.path.join(root, "manifest.json")))
if m.get("schema") != "mm-release-v1":
    sys.exit("unknown release manifest schema")
if not m["target_triple"].startswith(machine):
    sys.exit(f"release built for {m['target_triple']}, host is {machine}")
for rel, digest in m["files"].items():
    p = os.path.join(root, rel)
    if hashlib.sha256(open(p, "rb").read()).hexdigest() != digest:
        sys.exit(f"sha256 mismatch: {rel}")
if not m.get("source_clean"):
    print("warning: release built from a dirty source tree", file=sys.stderr)
PY
dest=$prefix/releases/$sha
if [[ -e $dest ]]; then
  cmp -s "$dest/manifest.json" "$release/manifest.json" || { echo "mm-release-install: $dest differs; refusing" >&2; exit 1; }
else
  install -d -m 0755 "$prefix/releases"
  cp -a "$release" "$dest.tmp"
  mv -T "$dest.tmp" "$dest"
fi
echo "installed releases/$sha"
if ((switch)); then
  for u in "$dest"/systemd/*.service; do
    install -m 0644 "$u" "$unit_dir/$(basename "$u").new"
    mv -f "$unit_dir/$(basename "$u").new" "$unit_dir/$(basename "$u")"
  done
  atomic_link "releases/$sha" "$prefix/current"
  echo "current -> releases/$sha; run: sudo systemctl daemon-reload (services were not restarted)"
fi
