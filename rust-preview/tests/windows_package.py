#!/usr/bin/env python3
"""Verify the Windows console executable, archive, and native launch flow."""

import argparse
import hashlib
import json
import os
import queue
import re
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from zipfile import ZipFile


def verify_archive(archive):
    match = re.fullmatch(r"(Redis-TUI-(\d+\.\d+\.\d+)-windows-x86_64)\.zip", archive.name)
    assert match, archive.name
    directory, version = match.groups()
    checksum = archive.with_name(archive.name + ".sha256").read_text().split()
    assert checksum == [hashlib.sha256(archive.read_bytes()).hexdigest(), archive.name]
    with ZipFile(archive) as package:
        assert package.testzip() is None
        assert all(
            Path(member).parts[0] == directory and ".." not in Path(member).parts and "\\" not in member
            for member in package.namelist()
        )
        program = f"{directory}/redis-tui-rust.exe"
        executable = package.read(program)
        assert executable[:2] == b"MZ"
        pe_offset, = struct.unpack_from("<I", executable, 60)
        assert executable[pe_offset:pe_offset + 4] == b"PE\x00\x00"
        machine, = struct.unpack_from("<H", executable, pe_offset + 4)
        optional_header = pe_offset + 24
        magic, = struct.unpack_from("<H", executable, optional_header)
        subsystem, = struct.unpack_from("<H", executable, optional_header + 68)
        assert (machine, magic, subsystem) == (0x8664, 0x20B, 3), "Expected a Windows x64 console executable"
        for notice in ("Third-Party-Notices.txt", "Rust-COPYRIGHT.txt", "MinGW-Copyright.txt", "GCC-Runtime-Copyright.txt"):
            assert package.getinfo(f"{directory}/Licenses/{notice}").file_size > 0
    print(f"PASS Windows {version} archive checksum, x64 PE console header and notices", flush=True)
    return version, program


def exercise_terminal(client, environment, url, report):
    from winpty import PtyProcess
    from terminal_fixture import terminal_view

    dimensions = (30, 110)
    child = PtyProcess.spawn([str(client)], cwd=str(client.parent), env=environment, dimensions=dimensions)
    output = queue.Queue()
    transcript = ""

    def receive():
        try:
            while True:
                output.put(child.read(4096))
        except (EOFError, OSError):
            output.put(None)

    def expect(*phrases):
        nonlocal transcript
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            try:
                chunk = output.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                break
            if chunk is None:
                break
            transcript += chunk
            view = re.sub(r"\s+", "", terminal_view(transcript, dimensions))
            if all(re.sub(r"\s+", "", phrase) in view for phrase in phrases):
                return
        raise AssertionError(f"Missing {phrases} from Windows terminal:\n{terminal_view(transcript, dimensions)}")

    worker = threading.Thread(target=receive, daemon=True)
    worker.start()
    try:
        expect("连接 Redis", "当前未连接 Redis", "127.0.0.1:6379")
        child.write("\x15" + url + "\r")
        expect("大 Key 排行", "按 Enter 开始采样")
        child.write("\r")
        expect("大 Key 排行", "demo:order:1001")
        child.write("u")
        expect("过期分布", "无过期时间")
        child.write("\r")
        expect("无过期时间", "demo:order:1001")
        child.write("\r")
        expect("JSON 预览", "ready")
        child.write("/")
        expect("查找预览文字")
        child.write("ready\r")
        expect("匹配 1/1", "ready")
        child.write("e")
        expect("保存脱敏排障报告")
        child.write("\x15~\\report.json\r")
        expect("已保存脱敏报告")
        saved = json.loads(report.read_text(encoding="utf-8"))
        assert saved["sampling"]["scope"][0]["measured"] == 1
        assert saved["sampling"]["expiration"]["buckets"][0]["measured"] == 1
        child.write("h")
        expect("节点运行状态", "已读取 1/1")
        child.write("L")
        expect("节点运行状态", "自动刷新 5 秒", "已读取 1/1")
        child.write("T")
        expect("监控时间线", "自动刷新 5 秒", "手动", "自动")
        child.write("\r")
        expect("第 2 轮", "节点读数")
        child.write("h")
        expect("节点运行状态", "自动刷新 5 秒")
        child.write("j")
        expect("复制与持久化", "自动刷新 5 秒", "Redis 未报告节点角色", "AOF 状态")
        child.write("g")
        expect("输入完整 Key")
        child.write("demo:stream:alerts\r")
        expect("Key 详情", "demo:stream:alerts", "queued")
        child.write("g")
        expect("Stream 消费组", "package-workers")
        child.write("\r")
        expect("待确认", "package-workers", "consumer", "1-0")
        child.write("\r")
        expect("消息预览", "status = queued")
        child.write("q")
        deadline = time.monotonic() + 10
        while child.isalive() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert not child.isalive() and child.exitstatus == 0
    finally:
        child.close(force=True)
        worker.join(timeout=5)


