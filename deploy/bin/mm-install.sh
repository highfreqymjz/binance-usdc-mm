#!/usr/bin/env bash
# Build and install an immutable Release under $prefix/releases/<sha>/.
#
# Development / non-production install only. A live server installs an
# immutable release built elsewhere (deploy/bin/mm-release-build.sh on a
# matching build host, deploy/bin/mm-release-install.sh on the server;
# final design §15.6): never compile on the market-making server.
#
# usage: deploy/bin/mm-install.sh [--dry-run] [--build-here] [--no-build] [--prefix /opt/mm]
#          [--unit-dir /etc/systemd/system] [--config-dir /etc/mm] [--state-root /var/lib/mm]
#          [--user mm] [--target-dir DIR]
#
# 1. build the default live binary and the explicitly feature-gated offline operator
#    binary (skipped with --no-build; never as root);
# 2. install them under releases/<sha>/ (immutable), atomically switch
#    $prefix/current -> releases/<sha>, install Shadow/Real/watchdog launchers,
#    systemd units and the offline operator; no independent long-running
#    research collector;
# 3. create the state, config, model and log directories when missing.
# It never runs systemctl enable/start/restart, never deletes anything, never
# overwrites a file in the config or state directories; it prints the next steps.
# --dry-run prints every command instead of running it.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
prefix=/opt/mm
unit_dir=/etc/systemd/system
config_dir=/etc/mm
state_root=/var/lib/mm
user=mm
dry=0
build=0
target=${CARGO_TARGET_DIR:-$repo/target}

while (($#)); do
  case $1 in
    --dry-run) dry=1 ;;
    --no-build) build=0 ;;
    --build-here) build=1 ;;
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
if ((build)); then
  if [[ $EUID -eq 0 ]] && ((!dry)); then
    echo "mm-install: not building as root. Build as your user first:" >&2
    echo "  cargo build --locked --release -p exchange-connectors" >&2
    echo "  cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline" >&2
    echo "then: sudo $0 --no-build" >&2
    exit 1
  fi
  run env CARGO_TARGET_DIR="$target" cargo build --locked --release -p exchange-connectors \
    --manifest-path "$repo/Cargo.toml"
  run env CARGO_TARGET_DIR="$target" cargo build --locked --release -p exchange-connectors \
    --no-default-features --features offline-tools --bin exchange-offline --manifest-path "$repo/Cargo.toml"
fi
if ((!dry)) && [[ ! -x $bin ]]; then
  echo "mm-install: $bin is missing; build it first (or pass --target-dir)" >&2
  exit 1
fi
if ((!dry)) && [[ ! -x $offline_bin ]]; then
  echo "mm-install: $offline_bin is missing; build it with --no-default-features --features offline-tools --bin exchange-offline" >&2
  exit 1
fi
if ! id -u "$user" >/dev/null 2>&1; then
  echo "mm-install: user '$user' does not exist. Create it first, for example:" >&2
  echo "  sudo useradd --system --home-dir $state_root --shell /usr/sbin/nologin $user" >&2
  ((dry)) || exit 1
fi

# Immutable Release directory: releases/<sha>/bin/ + manifest.json.
sha=$( (sha256sum "$bin" 2>/dev/null || shasum -a 256 "$bin") | cut -d' ' -f1)
offline_sha=$( (sha256sum "$offline_bin" 2>/dev/null || shasum -a 256 "$offline_bin") | cut -d' ' -f1)
release_dir=$prefix/releases/$sha
current=$prefix/current

mkdir_if_missing 0755 "$prefix/bin"
mkdir_if_missing 0755 "$release_dir/bin"
put 0755 "$bin" "$release_dir/bin/exchange-connectors"
put 0755 "$offline_bin" "$release_dir/bin/exchange-offline"
for f in mm-shadow-run mm-shadow-stop mm mm-real-run mm-real-stop mm-watchdog-run mm-watchdog-stop mm-mkconfig.py mm-report.py mm-preflight.sh; do
  put 0755 "$repo/deploy/bin/$f" "$release_dir/bin/$f"
