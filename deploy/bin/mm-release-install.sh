#!/usr/bin/env bash
# Install and verify an immutable Linux release, then resume the read-only
# Shadow instances after an authenticated switch.
# usage: mm-release-install.sh --release DIR [--prefix /opt/mm] [--switch]
#          [--unit-dir /etc/systemd/system]
set -euo pipefail
script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
prefix=/opt/mm
unit_dir=/etc/systemd/system
release=
switch=0
while (($#)); do
  case $1 in
    --release) release=$2; shift ;;
    --prefix) prefix=$2; shift ;;
    --unit-dir) unit_dir=$2; shift ;;
    --switch) switch=1 ;;
    -h | --help) sed -n '2,7p' "$0"; exit 0 ;;
    *) echo "mm-release-install: unknown option $1" >&2; exit 64 ;;
  esac
  shift
done
python3 -I - "$script_dir/mm-release-manifest.py" "$prefix" "$unit_dir" "$release" "$switch" <<'PY'
import fcntl, importlib.util, os, platform, re, shutil, stat, subprocess, sys, tempfile
from pathlib import Path
helper, prefix, units, source, switch = sys.argv[1:]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location('release_manifest', helper)
manifest = importlib.util.module_from_spec(spec)
spec.loader.exec_module(manifest)
prefix, units = Path(prefix), Path(units)
switch = switch == '1'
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
        raise ValueError('activation requires a systemd host; install without --switch for staging')
    result = subprocess.run([
        'systemctl', 'list-units', 'mm-real@*', 'mm-watchdog@*', 'mm-shadow@*', 'mm-learner@*',
        '--state=active,activating,reloading,deactivating', '--no-legend', '--plain', '--no-pager',
    ], check=True, capture_output=True, text=True)
    if result.stdout.strip():
        raise ValueError('stop/reconcile all mm units before switching: ' + result.stdout.strip())
    # A failed unit can still have processes after systemd times out stopping it.
    unit_pattern = re.compile(r'mm-(real|watchdog|shadow|learner)@[^/]+\.service')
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

def enabled_instances(template):
    prefix = template + '@'
    rows = subprocess.run([
        'systemctl', 'list-unit-files', prefix + '*.service',
        '--state=enabled', '--no-legend', '--plain', '--no-pager',
    ], check=True, capture_output=True, text=True).stdout.splitlines()
    instances = set()
    for row in rows:
        fields = row.split()
        if fields and fields[0].startswith(prefix) and fields[0].endswith('.service'):
            instance = fields[0][len(prefix):-len('.service')]
            if instance:
                instances.add(instance)
    return instances

def start_instances(template, instances):
    names = [f'{template}@{instance}.service' for instance in sorted(instances)]
    if names:
        subprocess.run(['systemctl', 'start', *names], check=True)
        for name in names:
            subprocess.run(['systemctl', 'is-active', '--quiet', name], check=True)

try:
    if platform.system() != 'Linux':
        raise ValueError('installation requires the target Linux host')
    if not source:
        raise ValueError('choose --release DIR')
    if not prefix.is_absolute() or not units.is_absolute() or any(c in str(prefix) + str(units) for c in '\r\n\t '):
        raise ValueError('prefix/unit-dir must be absolute paths without whitespace')
    releases = prefix / 'releases'
    releases.mkdir(parents=True, exist_ok=True)
    # Serialize staging, existing-content checks and current/unit activation.
    lock = os.open(prefix / '.install.lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, 'r+') as lock_file:
        fcntl.flock(lock_file, fcntl.LOCK_EX)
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
        if switch:
            require_stopped()
            current = prefix / 'current'
            if current.exists() and not current.is_symlink():
                raise ValueError('current exists and is not a symlink')
            units.mkdir(parents=True, exist_ok=True)
            for unit in sorted((dest / 'systemd').glob('*.service')):
                content = unit.read_text().replace('/opt/mm', str(prefix))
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
            shadow = enabled_instances('mm-shadow')
            learners = enabled_instances('mm-learner') & shadow
            start_instances('mm-shadow', shadow)
            start_instances('mm-learner', learners)
            print(f'current -> releases/{identity}; daemon-reload complete; shadow instances resumed and verified: {len(instances)}')
except (OSError, ValueError, subprocess.SubprocessError) as error:
    sys.exit(f'mm-release-install: {error}')
finally:
    if stage is not None:
        for directory, dirs, names in os.walk(stage):
            os.chmod(directory, 0o700)
        shutil.rmtree(stage)
PY
