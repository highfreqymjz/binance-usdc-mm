#!/usr/bin/env bash
# Build one immutable Linux release with a native or explicit Zig cross
# toolchain (final design §15.6). Never build on the live server.
#
# usage: mm-release-build.sh --out DIR --toolchain VERSION
#        [--deployed-commit SHA]
#        [--target-dir DIR] [--cross-zig --target TRIPLE --glibc-version X.Y]
#
# Produces DIR/<release_sha>/ with bin/exchange-connectors,
# the deploy launchers and manifest.json:
#   source commit, clean-tree flag, Cargo.lock sha256, rustc version, target
#   triple, binary sha256s, built_at.
# release_sha is the sha256 of manifest.json. Dynamic exchange facts are not
# part of a release: the service queries them at start.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
out=
toolchain=
target=${CARGO_TARGET_DIR:-$repo/target}
triple=
cross=0
glibc=
deployed_commit=
deployed_build_key=
while (($#)); do
  case $1 in
    --out) out=$2; shift ;;
    --deployed-build-key) deployed_build_key=$2; shift ;;
    --deployed-commit) deployed_commit=${2:?expected deployed manifest source commit}; shift ;;
    --toolchain) toolchain=$2; shift ;;
    --target-dir) target=$2; shift ;;
    --target) triple=$2; shift ;;
    --cross-zig) cross=1 ;;
    --glibc-version) glibc=$2; shift ;;
    -h | --help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "mm-release-build: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
[[ -n $out ]] || { echo "mm-release-build: --out is required" >&2; exit 64; }
if [[ -n $deployed_commit ]]; then
  [[ $deployed_commit =~ ^[0-9a-f]{40}$|^[0-9a-f]{64}$ ]] || { echo "invalid deployed commit" >&2; exit 64; }
  git -C "$repo" cat-file -e "$deployed_commit^{commit}"
  [[ -z $(git -C "$repo" status --porcelain) ]] || { echo "release comparison requires clean committed inputs" >&2; exit 1; }
