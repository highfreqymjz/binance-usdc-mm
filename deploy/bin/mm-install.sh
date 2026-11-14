#!/usr/bin/env bash
# Build and install the PUBLIC READ-ONLY shadow and census tools.
#
# usage: deploy/bin/mm-install.sh [--dry-run] [--no-build] [--prefix /opt/mm]
#          [--unit-dir /etc/systemd/system] [--config-dir /etc/mm] [--state-root /var/lib/mm]
#          [--user mm] [--target-dir DIR]
#
# 1. build the public/read-only connector binary and the explicitly
#    feature-gated offline operator binary (skipped with --no-build; never as root);
# 2. installs the live binary, offline operator binary, wrappers and tools, examples, census
#    collector and the two systemd units (paths rewritten to the options above);
# 3. creates the state and config directories when missing.
# It never runs systemctl enable/start/restart, never deletes anything, never
# overwrites a file in the config or state directories; it prints the next steps.
# --with-live-orders explicitly opts into a connector binary that contains
# signed order transport. --dry-run prints every command instead of running it.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
prefix=/opt/mm
unit_dir=/etc/systemd/system
config_dir=/etc/mm
state_root=/var/lib/mm
user=mm
dry=0
build=1
with_live_orders=0
target=${CARGO_TARGET_DIR:-$repo/target}

while (($#)); do
  case $1 in
    --dry-run) dry=1 ;;
    --no-build) build=0 ;;
    --with-live-orders) with_live_orders=1 ;;
    --prefix) prefix=$2; shift ;;
    --unit-dir) unit_dir=$2; shift ;;
    --config-dir) config_dir=$2; shift ;;
    --state-root) state_root=$2; shift ;;
    --user) user=$2; shift ;;
    --target-dir) target=$2; shift ;;
    -h | --help) sed -n '2,17p' "$0"; exit 0 ;;
    *) echo "mm-install: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done

run() {
  if ((dry)); then
    printf '+'
    printf ' %q' "$@"
    printf '\n'
  else
    "$@"
  fi
}
# Write a file through a temporary name, so a running service never sees half of it.
put() { # mode src dst
  run install -m "$1" "$2" "$3.new"
  run mv -f "$3.new" "$3"
}
mkdir_if_missing() { # mode dir [owned by the service user]
  if [[ -d $2 ]]; then
    echo "mm-install: keeping existing $2"
  elif [[ ${3:-} == owned && $EUID -eq 0 ]]; then
    run install -d -m "$1" -o "$user" -g "$user" "$2"
  else
    run install -d -m "$1" "$2"
  fi
}

bin=$target/release/exchange-connectors
offline_bin=$target/release/exchange-offline
economics_bin=$target/release/account-economics
if ((build)); then
  if [[ $EUID -eq 0 ]] && ((!dry)); then
    echo "mm-install: not building as root. Build as your user first:" >&2
    if ((with_live_orders)); then
      echo "  cargo build --locked --release -p exchange-connectors --no-default-features --features live-orders" >&2
    else
      echo "  cargo build --locked --release -p exchange-connectors --no-default-features" >&2
    fi
    echo "  cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline" >&2
    echo "  cargo build --locked --release -p mm-sim --bin account-economics" >&2
    echo "then: sudo $0 --no-build" >&2
    exit 1
  fi
  live_feature_args=()
  if ((with_live_orders)); then live_feature_args+=(--features live-orders); fi
  run env CARGO_TARGET_DIR="$target" cargo build --locked --release -p exchange-connectors \
    --no-default-features ${live_feature_args[@]+"${live_feature_args[@]}"} --manifest-path "$repo/Cargo.toml"
  run env CARGO_TARGET_DIR="$target" cargo build --locked --release -p exchange-connectors \
    --no-default-features --features offline-tools --bin exchange-offline --manifest-path "$repo/Cargo.toml"
  run env CARGO_TARGET_DIR="$target" cargo build --locked --release -p mm-sim \
    --bin account-economics --manifest-path "$repo/Cargo.toml"
fi
if ((!dry)) && [[ ! -x $bin ]]; then
  echo "mm-install: $bin is missing; build it first (or pass --target-dir)" >&2
  exit 1
fi
if ((!dry)) && [[ ! -x $offline_bin ]]; then
  echo "mm-install: $offline_bin is missing; build it with --no-default-features --features offline-tools --bin exchange-offline" >&2
  exit 1
fi
if ((!dry)) && [[ ! -x $economics_bin ]]; then
  echo "mm-install: $economics_bin is missing; build it with -p mm-sim --bin account-economics" >&2
  exit 1
fi
if ! id -u "$user" >/dev/null 2>&1; then
  echo "mm-install: user '$user' does not exist. Create it first, for example:" >&2
  echo "  sudo useradd --system --home-dir $state_root --shell /usr/sbin/nologin $user" >&2
  ((dry)) || exit 1
fi

mkdir_if_missing 0755 "$prefix"
for d in bin share share/examples share/deploy share/docs census census/venues; do
  mkdir_if_missing 0755 "$prefix/$d"