done
# Manifest: binds code SHA to this Release. The model SHA and risk mandate
# identity are added at model installation time; this manifest records the
# binary identity only.
manifest_dir=$(mktemp -d)
trap 'rm -rf "$manifest_dir"' EXIT
manifest=$manifest_dir/MANIFEST
{
  echo "{"
  echo "  \"schema\": \"immutable-release-1\","
  echo "  \"release_dir\": \"$release_dir\","
  echo "  \"binary_sha256\": \"$sha\","
  echo "  \"exchange-connectors\": \"$sha\","
  echo "  \"exchange-offline\": \"$offline_sha\","
  echo "  \"commit\": \"$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo unknown)\","
  echo "  \"installed\": \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\""
  echo "}"
} >"$manifest"
put 0644 "$manifest" "$release_dir/manifest.json"

# Atomic current symlink switch: never point a running service at half of a
# new Release. A running unit keeps the old binary until restarted.
tmp_link=$current.new.$$
run ln -sfn "$release_dir" "$tmp_link"
run mv -f -T "$tmp_link" "$current"

# Shared runtime binaries (launchers) live under current/bin.
for f in mm-shadow-run mm-shadow-stop mm mm-real-run mm-real-stop mm-watchdog-run mm-watchdog-stop mm-mkconfig.py mm-report.py mm-preflight.sh; do
  run ln -sfn "$current/bin/$f" "$prefix/bin/$f"
done

mkdir_if_missing 0755 "$prefix/share"
for d in examples deploy docs; do
  mkdir_if_missing 0755 "$prefix/share/$d"
done
for f in binance-shadow.json BINANCE_FIRST_CONNECT_CHECKLIST.md binance-real.env.example README.md; do
  put 0644 "$repo/examples/$f" "$prefix/share/examples/$f"
done
put 0644 "$repo/deploy/README.md" "$prefix/share/deploy/README.md"
for f in OPERATIONS.md IMPLEMENTATION_STATUS.md FINAL_SYSTEM_DESIGN.md; do
  put 0644 "$repo/docs/$f" "$prefix/share/docs/$f"
done

mkdir_if_missing 0755 "$unit_dir"
tmp_units=$(mktemp -d)
trap 'rm -rf "$tmp_units" "$manifest_dir"' EXIT
for unit in mm-shadow@.service mm-real@.service mm-watchdog@.service; do
  sed -e "s#/opt/mm#$prefix#g" -e "s#/var/lib/mm#$state_root#g" -e "s#/etc/mm#$config_dir#g" \
    -e "s#^User=mm\$#User=$user#" -e "s#^Group=mm\$#Group=$user#" \
    "$repo/deploy/systemd/$unit" >"$tmp_units/$unit"
  put 0644 "$tmp_units/$unit" "$unit_dir/$unit"
done

mkdir_if_missing 0755 "$config_dir"
mkdir_if_missing 0750 "$state_root" owned
target_file=$config_dir/shadow.env.example
if [[ -e $target_file ]]; then
  echo "mm-install: keeping existing $target_file"
else
  printf '# Copy to %s/<instance>.env, e.g. binance-BTCUSDC.env\nVENUE=binance\nSYMBOL=BTCUSDC\nENVIRONMENT=live\n# TAIL_POLICY=repair-torn   (only for one start after a torn WAL tail; remove afterwards)\n' "$config_dir" >"$tmp_units/shadow"
  put 0644 "$tmp_units/shadow" "$target_file"
fi
target_file=$config_dir/real.env.example
if [[ -e $target_file ]]; then
  echo "mm-install: keeping existing $target_file"
