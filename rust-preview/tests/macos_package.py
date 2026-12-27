#!/usr/bin/env python3
"""Verify the extracted universal app and its Terminal startup script."""

import hashlib
import os
import plistlib
import sys
import tempfile
import tomllib
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def verify(archive):
    manifest = Path(__file__).resolve().parents[1] / "Cargo.toml"
    version = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]["version"]
    assert archive.name == f"Redis-TUI-{version}-macOS-universal.zip"
    checksum = archive.with_name(archive.name + ".sha256").read_text(encoding="ascii").split()
    with archive.open("rb") as stream:
        assert checksum == [hashlib.file_digest(stream, "sha256").hexdigest(), archive.name]
    run("unzip", "-tq", str(archive))
    with tempfile.TemporaryDirectory(prefix="redis-tui-app-") as directory:
        run("ditto", "-x", "-k", str(archive), directory)
        app = Path(directory) / "Redis TUI.app"
        contents = app / "Contents"
        resources = contents / "Resources"
        executables = contents / "MacOS"
        client = executables / "redis-tui-rust"
        launcher = resources / "Start.command"
        run("codesign", "--verify", "--deep", "--strict", str(app))
        metadata = plistlib.loads((contents / "Info.plist").read_bytes())
        assert metadata["CFBundleShortVersionString"] == metadata["CFBundleVersion"] == version
        for program in (client, executables / metadata["CFBundleExecutable"]):
            run("lipo", str(program), "-verify_arch", "arm64", "x86_64")
            assert os.access(program, os.X_OK), program
        assert run(str(client), "--version") == f"redis-tui-rust {version}"
        assert os.access(launcher, os.X_OK), launcher
        assert (resources / "AppIcon.icns").stat().st_size > 0
        assert (resources / "Licenses/Third-Party-Notices.txt").stat().st_size > 0

        env = {
            **os.environ, "PATH": "/usr/bin:/bin", "TERM": "xterm-256color",
            "REDIS_TUI_CONFIG_DIR": str(Path(directory) / "profiles"),
        }
        with spawn("/bin/sh", [str(launcher)], env) as child:
            read_screen(child, "连接 Redis", "当前未连接 Redis", "127.0.0.1:6379", "F3 打开报告")
            child.send("\x1bOR")
            read_screen(child, "粘贴 JSON 文件路径")
            child.send("\x1b")
            read_screen(child, "F3 打开报告", "连接 Redis")
            child.send("\x1b[17~")
            read_screen(child, "对比 1/2", "处理前报告路径")
            child.send("\x1b")
            read_screen(child, "F6 对比报告", "连接 Redis")
            stop(child, "\x1b")
    print(f"PASS extracted macOS {version}: signature, universal binaries, notices and Terminal launcher")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: macos_package.py /path/to/Redis-TUI-macOS-universal.zip")
    verify(Path(sys.argv[1]).resolve())