def verify_mtls(client, environment, root):
    from legacy_smoke import redis_fixture
    from tls_smoke import make_certificates, make_client_certificate

    credentials = root / "测试 TLS"
    credentials.mkdir()
    make_certificates(credentials)
    make_client_certificate(credentials, "fixture-client")
    ca, cert, key = (credentials / file for file in ("ca.crt", "fixture-client.crt", "fixture-client.key"))
    certificate_der = ssl.PEM_cert_to_DER_cert(cert.read_text(encoding="ascii"))
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(credentials / "server.crt", credentials / "server.key")
    context.load_verify_locations(cafile=ca)
    context.verify_mode = ssl.CERT_REQUIRED

    with redis_fixture(context) as server:
        endpoint = f"127.0.0.1:{server.server_address[1]}"
        identity = ["--tls-client-cert", str(cert), "--tls-client-key", str(key)]

        def report(name, *args):
            return subprocess.run(
                [client, "--url", f"rediss://{endpoint}", "--tls-name", name, "--ca-cert", str(ca),
                 *args, "--prefix", "demo:order:", "--report"],
                env=environment, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                encoding="utf-8", timeout=20,
            )

        missing = report("redis.tui-test.invalid")
        assert missing.returncode == 1 and not missing.stdout, missing.stderr
        invalid = report("mismatch.tui-test.invalid", *identity)
        assert invalid.returncode == 1 and not invalid.stdout, invalid.stderr
        assert "not valid for name" in invalid.stderr, invalid.stderr
        assert not server.observed and not server.client_certificates

        result = report("redis.tui-test.invalid", *identity)
        assert result.returncode == 0, result.stderr
        assert not any(secret in result.stdout for secret in (
            endpoint, "fixture-client", "demo:order:1001", "BEGIN CERTIFICATE", "PRIVATE KEY",
        ))
        document = json.loads(result.stdout)
        assert document["connection"]["client_certificate_configured"] and not document["has_gaps"]
        assert document["sampling"]["scope"][0]["measured"] == 1
        assert server.client_certificates and all(
            peer == certificate_der for peer in server.client_certificates
        )
    print("PASS mandatory client certificate, certificate name verification, and redacted sampling", flush=True)


