#!/usr/bin/env python3
"""Inspect actual Linux ELF dependencies without executing either program."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import sys


def version(value):
    if not re.fullmatch(r"[0-9]+\.[0-9]+(?:\.[0-9]+)?", value):
        raise ValueError("invalid numeric glibc version")
    parts = tuple(map(int, value.split(".")))
    return parts + (0,) * (3 - len(parts))


def interpreter(path):
    with path.open("rb") as stream:
        header = stream.read(64)
        if len(header) != 64 or header[:6] != b"\x7fELF\x02\x01":
            raise ValueError("expected a little-endian 64-bit ELF")
        start = struct.unpack_from("<Q", header, 32)[0]
        size, count = struct.unpack_from("<HH", header, 54)
        if size != 56 or count == 0 or count > 4096:
            raise ValueError("unsupported ELF program table")
        found = []
        for index in range(count):
            stream.seek(start + index * size)
            entry = stream.read(size)
            if len(entry) != size:
                raise ValueError("truncated ELF program table")
            if struct.unpack_from("<I", entry)[0] == 3:  # PT_INTERP
                offset = struct.unpack_from("<Q", entry, 8)[0]
                length = struct.unpack_from("<Q", entry, 32)[0]
                if not 1 < length <= 4096:
                    raise ValueError("invalid ELF interpreter length")
                stream.seek(offset)
                raw = stream.read(length)
                if len(raw) != length or raw[-1:] != b"\0" or b"\0" in raw[:-1]:
                    raise ValueError("invalid ELF interpreter")
                found.append(raw[:-1].decode("ascii"))
        if len(found) != 1:
            raise ValueError("GNU release must name exactly one dynamic interpreter")
        return found[0]


def inspect(path, readobj, target, glibc):
    arch = target.split("-")[0]
    expected = {
        "x86_64": (62, "/lib64/ld-linux-x86-64.so.2"),
        "aarch64": (183, "/lib/ld-linux-aarch64.so.1"),
    }[arch]
    result = subprocess.run(
        [readobj, "--elf-output-style=JSON", "--file-headers", "--needed-libs",
         "--version-info", str(path)], check=True, capture_output=True, text=True,
    )
    objects = json.loads(result.stdout)
    if len(objects) != 1:
        raise ValueError("expected one ELF object")
    obj = objects[0]
    if (obj["ElfHeader"]["Machine"]["Value"] != expected[0]
            or obj["FileSummary"]["AddressSize"] != "64bit"
            or obj["ElfHeader"]["Entry"] == 0):
        raise ValueError("ELF is not a matching executable")
    loader = interpreter(path)
    if loader != expected[1]:
        raise ValueError("ELF names an unexpected dynamic loader")
    needed = obj["NeededLibraries"]
    if "libc.so.6" not in needed or any("/" in item for item in needed):
        raise ValueError("invalid GNU runtime dependencies")
    requirements = {}
    glibc_versions = []
    for item in obj["VersionRequirements"]:
        dep = item["Dependency"]
        names = [entry["Entry"]["Name"] for entry in dep["Entries"]]
        requirements[dep["FileName"]] = sorted(names)
        for name in names:
            if name.startswith("GLIBC_"):
                number = name.removeprefix("GLIBC_")
                if version(number) > version(glibc):
                    raise ValueError(f"{path.name} requires {name}, above glibc {glibc}")
                glibc_versions.append(number)
    if not glibc_versions:
        raise ValueError("GNU executable has no verifiable glibc version requirements")
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return {
        "name": path.name, "sha256": digest.hexdigest(), "architecture": arch,
        "interpreter": loader, "needed_libraries": needed,
        "version_requirements": requirements,
        "maximum_required_glibc": max(glibc_versions, key=version),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--readobj", required=True)
    parser.add_argument("--target", required=True,
                        choices=("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"))
    parser.add_argument("--glibc", required=True)
    parser.add_argument("binaries", nargs="+", type=Path)
    args = parser.parse_args()
    version(args.glibc)
    data = {
        "schema": "mm-linux-abi-v1", "target_triple": args.target,
        "glibc_ceiling": args.glibc, "target_execution_verified": False,
        "binaries": [inspect(path, args.readobj, args.target, args.glibc)
                     for path in args.binaries],
    }
    print(json.dumps(data, indent=2, sort_keys=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as error:
        sys.exit(f"mm-release-abi: {error}")
