#!/usr/bin/env python3
"""Collect the locked macOS dependencies' published license and notice files."""

import json
import subprocess
import sys
from pathlib import Path

LICENSE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin")


def run(*arguments):
    return subprocess.check_output(arguments, text=True)


def license_files(package):
    directory = Path(package["manifest_path"]).parent
    files = {
        path
        for path in directory.iterdir()
        if path.is_file() and path.name.upper().startswith(LICENSE_PREFIXES)
    }
    reuse = directory / "LICENSES"
    if reuse.is_dir():
        files.update(path for path in reuse.iterdir() if path.is_file())
    if package["license_file"]:
        files.add(directory / package["license_file"])
    return sorted(files)


def main(manifest, destination):
    dependencies = {}
    for target in TARGETS:
        metadata = json.loads(run(
            "cargo", "metadata", "--locked", "--format-version", "1",
            "--manifest-path", manifest, "--filter-platform", target,
        ))
        for package in metadata["packages"]:
            if package["source"]:
                dependencies[package["id"]] = package

    target = Path(destination)
    target.mkdir()
    with (target / "Third-Party-Notices.txt").open("w", encoding="utf-8") as output:
        print("Redis TUI for macOS includes code from the following Rust packages.", file=output)
        for package in sorted(dependencies.values(), key=lambda p: (p["name"], p["version"])):
            files = license_files(package)
            if not files:
                raise SystemExit(f"No license files found for {package['name']} {package['version']}")
            print(f"\n{'=' * 72}\n{package['name']} {package['version']}", file=output)
            if package["license"]:
                print(package["license"], file=output)
            for path in files:
                print(f"\n--- {path.name} ---", file=output)
                print(path.read_text(encoding="utf-8", errors="replace").rstrip(), file=output)

    rust_docs = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    rust_licenses = sorted((rust_docs / "html/static.files").glob("LICENSE-*.txt"))
    rust_copyright = next((rust_docs / "html/static.files").glob("COPYRIGHT-*.txt"), None)
    if not rust_licenses or rust_copyright is None:
        raise SystemExit("Install the active Rust toolchain's rust-docs component for its license files.")
    for path in [*rust_licenses, rust_copyright]:
        (target / ("Rust-" + path.name.rsplit("-", 1)[0] + ".txt")).write_bytes(path.read_bytes())


if __name__ == "__main__":
    main(*sys.argv[1:])
