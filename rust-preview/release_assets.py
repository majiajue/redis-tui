#!/usr/bin/env python3
"""Assemble redis-tui release assets from one successful verification run."""

import argparse
import hashlib
import re
import shutil
import tempfile
import tomllib
from pathlib import Path


CRATE = Path(__file__).resolve().parent
PACKAGES = {
    "redis-tui-macos-universal-test": "macOS-universal.zip",
    "redis-tui-linux-amd64-test": "linux-x86_64.tar.gz",
    "redis-tui-linux-arm64-test": "linux-aarch64.tar.gz",
    "redis-tui-windows-x86_64-test": "windows-x86_64.zip",
}


def release_version(tag):
    version = tomllib.loads((CRATE / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag) or tag != f"v{version}":
        raise ValueError(f"Release tag {tag!r} must match Cargo.toml version v{version}")
    return version


def copy_and_hash(source, candidate):
    path = candidate / source.name
    shutil.copyfile(source, path)
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def assemble(version, artifacts, output):
    if output.exists():
        raise ValueError(f"Release output already exists: {output}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".redis-tui-release-", dir=output.parent) as staging:
        candidate = Path(staging) / "assets"
        candidate.mkdir()
        digests = {}
        for directory, suffix in PACKAGES.items():
            filename = f"Redis-TUI-{version}-{suffix}"
            source = artifacts / directory / filename
            checksum = source.with_name(filename + ".sha256")
            expected = checksum.read_text(encoding="ascii").split()
            digest = copy_and_hash(source, candidate)
            if expected != [digest, filename]:
                raise ValueError(f"SHA-256 mismatch or invalid checksum file for {filename}")
            digests[filename] = digest
        # The legacy verification jobs check this ZIP against the tracked PowerShell sources.
        legacy = CRATE.parent / "redis-tui-powershell.zip"
        digests[legacy.name] = copy_and_hash(legacy, candidate)
        (candidate / "SHA256SUMS").write_text(
            "".join(f"{digest}  {name}\n" for name, digest in sorted(digests.items())),
            encoding="ascii",
            newline="\n",
        )
        candidate.rename(output)
    print(f"Prepared {len(digests)} archives and SHA256SUMS at {output}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="Git tag, such as v1.10.0")
    parser.add_argument("--artifacts", type=Path, help="Directory of downloaded verification artifacts")
    parser.add_argument("--output", type=Path, help="New directory for verified release assets")
    args = parser.parse_args()
    if (args.artifacts is None) != (args.output is None):
        parser.error("--artifacts and --output must be used together")
    try:
        version = release_version(args.tag)
        if args.artifacts is not None:
            assemble(version, args.artifacts, args.output)
        else:
            print(f"Verified version {version}")
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