else
  printf '# Copy to /etc/mm/<instance>.env, e.g. /etc/mm/binance-BTCUSDC.env\n# chmod 0600 and owned by mm. Never commit this file.\nVENUE=binance\nSYMBOL=BTCUSDC\nENVIRONMENT=live\n# BINANCE_API_KEY and BINANCE_API_SECRET are read from this file by the\n# service process. Do not put them anywhere else; grant no withdrawal or\n# transfer permission to this key.\n# BINANCE_API_KEY=\n# BINANCE_API_SECRET=\n# Optional tail policy used only with --resume after a torn WAL tail.\n# TAIL_POLICY=repair-torn\n' "$config_dir" >"$tmp_units/real"
  put 0644 "$tmp_units/real" "$target_file"
fi

# Production directory contract (FINAL_SYSTEM_DESIGN §15.6). Directories are
# created empty; the instance config and model Release are written by hand
# before the first start.
mkdir_if_missing 0755 "$state_root/model" owned
mkdir_if_missing 0750 "$state_root/logs/rolling" owned
mkdir_if_missing 0750 "$state_root/logs/incidents" owned
mkdir_if_missing 0750 "$state_root/logs/reports" owned

if command -v systemctl >/dev/null 2>&1; then
  running=$(systemctl list-units 'mm-shadow@* mm-real@* mm-watchdog@*' --state=active --no-legend --plain 2>/dev/null | awk '{print $1}' || true)
  if [[ -n $running ]]; then
    echo
    echo "mm-install: running instances keep the old binary until restarted:"
    echo "$running" | sed 's/^/  /'
    echo "  Before restarting them read the upgrade section of $prefix/share/examples/README.md"
    echo "  (a state version change needs wal-checkpoint first)."
  fi
fi

cat <<EOF

Installed immutable Release $sha under $release_dir (nothing was enabled or started).
  $current -> $release_dir
Next steps:
  sudo systemctl daemon-reload
  (cd $repo && sudo deploy/bin/mm-preflight.sh --bin $current/bin/exchange-connectors --offline-bin $current/bin/exchange-offline --state-root $state_root)
  # one shadow instance (see $prefix/share/deploy/README.md):
  sudo -u $user mkdir -m 0750 $state_root/binance-BTCUSDC
  sudo -u $user $current/bin/exchange-connectors --venue binance --environment live --symbol BTCUSDC \\
    query instruments --state-dir $state_root/binance-BTCUSDC > /tmp/instruments.json
  sudo -u $user $current/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC --instruments /tmp/instruments.json \\
    --example $prefix/share/examples/binance-shadow.json --out $state_root/binance-BTCUSDC
  sudo cp $config_dir/shadow.env.example $config_dir/binance-BTCUSDC.env
  sudo systemctl enable --now mm-shadow@binance-BTCUSDC
  # Without model_release_file the shadow collects read-only and reports
  # ModelUnavailable. To log no-send QVI candidates, put a verified release in
  # $state_root/binance-BTCUSDC and set model_release_file {path, sha256,
  # maximum_bytes} in its config.json, then restart the unit.
  # Real instance: only after the user has explicitly authorized account,
  # capital, risk mandate and exit policy on this host:
  #   sudo -u $user mkdir -m 0750 $state_root/binance-BTCUSDC-real
  #   sudo cp $config_dir/real.env.example $config_dir/binance-BTCUSDC-real.env
  #   sudo chmod 0600 $config_dir/binance-BTCUSDC-real.env
  #   # fill in BINANCE_API_KEY / BINANCE_API_SECRET, then write config.json
  #   # with model_release_file and execution (private feed +
  #   # durable-before-send), then:
  #   sudo systemctl enable --now mm-real@binance-BTCUSDC-real
  # Watchdog: independent emergency takeover for this instance. Start only
  # after the Real instance is running and its config is finalized:
  #   sudo systemctl enable --now mm-watchdog@binance-BTCUSDC-real
  # The watchdog uses its own emergency WALs under
  # $state_root/binance-BTCUSDC-real/emergency/ and can only cancel/reduce/
  # reconcile — never post or amend.
