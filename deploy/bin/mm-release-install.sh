#!/usr/bin/env bash
# Install and verify an immutable Linux release.
set -euo pipefail
release=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
python3 -I - "$release" <<'PY'
import json, fcntl, importlib.util, os, platform, re, shutil, stat, subprocess, sys, tempfile
from pathlib import Path
source = sys.argv[1]
helper = Path(source) / "bin/mm-release-manifest.py"
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location('release_manifest', helper)
manifest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manifest)
prefix, units = Path('/opt/mm'), Path('/etc/systemd/system')
stage = None

def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)

def verify(path, expected):
    return manifest.verify(path, expected, platform.machine(), production=True)

def require_stopped():
    if not Path('/run/systemd/system').is_dir():
        raise ValueError('activation requires a systemd host')
    result = subprocess.run([
        'systemctl', 'list-units', 'mm-*@*.service',
        '--state=active,activating,reloading,deactivating', '--no-legend', '--plain', '--no-pager',
    ], check=True, capture_output=True, text=True)
    if result.stdout.strip():
        raise ValueError('stop/reconcile all mm units before switching: ' + result.stdout.strip())
    # A failed unit can still have processes after systemd times out stopping it.
    unit_pattern = re.compile(r'mm-[a-z-]+@[^/]+\.service')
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

def inspect_instance(dest):
    root = Path('/var/lib/mm/mm')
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
        args.append('--resume')
    elif wal.exists() or not marker.is_dir() or any(marker.iterdir()):
        raise ValueError('missing or ambiguous live ledger')
    subprocess.run(args, check=True)

try:
    if platform.system() != 'Linux':
        raise ValueError('installation requires the target Linux host')
    releases = prefix / 'releases'
    releases.mkdir(parents=True, exist_ok=True)
    # Serialize staging, existing-content checks and current/unit activation.
    lock = os.open(prefix / '.install.lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, 'r+') as lock_file:
        fcntl.flock(lock_file, fcntl.LOCK_EX)
        require_stopped()
        source = Path(source).absolute()
        identity = source.name
        if not re.fullmatch('[0-9a-f]{64}', identity):
            raise ValueError('release directory name must equal its manifest SHA-256')
        verify(source, identity)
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
        link = prefix / ('.current-' + str(os.getpid()))
        try:
            os.symlink('releases/' + identity, link)
            os.replace(link, current)
        finally:
            if link.is_symlink():
                link.unlink()
        sync_dir(prefix)
        subprocess.run(['systemctl', 'daemon-reload'], check=True)
        print(f'current -> releases/{identity}')
except (OSError, ValueError, subprocess.SubprocessError) as error:
    sys.exit(f'mm-release-install: {error}')
finally:
    if stage is not None:
        for directory, dirs, names in os.walk(stage):
            os.chmod(directory, 0o700)
        shutil.rmtree(stage)
PY
