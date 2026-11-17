#!/usr/bin/env bash
# Build one immutable release on a build host whose CPU architecture/ABI
# matches the target Linux server (final design §15.6). Never run this on
# the live market-making server.
#
# usage: deploy/bin/mm-release-build.sh --out DIR --toolchain VERSION [--model-release FILE] [--target-dir DIR]
#
# Produces DIR/<release_sha>/ with bin/exchange-connectors, bin/exchange-offline,
# the deploy launchers and manifest.json:
#   source commit, clean-tree flag, Cargo.lock sha256, rustc version, target
#   triple, binary sha256s, optional model_release sha256, built_at.
# release_sha is the sha256 of manifest.json. Dynamic exchange facts are not
# part of a release: the service queries them at start.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
out=
model=
toolchain=
target=${CARGO_TARGET_DIR:-$repo/target}
while (($#)); do
  case $1 in
    --out) out=$2; shift ;;
    --model-release) model=$2; shift ;;
    --toolchain) toolchain=$2; shift ;;
    --target-dir) target=$2; shift ;;
    -h | --help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "mm-release-build: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
[[ -n $out ]] || { echo "mm-release-build: --out is required" >&2; exit 64; }
[[ $toolchain =~ ^[0-9]+[.][0-9]+[.][0-9]+$ ]] || { echo "mm-release-build: --toolchain requires an exact Rust version" >&2; exit 64; }
if [[ $(uname -s) != Linux ]]; then
  echo "mm-release-build: build on a Linux host matching the server, not $(uname -s)" >&2
  exit 1
fi
sha() { sha256sum "$1" | cut -d' ' -f1; }
commit=$(git -C "$repo" rev-parse HEAD)
clean=true
[[ -z $(git -C "$repo" status --porcelain) ]] || { echo "mm-release-build: commit source changes and remove untracked inputs before production build" >&2; exit 1; }
triple=$(rustc +"$toolchain" -vV | sed -n 's/^host: //p')
[[ $triple == *-linux-* ]] || { echo "mm-release-build: Rust host is not Linux" >&2; exit 1; }
env CARGO_TARGET_DIR="$target" cargo +"$toolchain" build --target "$triple" --locked --release -p exchange-connectors \
  --manifest-path "$repo/Cargo.toml"
env CARGO_TARGET_DIR="$target" cargo +"$toolchain" build --target "$triple" --locked --release -p exchange-connectors \
  --no-default-features --features offline-tools --bin exchange-offline --manifest-path "$repo/Cargo.toml"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin" "$stage/systemd"
install -m 0755 "$target/$triple/release/exchange-connectors" "$stage/bin/exchange-connectors"
install -m 0755 "$target/$triple/release/exchange-offline" "$stage/bin/exchange-offline"
for f in mm-shadow-run mm-shadow-stop mm-real-run mm-real-stop mm-watchdog-run mm-watchdog-stop mm mm-mkconfig.py mm-report.py mm-preflight.sh mm-release-manifest.py mm-release-install.sh; do
  install -m 0755 "$repo/deploy/bin/$f" "$stage/bin/$f"
done
for u in "$repo"/deploy/systemd/*.service; do
  install -m 0644 "$u" "$stage/systemd/"
done
model_sha=null
if [[ -n $model ]]; then
  install -m 0644 "$model" "$stage/model-release.json"
  model_sha="\"$(sha "$stage/model-release.json")\""
fi
[[ $(git -C "$repo" rev-parse HEAD) == "$commit" && -z $(git -C "$repo" status --porcelain) ]] || { echo "mm-release-build: source changed during build" >&2; exit 1; }
python3 -I - "$stage" "$commit" "$clean" "$(sha "$repo/Cargo.lock")" "$(rustc +"$toolchain" -V)" \
  "$triple" "$model_sha" <<'PY'
import hashlib, json, os, sys, datetime
stage, commit, clean, lock, rustc, triple, model = sys.argv[1:8]
files = {}
for root, _, names in os.walk(stage):
    for n in sorted(names):
        p = os.path.join(root, n)
        files[os.path.relpath(p, stage)] = hashlib.sha256(open(p, 'rb').read()).hexdigest()
manifest = {
    "schema": "mm-release-v1",
    "source_commit": commit,
    "source_clean": clean == "true",
    "cargo_lock_sha256": lock,
    "rustc": rustc,
    "target_triple": triple,
    "files": files,
    "model_release_sha256": json.loads(model),
    "built_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
}
open(os.path.join(stage, "manifest.json"), "w").write(json.dumps(manifest, indent=2, sort_keys=True) + "\n")
PY
release=$(sha "$stage/manifest.json")
python3 -I "$repo/deploy/bin/mm-release-manifest.py" "$stage" --expected "$release" --machine "$(uname -m)" --production >/dev/null
mkdir -p "$out"
if [[ -e $out/$release ]]; then
  echo "mm-release-build: $out/$release exists (immutable); not overwritten" >&2
  exit 1
fi
publish=$(mktemp -d "$out/.build-XXXXXXXX")
trap 'rm -rf "$stage" "$publish"' EXIT
cp -a "$stage/." "$publish/"
python3 -I "$repo/deploy/bin/mm-release-manifest.py" "$publish" --expected "$release" --machine "$(uname -m)" --production >/dev/null
mv -T "$publish" "$out/$release"
echo "$release"
