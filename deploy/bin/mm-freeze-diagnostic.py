#!/usr/bin/env python3
"""Freeze a diagnostic ModelRelease from immutable offline inputs (no network or service start).

Run on the target Linux architecture with a verified deployed tool release, stopped WAL snapshots,
a complete evaluation mandate and measured deployment latency. An output directory without
verified.json is an incomplete attempt, never a deliverable. Existing directories are refused.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import subprocess
import sys


def sha(path):
    h = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b''):
            h.update(chunk)
    return h.hexdigest()


def read(path):
    with path.open() as f:
        return json.load(f)


def inputs(a):
    paths = [a.service, a.mandate, a.core_wal, a.evidence_wal]
    for wal in (a.core_wal, a.evidence_wal):
        paths.extend(p for p in wal.parent.glob(wal.name + '.seg*')
                     if re.fullmatch(r'\.seg\d{6,}', p.name[len(wal.name):]))
    return {str(p): sha(p) for p in sorted(paths)}


def support_identity(path, artifact):
    with path.open() as f:
        first = json.loads(next(f, 'null'))
        if not first or first[0] != 'support' or first[1]['artifact_hash'] != artifact:
            raise ValueError('support header does not identify the verified artifact')
        fp = first[1]['release_fingerprint']
        complete = False
        for line in f:
            row = json.loads(line)
            if complete or not row or row[0] not in ('channel', 'field', 'complete'):
                raise ValueError('invalid support stream')
            if row[0] == 'complete':
                if row != ['complete', fp]:
                    raise ValueError('support fingerprint mismatch')
                complete = True
        if not complete:
            raise ValueError('missing support completion record')
        return fp


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('tool-release', 'service', 'mandate', 'core-wal', 'evidence-wal', 'out'):
        parser.add_argument('--' + name, type=Path, required=True)
    for name in ('source-commit', 'tool-manifest-sha256'):
        parser.add_argument('--' + name, required=True)
    parser.add_argument('--execution-latency-seconds', required=True, type=float)
    parser.add_argument('--maximum-bytes', required=True, type=int, help='operator-approved per-input byte limit')
    a = parser.parse_args()
    if not math.isfinite(a.execution_latency_seconds) or a.execution_latency_seconds <= 0 or a.maximum_bytes < 1:
        raise ValueError('expected a measured positive latency and positive byte limit')
    for k,v in vars(a).items():
        if isinstance(v, Path):
            setattr(a, k, v.absolute())
    root = a.tool_release
    verifier = Path(__file__).with_name('mm-release-manifest.py')
    def check_tools():
        subprocess.run([sys.executable, '-I', verifier, root, '--expected', a.tool_manifest_sha256,
                        '--machine', platform.machine(), '--production'], check=True)
        if read(root/'manifest.json')['source_commit'] != a.source_commit:
            raise ValueError('tool release does not match frozen source commit')
    check_tools()
    binding = read(a.service)['binding']
    if (binding['venue'], binding['environment']) != ('binance', 'live'):
        raise ValueError('expected real Binance service binding')
    initial = inputs(a)
    out = a.out
    out.mkdir(mode=0o700)
    def run(stage, *args):
        with (out/(stage+'.stdout')).open('x') as log, (out/(stage+'.stderr')).open('x') as err:
            subprocess.run([root/'bin/exchange-offline', '--venue', 'binance', '--environment', 'live',
                            '--symbol', binding['contract']['identity']['instrument'], '--maximum-bytes',
                            str(a.maximum_bytes), stage, *args], cwd=out, stdout=log, stderr=err,
                           env={'PATH':os.defpath, 'LANG':'C'}, check=True)
    run('release-plan', '--service', a.service, '--mandate', a.mandate, '--core-wal', a.core_wal,
        '--execution-latency-seconds', str(a.execution_latency_seconds), '--spec', 'spec.json', '--plan', 'plan.json')
    run('export-training', '--service', a.service, '--spec', 'spec.json', '--evidence-wal', a.evidence_wal,
        '--scratch', 'scratch', '--output', 'dataset.json')
    run('calibrate-release', '--plan', 'plan.json', '--dataset', 'dataset.json', '--output', 'build.json',
        '--report', 'calibration-report.json')
    run('build-release', '--diagnostic-only', '--input', 'build.json', '--output', 'release.json')
    run('verify-release', '--diagnostic-only', '--input', 'release.json', '--dataset', 'dataset.json',
        '--plan', 'plan.json', '--joint-support-report', 'joint-support.jsonl')
    report = read(out/'verify-release.stdout')
    if any(report.get(k) is not True for k in ('validated','rebuilt','diagnostic_only','calibration_recomputed')) or report.get('production_admitted') is not False:
        raise ValueError('full diagnostic verification not demonstrated')
    fp = support_identity(out/'joint-support.jsonl', report['artifact_hash'])
    exported = read(out/'export-training.stdout')
    if exported['records'] <= 0 or not (sha(out/'dataset.json') == exported['dataset_sha256'] == read(out/'calibration-report.json')['dataset_sha256']):
        raise ValueError('empty training export or inconsistent dataset identity')
    check_tools()
    if inputs(a) != initial:
        raise ValueError('input changed during freeze; use stopped snapshots')
    summary = dict(source_commit=a.source_commit, tool_manifest_sha256=a.tool_manifest_sha256,
                   release_fingerprint=fp, artifact_hash=report['artifact_hash'], production_admitted=False,
                   execution_latency_seconds=a.execution_latency_seconds, input_sha256=initial,
                   output_sha256={p.name:sha(p) for p in sorted(out.iterdir()) if p.is_file()})
    pending = out/'verified.tmp'
    pending.write_text(json.dumps(summary, indent=2, sort_keys=True)+'\n')
    pending.rename(out/'verified.json')


if __name__ == '__main__':
    try:
        main()
    except (OSError, KeyError, ValueError, subprocess.CalledProcessError) as e:
        sys.exit(f'mm-freeze-diagnostic: {e}')