fi
[[ $toolchain =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] || { echo "mm-release-build: --toolchain requires an exact Rust version" >&2; exit 64; }
if [[ $cross == 0 && $(uname -s) != Linux ]]; then
  echo "mm-release-build: non-Linux hosts require explicit --cross-zig --target and --glibc-version" >&2
  exit 1
fi
sha() { python3 -I -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())' "$1"; }
commit=$(git -C "$repo" rev-parse HEAD)
clean=true
[[ -z $(git -C "$repo" status --porcelain) ]] || { echo "mm-release-build: commit source changes and remove untracked inputs before production build" >&2; exit 1; }
host=$(rustc +"$toolchain" -vV | sed -n 's/^host: //p')
compiler=$(rustc +"$toolchain" -V)
[[ $compiler == "rustc $toolchain "* ]] || { echo "mm-release-build: compiler does not match pinned version" >&2; exit 1; }
build_command=build
zig_version=
zigbuild_version=
if [[ $cross == 1 ]]; then
  [[ $triple =~ ^(x86_64|aarch64)-unknown-linux-gnu$ && $glibc =~ ^[0-9]+[.][0-9]+$ ]] || { echo "mm-release-build: cross build requires a GNU Linux target and explicit glibc X.Y" >&2; exit 64; }
  zig_version=$(zig version)
  zigbuild_version=$(cargo-zigbuild --version)
  build_command=zigbuild
else
  [[ -z $triple || $triple == "$host" ]] || { echo "mm-release-build: non-host target requires --cross-zig" >&2; exit 64; }
  triple=$host
  [[ $triple =~ ^(x86_64|aarch64)-unknown-linux-gnu$ ]] || { echo "mm-release-build: native release requires a GNU Linux host" >&2; exit 1; }
  actual_glibc=$(getconf GNU_LIBC_VERSION)
  actual_glibc=${actual_glibc#glibc }
  [[ -z $glibc || $glibc == "$actual_glibc" ]] || { echo "mm-release-build: native glibc differs from requested ABI" >&2; exit 1; }
  glibc=$actual_glibc
fi
sysroot=$(rustc +"$toolchain" --print sysroot)
if [[ -n $deployed_commit && -n $deployed_build_key ]]; then
  build_key=$(python3 -I -c 'import hashlib,sys; print(hashlib.sha256("\n".join(sys.argv[1:]).encode()).hexdigest())' \
    "$compiler" "$triple" "$glibc" "$host" "$cross" "$zig_version" "$zigbuild_version" production)
  if [[ $build_key == "$deployed_build_key" ]]; then
    if git -C "$repo" diff --quiet --no-ext-diff "$deployed_commit" HEAD -- . \
      ':(exclude,glob)docs/**/*.md' ':(exclude)README.md' ':(exclude)deploy/README.md'; then
      echo "mm-release-build: no runtime changes since $deployed_commit; skip upload and activation" >&2
      exit 0
    else
      diff_status=$?
      [[ $diff_status == 1 ]] || exit "$diff_status"
    fi
  fi
fi
readobj="$sysroot/lib/rustlib/$host/bin/llvm-readobj"
[[ -x $readobj ]] || { echo "mm-release-build: pinned toolchain needs llvm-tools for ELF/ABI verification" >&2; exit 1; }
strip_tool="$sysroot/lib/rustlib/$host/bin/llvm-strip"
if [[ ! -x $strip_tool ]]; then
  strip_tool=$(command -v llvm-strip || command -v rust-objcopy || true)
fi
[[ -x $strip_tool ]] || { echo "mm-release-build: LLVM strip or rust-objcopy is required for Linux ELF packaging" >&2; exit 1; }
build_started=$SECONDS
build_target=$triple
[[ $cross == 0 ]] || build_target="$triple.$glibc"
env CARGO_TARGET_DIR="$target" cargo +"$toolchain" "$build_command" --target "$build_target" --locked --offline --profile production -p exchange-connectors \
  --bin exchange-connectors --manifest-path "$repo/Cargo.toml"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin" "$stage/systemd"
install -m 0755 "$target/$triple/production/exchange-connectors" "$stage/bin/exchange-connectors"
build_elapsed=$((SECONDS - build_started))
"$strip_tool" --strip-debug "$stage/bin/exchange-connectors"
for f in mm-shadow-run mm-shadow-stop mm-real-run mm-real-stop mm-watchdog-run mm-watchdog-stop mm-mkconfig.py mm-report.py mm-preflight.sh mm-release-manifest.py mm-release-install.sh; do
  install -m 0755 "$repo/deploy/bin/$f" "$stage/bin/$f"
done
for u in "$repo"/deploy/systemd/*.service; do
  install -m 0644 "$u" "$stage/systemd/"
done
[[ $(git -C "$repo" rev-parse HEAD) == "$commit" && -z $(git -C "$repo" status --porcelain) ]] || { echo "mm-release-build: source changed during build" >&2; exit 1; }
python3 -I "$repo/deploy/bin/mm-release-abi.py" --readobj "$readobj" --target "$triple" --glibc "$glibc" \
  "$stage/bin/exchange-connectors" > "$stage/abi.json"
python3 -I - "$stage" "$host" "$cross" "$zig_version" "$zigbuild_version" "$build_target" "$build_elapsed" <<'PY'
import json, platform, sys
from pathlib import Path
stage, host, cross, zig, zigbuild, target, build_seconds = sys.argv[1:]
data = {"schema": "mm-build-provenance-v2", "host_triple": host,
        "host_system": platform.system(), "cross_zig": cross == "1",
        "zig_version": zig or None, "cargo_zigbuild_version": zigbuild or None,
        "build_target": target, "cargo_profile": "production", "cargo_locked": True, "cargo_offline": True,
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
    "schema": "mm-release-v2",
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
trap 'rm -rf "$stage" "$publish"' EXIT
cp -a "$stage/." "$publish/"
python3 -I "$repo/deploy/bin/mm-release-manifest.py" "$publish" --expected "$release" --machine "$machine" --production >/dev/null
[[ $(git -C "$repo" rev-parse HEAD) == "$commit" && -z $(git -C "$repo" status --porcelain) ]] || { echo "mm-release-build: source changed during packaging" >&2; exit 1; }
python3 -I - "$publish" "$out/$release" <<'PY'
import os, sys
if os.path.lexists(sys.argv[2]):
    raise SystemExit("immutable release already exists")
os.rename(sys.argv[1], sys.argv[2])
PY
echo "$release"
