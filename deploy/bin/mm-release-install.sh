#!/usr/bin/env bash
# Install and verify an immutable Linux release.
#
#   mm-release-install.sh
#       Normal installation: every mm unit stopped, no unfinished takeover.
#       Publishes the release, installs the units and repoints current.
#   mm-release-install.sh takeover-stage
#       Only while a watchdog holds an unfinished takeover and the Trader is
#       down. Checks that this release changes neither the installed units
#       nor live.json, then publishes its directory. Switches nothing.
#   mm-release-install.sh takeover-activate ID
#       Only with every mm unit stopped and the takeover still unfinished.
#       Repoints current at the published release ID (this release, or the
#       one to roll back to). Starts nothing, never touches instance state.
set -euo pipefail
release=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
case ${1:-install} in
  install|takeover-stage) (( $# <= 1 )) || exit 64 ;;
  takeover-activate) [[ $# == 2 && $2 =~ ^[0-9a-f]{64}$ ]] || exit 64 ;;
  *) exit 64 ;;
esac
python3 -I - "$release" "${1:-install}" "${2:-}" <<'PY'
import json, fcntl, importlib.util, os, platform, re, shutil, stat, subprocess, sys, tempfile
from pathlib import Path
source, mode, requested = sys.argv[1:]
helper = Path(source) / "bin/mm-release-manifest.py"
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location('release_manifest', helper)
manifest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manifest)
prefix, units = Path('/opt/mm'), Path('/etc/systemd/system')
releases, instance = prefix / 'releases', Path('/var/lib/mm/mm')
stage = None

def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)

def verify(path, expected):
    return manifest.verify(path, expected, platform.machine(), production=True)

def require_stopped(role='[a-z-]+'):
    """No unit of this role is running or changing state, none has a process left."""
    if not Path('/run/systemd/system').is_dir():
        raise ValueError('activation requires a systemd host')
    result = subprocess.run([
        'systemctl', 'list-units', 'mm-*@*.service' if role == '[a-z-]+' else f'mm-{role}@*.service',
        '--state=active,activating,reloading,deactivating', '--no-legend', '--plain', '--no-pager',
    ], check=True, capture_output=True, text=True)
    if result.stdout.strip():
        raise ValueError('stop/reconcile all mm units before switching: ' + result.stdout.strip())
    # A failed unit can still have processes after systemd times out stopping it.
    unit_pattern = re.compile(rf'mm-{role}@[^/]+\.service')
    for process in Path('/proc').iterdir():
        if not process.name.isdecimal():
            continue
        try:
            memberships = (process / 'cgroup').read_text().splitlines()
        except (FileNotFoundError, ProcessLookupError):
            continue
        for membership in memberships:
            for group in membership.split(':', 2)[-1].split('/'):
                if unit_pattern.fullmatch(group):
                    raise ValueError(f'stop/reconcile {group} before switching, PID {process.name} remains')

def require_takeover():
    """The instance is initialized and a watchdog's emergency ledger is unfinished."""
    ledger = instance / 'emergency/core.wal'
    config = instance / 'config.json'
    if (instance.is_symlink() or (instance / 'emergency').is_symlink() or ledger.is_symlink()
            or config.is_symlink() or not config.is_file()):
        raise ValueError('unsafe or uninitialized instance paths')
    if not ledger.is_file():
        raise ValueError('no unfinished watchdog takeover (no emergency ledger): use the normal stop and start')

def installed_release():
    """The release current names. Its own launcher verifies its content at every start."""
    current = prefix / 'current'
    if not current.is_symlink():
        raise ValueError('no installed release: use the normal start')
    return published(current.resolve(strict=True).name, current.resolve(strict=True))

def published(identity, path=None):
    path = releases / identity if path is None else path
    if (not re.fullmatch('[0-9a-f]{64}', identity) or path != releases / identity
            or path.is_symlink() or not path.is_dir()
            or manifest.digest(path / 'manifest.json') != identity):
        raise ValueError(f'releases/{identity} is not a published release')
    return path

def same_units(candidate):
    """A unit change needs systemd to reload with everything stopped: the normal path."""
    offered = sorted(unit.name for unit in (candidate / 'systemd').iterdir())
    present = sorted(unit.name for unit in units.glob('mm-*@.service'))
    if offered != present:
        raise ValueError(f'release units {offered} differ from installed units {present}: use the normal stop and start')
    for name in offered:
        installed = units / name
        if (installed.is_symlink() or not installed.is_file()
                or installed.read_bytes() != (candidate / 'systemd' / name).read_bytes()):
            raise ValueError(f'{name} differs from the installed unit: a unit change needs the normal stop and start')

def same_policy(candidate, installed):
    if (candidate / 'live.json').read_bytes() != (installed / 'live.json').read_bytes():
        raise ValueError('live.json differs from the installed release: a configuration change needs the normal stop and start')

