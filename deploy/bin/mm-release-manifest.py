#!/usr/bin/env python3
"""Verify immutable deployment manifests; never executes a binary."""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import struct
import sys

REQUIRED = {
    "bin/exchange-connectors", "live.json", "abi.json", "build-provenance.json",
    *("bin/" + name for name in (
        "mm-real-run",
        "mm-real-stop", "mm-watchdog-run", "mm-watchdog-stop",
        "mm-mkconfig.py",
        "mm-release-manifest.py", "mm-release-install.sh",
    )),
    *("systemd/" + name for name in (
        "mm-real@.service", "mm-watchdog@.service",
    )),
}


MANIFEST_FIELDS = {
    "schema", "source_commit", "source_clean", "cargo_lock_sha256", "rustc",
    "target_triple", "files", "built_at",
}


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON field: {key}")
        value[key] = item
    return value


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def inventory(root):
    files = {}
    def fail(error):
        raise error
    for directory, dirs, names in os.walk(root, followlinks=False, onerror=fail):
        for name in dirs + names:
            path = Path(directory) / name
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode) or not (stat.S_ISREG(mode) or stat.S_ISDIR(mode)):
                raise ValueError(f"non-regular release entry: {path.relative_to(root)}")
        for name in names:
            path = Path(directory) / name
            relative = path.relative_to(root).as_posix()
            if relative != "manifest.json":
                files[relative] = digest(path)
    return files


def verify(root, expected=None, machine=None, production=False):
    if root.is_symlink() or not root.is_dir():
        raise ValueError("release root must be a real directory")
    manifest = root / "manifest.json"
    if manifest.is_symlink() or not manifest.is_file() or manifest.stat().st_size > 1024 * 1024:
        raise ValueError("missing, linked or oversized release manifest")
    identity = digest(manifest)
    if expected is not None and identity != expected:
        raise ValueError("release directory/manifest SHA-256 mismatch")
    data = json.loads(manifest.read_text(), object_pairs_hook=unique_object)
    if not isinstance(data, dict) or set(data) != MANIFEST_FIELDS:
        raise ValueError("release manifest has missing or unknown fields")
    if type(data["source_clean"]) is not bool:
        raise ValueError("release source_clean must be a boolean")
    if not isinstance(data["rustc"], str) or not re.fullmatch(r"rustc [0-9]+[.][0-9]+[.][0-9]+ .+", data["rustc"]):
        raise ValueError("release lacks an exact Rust compiler identity")
    if not isinstance(data["target_triple"], str) or not re.fullmatch(r"(?:x86_64|aarch64)-[a-z0-9_]+-linux-(?:gnu|musl)", data["target_triple"]):
        raise ValueError("unsupported Linux release target triple")
    if not isinstance(data["built_at"], str):
        raise ValueError("release build timestamp missing")
    built_at = datetime.datetime.fromisoformat(data["built_at"].replace("Z", "+00:00"))
    if built_at.tzinfo is None:
        raise ValueError("release build timestamp must have an explicit UTC offset")
    if data.get("schema") != "mm-release-v3":
        raise ValueError("unknown release manifest schema")
    if production and data.get("source_clean") is not True:
        raise ValueError("production release requires a clean committed source tree")
    if not isinstance(data["source_commit"], str) or not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", data["source_commit"]):
        raise ValueError("invalid source commit identity")
    if not isinstance(data["cargo_lock_sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", data["cargo_lock_sha256"]):
        raise ValueError("invalid Cargo.lock identity")
    files = data.get("files")
    if not isinstance(files, dict) or set(files) != REQUIRED:
        raise ValueError("release must contain exactly the runtime files, ABI and build provenance")
    for name, value in files.items():
        path = PurePosixPath(name)
        if not name or not path.parts or path.is_absolute() or path.as_posix() != name or any(p in (".", "..") for p in path.parts):
            raise ValueError(f"unsafe release path: {name!r}")
        if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value):
            raise ValueError(f"invalid file digest: {name}")
    actual = inventory(root)
    if actual != files:
        missing = sorted(files.keys() - actual.keys())
        extra = sorted(actual.keys() - files.keys())
        changed = sorted(k for k in actual.keys() & files.keys() if actual[k] != files[k])
        raise ValueError(f"release contents differ: missing={missing}, extra={extra}, changed={changed}")
    provenance = json.loads((root / "build-provenance.json").read_text(), object_pairs_hook=unique_object)
    if (not isinstance(provenance, dict) or provenance.get("schema") != "mm-build-provenance-v3"
            or provenance.get("cargo_profile") != "release"):
        raise ValueError("release requires release Cargo profile provenance")
    triple = data.get("target_triple", "")
    if machine is not None:
        arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(machine, machine)
        if not isinstance(triple, str) or not triple.startswith(arch + "-") or "-linux-" not in triple:
            raise ValueError(f"release target {triple!r} does not match Linux/{machine}")
        expected_machine = {"x86_64": 62, "aarch64": 183}.get(arch)
        if expected_machine is None:
            raise ValueError(f"unsupported release CPU architecture: {arch}")
        name = "exchange-connectors"
        with (root / "bin" / name).open("rb") as binary:
            header = binary.read(20)
        if len(header) != 20 or header[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", header, 18)[0] != expected_machine:
            raise ValueError(f"{name} is not a matching 64-bit Linux ELF binary")
    for name in REQUIRED:
        if name.startswith("bin/") and not (root / name).stat().st_mode & 0o111:
            raise ValueError(f"release entry is not executable: {name}")
    return identity



def approved_config(release, path):
    """Use the verified release's record limit before parsing instance data."""
    limit = json.loads((release / "live.json").read_bytes())["maximum_record_bytes"]
    if type(limit) is not int or limit <= 0:
        raise ValueError("invalid release record limit")
    return controlled_bytes(path, limit, "config")


def controlled_bytes(path, maximum, label):
    """Validate permissions and bounded bytes on the same no-follow descriptor."""
    flags = os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open(path, flags)
    with os.fdopen(fd, "rb") as stream:
        before = os.fstat(stream.fileno())
        if (not stat.S_ISREG(before.st_mode)
                or before.st_uid not in (0, os.geteuid())
                or before.st_mode & 0o022):
            raise ValueError(label + " must be a regular owner-controlled file without group/other write permission")
        if before.st_size > maximum:
            raise ValueError(label + " exceeds its byte limit")
        raw = stream.read(maximum + 1)
        after = os.fstat(stream.fileno())
        if (len(raw) > maximum or len(raw) != before.st_size
                or (before.st_size, before.st_mtime_ns, before.st_ctime_ns)
                != (after.st_size, after.st_mtime_ns, after.st_ctime_ns)):
            raise ValueError(label + " changed while being read or exceeds its byte limit")
    return raw


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--expected")
    parser.add_argument("--machine")
    parser.add_argument("--production", action="store_true")
    args = parser.parse_args()
    print(verify(args.root, args.expected, args.machine, args.production))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError) as error:
        sys.exit(f"mm-release-manifest: {error}")
