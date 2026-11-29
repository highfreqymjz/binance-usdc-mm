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
    "bin/exchange-connectors", "abi.json", "build-provenance.json",
    *("bin/" + name for name in (
        "mm-shadow-run", "mm-shadow-stop", "mm-real-run",
        "mm-real-stop", "mm-watchdog-run", "mm-watchdog-stop",
        "mm-mkconfig.py", "mm-report.py", "mm-preflight.sh",
        "mm-release-manifest.py", "mm-release-install.sh",
    )),
    *("systemd/" + name for name in (
        "mm-shadow@.service", "mm-real@.service", "mm-watchdog@.service",
        "mm-learner@.service",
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
    if data.get("schema") != "mm-release-v2":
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



AUTHORIZATION_FIELDS = {
    "schema", "approved_by", "approved_at", "expires_at", "config_sha256",
    "binary_sha256", "scope",
}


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


def verify_authorization(path, config_path, binary, venue, symbol, environment,
                         allow_expired_protection=False):
    """Bind explicit approval to the exact config bytes and executable."""
    auth = json.loads(controlled_bytes(path, 65536, "authorization"),
                      object_pairs_hook=unique_object)
    if not isinstance(auth, dict) or set(auth) != AUTHORIZATION_FIELDS:
        raise ValueError("authorization has missing or unknown fields")
    if auth["schema"] != "mm-real-adaptive-authorization-v1":
        raise ValueError("unknown Real authorization schema")
    if not isinstance(auth["approved_by"], str) or not auth["approved_by"].strip():
        raise ValueError("approved_by is required")
    def timestamp(key):
        if not isinstance(auth[key], str):
            raise ValueError(key + " must be a timestamp string")
        value = datetime.datetime.fromisoformat(auth[key].replace("Z", "+00:00"))
        if value.tzinfo is None:
            raise ValueError(key + " must include its UTC offset")
        return value
    approved, expires = timestamp("approved_at"), timestamp("expires_at")
    now = datetime.datetime.now(datetime.timezone.utc)
    if approved > now or expires <= approved or (not allow_expired_protection and now >= expires):
        raise ValueError("authorization approval/expiry interval is not valid for this action")
    config_bytes = controlled_bytes(config_path, 16 * 1024 * 1024, "config")
    config = json.loads(config_bytes, object_pairs_hook=unique_object)
    lifecycle = config.get("model_lifecycle")
    if not isinstance(lifecycle, dict):
        raise ValueError("Real authorization requires the configured model lifecycle")
    epoch = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)
    delta = expires - epoch
    expires_ns = ((delta.days * 86400 + delta.seconds) * 1000000 + delta.microseconds) * 1000
    mandate = config["core"]["mandate"]
    horizon = mandate.get("expires_ns")
    if type(horizon) is not int or not 0 < horizon <= expires_ns:
        raise ValueError("adaptive Real requires a finite Core authorization end T within the launch authorization")
    cutoff = mandate.get("disposal_cutoff_ns")
    if (cutoff is not None or not allow_expired_protection) and (
            type(cutoff) is not int or not horizon <= cutoff < (1 << 64)):
        raise ValueError("adaptive Real requires an explicit Core disposal cutoff T_g at or after T")
    for key, actual in (("config_sha256", hashlib.sha256(config_bytes).hexdigest()),
                        ("binary_sha256", digest(Path(binary)))):
        if not isinstance(auth[key], str) or not re.fullmatch(r"[0-9a-f]{64}", auth[key]) or actual != auth[key]:
            raise ValueError(key + " differs from the approved artifact")
    binding = config["binding"]
    identity = binding["contract"]["identity"]
    if (venue != "binance" or environment not in ("live", "demo")
            or (binding["venue"], binding["environment"], identity["instrument"]) != (venue, environment, symbol)):
        raise ValueError("execution config does not match the service environment")
    if environment == "demo":
        verify_demo_paths(config, Path(config_path).parent)
        if not allow_expired_protection and (
                (mandate.get("operating") is None) == (mandate.get("identification") is None)):
            raise ValueError("Demo execution requires a single diagnostic or economic mandate")
    expected = {"venue": venue, "environment": environment, "symbol": symbol,
                "account": identity["account"], "exit_policy": mandate["exit_policy"]}
    if not all(isinstance(v, str) and v.strip() for v in expected.values()) or auth["scope"] != expected:
        raise ValueError("authorization scope differs from account, market or exit policy")
    return auth["config_sha256"]


def verify_demo_paths(config, instance):
    trader = instance.absolute()
    learner = Path("/var/lib/mm-learner") / instance.name
    for directory in (trader, learner):
        if directory.resolve() != directory:
            raise ValueError("Demo state directories cannot resolve through an alias")
    if trader == learner or trader in learner.parents or learner in trader.parents:
        raise ValueError("Demo Trader and Learner directories must be disjoint")
    optional = (("storage_budget", "directory", trader), ("alerts", "file", trader / "alerts.jsonl"))
    expected = [
        (config, "core_wal", trader / "core.wal"),
        (config, "stop_file", trader / "stop"),
        (config, "status_socket", trader / "status.sock"),
        (config, "control_socket", trader / "control.sock"),
        (config["execution"], "authority", trader / "authority.json"),
        (config["runlog"], "directory", trader / "runlog"),
        (config["model_lifecycle"], "learner_directory", learner),
        (config["public_learning"], "directory", learner / "public"),
    ]
    expected.extend((config[section], field, path) for section, field, path in optional
                    if config.get(section) is not None)
    if config["model_lifecycle"].get("directory") is not None:
        raise ValueError("Demo model copies must stay in the instance")
    for section, field, path in expected:
        if section[field] != str(path) or path.resolve() != path:
            raise ValueError(f"Demo requires an instance-local {field}")
    for path in (trader / "model", trader / "emergency"):
        if path.resolve() != path:
            raise ValueError("Demo model and emergency paths cannot resolve through an alias")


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