def publish(source, identity):
    """Copy a verified release to releases/ID. An existing ID must hold the same content."""
    global stage
    dest = releases / identity
    if dest.exists() or dest.is_symlink():
        verify(dest, identity)
    else:
        stage = Path(tempfile.mkdtemp(prefix='.install-', dir=releases))
        shutil.copytree(source, stage, dirs_exist_ok=True, symlinks=True)
        # Check the copied bytes as well, before publishing the path.
        verify(stage, identity)
        for directory, dirs, names in os.walk(stage, topdown=False):
            for name in names:
                path = Path(directory) / name
                path.chmod(0o555 if path.stat().st_mode & 0o111 else 0o444)
                with path.open('rb') as stream:
                    os.fsync(stream.fileno())
            Path(directory).chmod(0o555)
            sync_dir(directory)
        os.rename(stage, dest)
        stage = None
        sync_dir(releases)
    print(f'installed releases/{identity}')
    return dest

def point_current(identity):
    current = prefix / 'current'
    if current.exists() and not current.is_symlink():
        raise ValueError('current exists and is not a symlink')
    link = prefix / ('.current-' + str(os.getpid()))
    try:
        os.symlink('releases/' + identity, link)
        os.replace(link, current)
    finally:
        if link.is_symlink():
            link.unlink()
    sync_dir(prefix)
    print(f'current -> releases/{identity}')

def inspect_instance(dest):
    root = instance
    if root.is_symlink():
        raise ValueError('aliased instance directory')
    if not root.exists() or not any(root.iterdir()):
        return
    config = root / 'config.json'
    policy = json.loads((dest / 'live.json').read_bytes())
    wal = root / 'core.wal'
    marker = root / 'initialize.once'
    if (wal.is_symlink() or marker.is_symlink() or config.is_symlink()
            or not config.is_file() or any(os.path.lexists(root / name) for name in
                ('handback.pending', 'emergency/core.wal', 'compliance_halt.json'))):
        raise ValueError('unsafe instance paths, unresolved takeover or compliance halt')
    args = ['sudo', '-n', '-u', 'mm', '--', str(dest / 'bin/exchange-connectors'),
            '--venue', 'binance', '--environment', 'live', '--symbol', policy['symbol'],
            '--maximum-bytes', str(policy['maximum_record_bytes']),
            'validate-execution', '--config', str(config)]
    if wal.is_file() and not marker.exists():
        pass
    elif wal.exists() or not marker.is_dir() or any(marker.iterdir()):
        raise ValueError('missing or ambiguous live ledger')
    subprocess.run(args, check=True)

try:
    if platform.system() != 'Linux':
        raise ValueError('installation requires the target Linux host')
    releases.mkdir(parents=True, exist_ok=True)
    # Serialize staging, existing-content checks and current/unit activation.
    lock = os.open(prefix / '.install.lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, 'r+') as lock_file:
        fcntl.flock(lock_file, fcntl.LOCK_EX)
        source = Path(source).absolute()
        identity = source.name
        if not re.fullmatch('[0-9a-f]{64}', identity):
            raise ValueError('release directory name must equal its manifest SHA-256')
        if mode == 'install':
            require_stopped()
            verify(source, identity)
            dest = publish(source, identity)
            current = prefix / 'current'
            if current.exists() and not current.is_symlink():
                raise ValueError('current exists and is not a symlink')
            inspect_instance(dest)
            require_stopped()
            units.mkdir(parents=True, exist_ok=True)
            for unit in sorted((dest / 'systemd').glob('*.service')):
                content = unit.read_text()
                fd, temporary = tempfile.mkstemp(prefix='.' + unit.name + '-', dir=units)
                try:
                    with os.fdopen(fd, 'w') as stream:
                        stream.write(content)
                        stream.flush()
                        os.fchmod(stream.fileno(), 0o644)
                        os.fsync(stream.fileno())
                    os.replace(temporary, units / unit.name)
                finally:
                    if os.path.exists(temporary):
                        os.unlink(temporary)
            sync_dir(units)
            point_current(identity)
            subprocess.run(['systemctl', 'daemon-reload'], check=True)
        elif mode == 'takeover-stage':
            # The watchdog keeps running: nothing it uses changes here.
            require_stopped('real')
            require_takeover()
            verify(source, identity)
            installed = installed_release()
            same_units(source)
            same_policy(source, installed)
            dest = publish(source, identity)
            # Decide on the published bytes, and on the state as it is now.
            same_units(dest)
            same_policy(dest, installed)
            require_stopped('real')
            require_takeover()
            print(f'staged releases/{identity} under the unfinished takeover; current unchanged')
        else:
            # The caller stopped the watchdog. Units and instance state stay as they are.
            require_stopped()
            require_takeover()
            if requested == identity:
                dest = releases / identity
                if dest.is_symlink() or not dest.is_dir():
                    raise ValueError('release is not staged: run takeover-stage first')
                verify(dest, identity)
                same_policy(dest, installed_release())
            else:
                # Rollback to a release this host already ran.
                dest = published(requested)
            same_units(dest)
            require_stopped()
            point_current(requested)
except (OSError, ValueError, subprocess.SubprocessError) as error:
    sys.exit(f'mm-release-install: {error}')
finally:
    if stage is not None:
        for directory, dirs, names in os.walk(stage):
            os.chmod(directory, 0o700)
        shutil.rmtree(stage)
PY
