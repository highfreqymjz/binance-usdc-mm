#!/usr/bin/env bash
# Internal release build. The operator supplies only the target host.
set -euo pipefail
[[ $# == 2 ]] || exit 64
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
# Compile only the committed main tree. The shared editing directory
# is never a build input. No Git worktree, index, credentials or local data.
source_repo=$repo
commit=$(git -C "$source_repo" rev-parse --verify 'refs/heads/main^{commit}')
[[ $(git -C "$source_repo" symbolic-ref HEAD) == refs/heads/main ]] || exit 1
git -C "$source_repo" diff --quiet "$commit" -- deploy || exit 1
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
git -C "$source_repo" archive --format=tar "$commit" | tar -xf - -C "$repo"
verify_source() {
  python3 -I - "$source_repo" "$commit" "$repo" <<'VERIFY'
import hashlib, pathlib, subprocess, sys
source, commit, root = sys.argv[1:]
root = pathlib.Path(root)
tree = subprocess.check_output(["git","-C",source,"ls-tree","-rz",commit])
expected = set()
for entry in tree.split(b"\0"):
    if not entry: continue
    meta, name = entry.split(b"\t",1)
    mode, kind, oid = meta.split()
    path = root / name.decode()
    if kind != b"blob" or mode not in (b"100644", b"100755") or path.is_symlink():
        raise SystemExit("unsupported release source type")
    data = path.read_bytes()
    digest = hashlib.sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()
    if digest != oid.decode() or bool(path.stat().st_mode & 0o111) != (mode == b"100755"):
        raise SystemExit("release input differs from pinned commit")
    expected.add(path)
if expected != {p for p in root.rglob("*") if p.is_symlink() or not p.is_dir()}:
    raise SystemExit("untracked release input")
VERIFY
  [[ $(git -C "$source_repo" rev-parse HEAD) == "$commit" ]]
  git -C "$source_repo" diff --quiet "$commit" -- deploy
}
verify_source
cd "$repo"
toolchain=$(cat "$repo/deploy/rust-version")
triple=$1
glibc=$2
[[ $toolchain =~ ^[0-9]+[.][0-9]+[.][0-9]+$ &&
   $triple =~ ^(x86_64|aarch64)-unknown-linux-gnu$ && $glibc =~ ^[0-9]+[.][0-9]+$ ]] || exit 64
target=$source_repo/target
out=$target/mm-releases
cross=1
sha() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$1"; }
clean=true
host=$(rustc +"$toolchain" -vV | sed -n 's/^host: //p')
compiler=$(rustc +"$toolchain" -V)
[[ $compiler == "rustc $toolchain "* ]] || { echo "mm-release-build: compiler does not match pinned version" >&2; exit 1; }
build_command=build
zig_version=
zigbuild_version=
if [[ $host == "$triple" && $(getconf GNU_LIBC_VERSION) == "glibc $glibc" ]]; then
  cross=0
else
  zig_version=$(zig version)
  zigbuild_version=$(cargo-zigbuild --version)
  build_command=zigbuild
fi
sysroot=$(rustc +"$toolchain" --print sysroot)
readobj="$sysroot/lib/rustlib/$host/bin/llvm-readobj"
[[ -x $readobj ]] || { echo "mm-release-build: pinned toolchain needs llvm-tools for ELF/ABI verification" >&2; exit 1; }
build_started=$SECONDS
build_target=$triple
[[ $cross == 0 ]] || build_target="$triple.$glibc"
# build.rs independently queries Git for the hash and dirty flag.
# Only the build subprocess sees this private index. Never refresh the
# developer index or register another checkout.
stage=$(mktemp -d)
trap 'rm -rf "$repo" "$stage"' EXIT
(
export GIT_DIR=$(git -C "$source_repo" rev-parse --absolute-git-dir)
export GIT_INDEX_FILE="$stage/build.index" GIT_WORK_TREE="$repo"
git read-tree "$commit"
[[ -z $(git status --porcelain) ]] || exit 1
env CARGO_TARGET_DIR="$target" cargo +"$toolchain" "$build_command" --target "$build_target" --locked --offline --release -p exchange-connectors \
  --bin exchange-connectors --manifest-path "$repo/Cargo.toml"
)
rm -f "$stage/build.index"
mkdir -p "$stage/bin" "$stage/systemd"
install -m 0755 "$target/$triple/release/exchange-connectors" "$stage/bin/exchange-connectors"
build_elapsed=$((SECONDS - build_started))
install -m 0644 "$repo/deploy/live.json" "$stage/live.json"
for f in mm-service mm-mkconfig.py mm-release-manifest.py mm-release-install.sh; do
  install -m 0755 "$repo/deploy/bin/$f" "$stage/bin/$f"
done
for u in "$repo"/deploy/systemd/*.service; do
  install -m 0644 "$u" "$stage/systemd/"
done
verify_source
python3 -I "$repo/deploy/bin/mm-release-abi.py" --readobj "$readobj" --target "$triple" --glibc "$glibc" \
  "$stage/bin/exchange-connectors" > "$stage/abi.json"
python3 -I - "$stage" "$host" "$cross" "$zig_version" "$zigbuild_version" "$build_target" "$build_elapsed" <<'PY'
import json, platform, sys
from pathlib import Path
stage, host, cross, zig, zigbuild, target, build_seconds = sys.argv[1:]
data = {"schema": "mm-build-provenance-v3", "host_triple": host,
        "host_system": platform.system(), "cross_zig": cross == "1",
        "zig_version": zig or None, "cargo_zigbuild_version": zigbuild or None,
        "build_target": target, "cargo_profile": "release", "cargo_locked": True, "cargo_offline": True,
        "build_seconds": int(build_seconds),
        "runtime_binary_bytes": {"exchange-connectors": (Path(stage) / "bin/exchange-connectors").stat().st_size},
        "target_runtime_verified": False}
(Path(stage) / "build-provenance.json").write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
PY
python3 -I - "$stage" "$commit" "$clean" "$(sha "$repo/Cargo.lock")" "$(rustc +"$toolchain" -V)" \
  "$triple" <<'PY'
import hashlib, json, os, sys, datetime
stage, commit, clean, lock, rustc, triple = sys.argv[1:]
files = {}
for root, _, names in os.walk(stage):
    for n in sorted(names):
        p = os.path.join(root, n)
        files[os.path.relpath(p, stage)] = hashlib.sha256(open(p, 'rb').read()).hexdigest()
manifest = {
    "schema": "mm-release-v4",
    "source_commit": commit,
    "source_clean": clean == "true",
    "cargo_lock_sha256": lock,
    "rustc": rustc,
    "target_triple": triple,
    "files": files,
    "built_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
}
open(os.path.join(stage, "manifest.json"), "w").write(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
PY
release=$(sha "$stage/manifest.json")
machine=${triple%%-*}
python3 -I "$repo/deploy/bin/mm-release-manifest.py" "$stage" --expected "$release" --machine "$machine" --production >/dev/null
mkdir -p "$out"
if [[ -e $out/$release ]]; then
  echo "mm-release-build: $out/$release exists (immutable); not overwritten" >&2
  exit 1
fi
publish=$(mktemp -d "$out/.build-XXXXXXXX")
trap 'rm -rf "$repo" "$stage" "$publish"' EXIT
cp -a "$stage/." "$publish/"
python3 -I "$repo/deploy/bin/mm-release-manifest.py" "$publish" --expected "$release" --machine "$machine" --production >/dev/null
verify_source
python3 -I - "$publish" "$out/$release" <<'PY'
import os, sys
if os.path.lexists(sys.argv[2]):
    raise SystemExit("immutable release already exists")
os.rename(sys.argv[1], sys.argv[2])
PY
echo "$release"