done
put 0755 "$bin" "$prefix/bin/exchange-connectors"
put 0755 "$offline_bin" "$prefix/bin/exchange-offline"
put 0755 "$economics_bin" "$prefix/bin/account-economics"
for f in mm-shadow-run mm-decision-shadow-run mm-shadow-stop mm-mkconfig.py mm-report.py mm-preflight.sh; do
  put 0755 "$repo/deploy/bin/$f" "$prefix/bin/$f"
done
for f in binance-shadow.json BINANCE_FIRST_CONNECT_CHECKLIST.md README.md; do
  put 0644 "$repo/examples/$f" "$prefix/share/examples/$f"
done
put 0644 "$repo/deploy/README.md" "$prefix/share/deploy/README.md"
for f in OPERATIONS.md IMPLEMENTATION_STATUS.md FINAL_SYSTEM_DESIGN.md RUNTIME_BOUNDARIES.md; do
  put 0644 "$repo/docs/$f" "$prefix/share/docs/$f"
done
for f in "$repo"/tools/market-census/{collect,record_l2,l2book}.py "$repo"/tools/market-census/README.md; do
  put 0644 "$f" "$prefix/census/$(basename "$f")"
done
for f in "$repo"/tools/market-census/venues/{__init__,base,common,binance_usdm}.py; do
  put 0644 "$f" "$prefix/census/venues/$(basename "$f")"
done

mkdir_if_missing 0755 "$unit_dir"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for unit in mm-shadow@.service mm-decision-shadow@.service mm-census.service; do
  sed -e "s#/opt/mm#$prefix#g" -e "s#/var/lib/mm#$state_root#g" -e "s#/etc/mm#$config_dir#g" \
    -e "s#^User=mm\$#User=$user#" -e "s#^Group=mm\$#Group=$user#" \
    "$repo/deploy/systemd/$unit" >"$tmp/$unit"
  put 0644 "$tmp/$unit" "$unit_dir/$unit"
done

mkdir_if_missing 0755 "$config_dir"
mkdir_if_missing 0750 "$state_root" owned
mkdir_if_missing 0750 "$state_root/census" owned
for example in shadow census; do
  target_file=$config_dir/$example.env.example
  if [[ -e $target_file ]]; then
    echo "mm-install: keeping existing $target_file"
    continue
  fi
  if [[ $example == shadow ]]; then
    printf '# Copy to %s/<instance>.env, e.g. binance-BTCUSDC.env\nVENUE=binance\nSYMBOL=BTCUSDC\nENVIRONMENT=live\n# TAIL_POLICY=repair-torn   (only for one start after a torn WAL tail; remove afterwards)\n' "$config_dir" >"$tmp/$example"
  else
    printf '# Copy to %s/census.env\nCENSUS_HOURS=120\nCENSUS_SYMBOLS=BTCUSDC\n' "$config_dir" >"$tmp/$example"
  fi
  put 0644 "$tmp/$example" "$target_file"
done

version=$tmp/VERSION
{
  echo "commit $(git -C "$repo" rev-parse HEAD 2>/dev/null || echo unknown)"
  if [[ -f $bin ]]; then
    echo "exchange-connectors sha256 $( (sha256sum "$bin" 2>/dev/null || shasum -a 256 "$bin") | cut -d' ' -f1)"
  fi
  if [[ -f $offline_bin ]]; then
    echo "exchange-offline sha256 $( (sha256sum "$offline_bin" 2>/dev/null || shasum -a 256 "$offline_bin") | cut -d' ' -f1)"
  fi
  echo "installed $(date -u +%Y-%m-%dT%H:%M:%SZ)"
} >"$version"
put 0644 "$version" "$prefix/share/VERSION"

if command -v systemctl >/dev/null 2>&1; then
  running=$(systemctl list-units 'mm-shadow@*' --state=active --no-legend --plain 2>/dev/null | awk '{print $1}' || true)
  if [[ -n $running ]]; then
    echo
    echo "mm-install: running instances keep the old binary until restarted:"
    echo "$running" | sed 's/^/  /'
    echo "  Before restarting them read the upgrade section of $prefix/share/examples/README.md"
    echo "  (a state version change needs wal-checkpoint first)."
  fi
fi

cat <<EOF

Installed under $prefix (nothing was enabled or started). Next steps:
  sudo systemctl daemon-reload
  (cd $repo && sudo deploy/bin/mm-preflight.sh --bin $bin --offline-bin $offline_bin --state-root $state_root)
  # one shadow instance (see $prefix/share/deploy/README.md):
  sudo -u $user mkdir -m 0750 $state_root/binance-BTCUSDC
  sudo -u $user $prefix/bin/exchange-connectors --venue binance --environment live --symbol BTCUSDC \\
    query instruments --state-dir $state_root/binance-BTCUSDC > /tmp/instruments.json
  sudo -u $user $prefix/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC --instruments /tmp/instruments.json \\
    --example $prefix/share/examples/binance-shadow.json --out $state_root/binance-BTCUSDC
  sudo cp $config_dir/shadow.env.example $config_dir/binance-BTCUSDC.env
  sudo systemctl enable --now mm-shadow@binance-BTCUSDC
  # Decision Shadow is separate and requires an accepted, hash-bound ModelRelease:
  # sudo systemctl enable --now mm-decision-shadow@binance-BTCUSDC-decision
  # census:
  sudo systemctl enable --now mm-census
EOF