def verify_native(archive, version, program):
    sys.path.append(str(Path(__file__).resolve().parents[2] / "tests"))
    from legacy_smoke import redis_fixture

    with (
        tempfile.TemporaryDirectory(prefix="redis-tui-win-app-") as directory,
        ZipFile(archive) as package,
        redis_fixture() as server,
    ):
        root = Path(directory)
        profile = root / "user-profile"
        profile.mkdir()
        package.extractall(root)
        client = root / program
        env = {key: value for key, value in os.environ.items() if key.upper() != "HOME"}
        env.update(USERPROFILE=str(profile), REDIS_TUI_CONFIG_DIR=str(root / "connections"))
        port = server.server_address[1]
        url = f"redis://127.0.0.1:{port}"
        result = subprocess.run([client, "--version"], check=True, capture_output=True, text=True, timeout=15)
        assert result.stdout.strip() == f"redis-tui-rust {version}"
        verify_mtls(client, env, root)
        result = subprocess.run(
            [client, "--url", url, "--prefix", "demo:order:", "--report", "--with-ttl"],
            env=env, check=True, capture_output=True, text=True, encoding="utf-8", timeout=20,
        )
        assert "demo:order:1001" not in result.stdout and f"127.0.0.1:{port}" not in result.stdout
        value = json.loads(result.stdout)
        assert not value["has_gaps"] and value["sampling"]["scope"][0]["measured"] == 1
        assert value["sampling"]["ranking"][0]["ttl_status"] == "persistent"
        assert value["health"][0]["metrics"]["persistence"]["aof_enabled"] is None

        key = root / "报告关联.key"
        key.write_bytes(os.urandom(32))
        snapshots = [root / "处理 前.json", root / "处理 后.json"]
        for path in snapshots:
            result = subprocess.run(
                [client, "--url", url, "--prefix", "demo:order:", "--report",
                 "--report-link-key", key, "--report-series", "windows-fixture"],
                env=env, check=True, capture_output=True, encoding="utf-8", timeout=20,
            )
            path.write_text(result.stdout, encoding="utf-8")
        key.unlink()
        comparisons = len(server.observed)
        result = subprocess.run(
            [client, "--compare-reports", *snapshots, "--diff-json"],
            env=env, check=True, capture_output=True, encoding="utf-8", timeout=20,
        )
        diff = json.loads(result.stdout)
        assert diff["linked_scope"] and not diff["incomplete"]
        assert len(diff["nodes"]) == len(diff["ranked_keys"]) == 1
        assert diff["ranked_keys"][0]["estimated_bytes"]["difference"] == 0
        assert len(server.observed) == comparisons

        checked = subprocess.run(
            [client, "--url", url, "--check-connection"],
            env=env, check=True, capture_output=True, encoding="utf-8", timeout=20,
        )
        check_report = json.loads(checked.stdout)
        assert check_report["status"] == "ready" and check_report["routing"]["nodes"][0]["status"] == "ready"
        assert "127.0.0.1" not in checked.stdout
        commands = {command for _, command, _ in server.observed[comparisons:]}
        assert b"PING" in commands and not commands.intersection({b"SCAN", b"GET", b"GETRANGE"})

        manifest = root / "检查 Key 名单.json"
        manifest.write_text(json.dumps(["demo:order:1001"]), encoding="utf-8")
        comparisons = len(server.observed)
        result = subprocess.run(
            [client, "--url", url, "--inspect-keys", manifest],
            env=env, check=True, capture_output=True, encoding="utf-8", timeout=20,
        )
        audit = json.loads(result.stdout)
        assert audit["counts"] == {"read": 1}
        assert audit["keys"][0]["type"] == "string" and audit["keys"][0]["ttl_seconds"]["value"] == -1
        assert "demo:order:1001" not in result.stdout and f"127.0.0.1:{port}" not in result.stdout
        commands = {command for _, command, _ in server.observed[comparisons:]}
        assert {b"TYPE", b"TTL", b"MEMORY"} <= commands
        assert not commands.intersection({b"SCAN", b"GET", b"GETRANGE"})

        manifest.write_text(json.dumps([{"key": "demo:order:1001", "expect": {"type": "string"}}]), encoding="utf-8")
        comparisons = len(server.observed)
        result = subprocess.run(
            [client, "--url", url, "--verify-keys", manifest],
            env=env, check=True, capture_output=True, encoding="utf-8", timeout=20,
        )
        assert json.loads(result.stdout)["verification"]["counts"] == {"passed": 1}
        commands = {command for _, command, _ in server.observed[comparisons:]}
        assert b"TYPE" in commands and not commands.intersection({b"TTL", b"MEMORY", b"SCAN", b"GET", b"GETRANGE"})

        exercise_terminal(client, env, url, profile / "report.json")
    print("PASS native Windows terminal: launch, ranking, JSON preview, report save and offline comparison", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--metadata-only", action="store_true")
    options = parser.parse_args()
    archive = options.archive.resolve()
    version, program = verify_archive(archive)
    if not options.metadata_only:
        if os.name != "nt":
            parser.error("Native launcher testing requires Windows; use --metadata-only for archive checks")
        verify_native(archive, version, program)
