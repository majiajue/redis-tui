#!/usr/bin/env python3
"""Open the Linux release archive on Alpine and connect to disposable TLS Redis."""

import hashlib
import json
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop
from tls_smoke import make_certificates, make_client_certificate

PLATFORMS = {
    "x86_64": ("linux/amd64", 62, "sha256:644c1ad8fc45cc581ab1b5ea7ec1bebc9b037fd4801ad697ca124deb3f9c9332"),
    "aarch64": ("linux/arm64", 183, "sha256:5dda816445facf5f7282dc7689a333278834c74265ba25db2e2eb90509e3a9dd"),
}


def verify(archive):
    match = re.fullmatch(r"(Redis-TUI-(\d+\.\d+\.\d+)-linux-(x86_64|aarch64))\.tar\.gz", archive.name)
    assert match, archive.name
    directory, version, arch = match.groups()
    platform, machine, runtime_digest = PLATFORMS[arch]
    checksum = archive.with_name(archive.name + ".sha256").read_text().split()
    assert checksum == [hashlib.sha256(archive.read_bytes()).hexdigest(), archive.name]
    program = f"{directory}/redis-tui-rust"
    with tarfile.open(archive, "r:gz") as package:
        executable = package.getmember(program)
        assert executable.isfile() and executable.mode & 0o111
        with package.extractfile(executable) as stream:
            elf = stream.read(20)
        assert elf[:6] == b"\x7fELF\x02\x01"
        assert int.from_bytes(elf[18:20], "little") == machine
        for filename in ("Third-Party-Notices.txt", "Musl-Copyright.txt", "Libunwind-License.txt", "Rust-COPYRIGHT.txt"):
            notice = package.getmember(f"{directory}/Licenses/{filename}")
            assert notice.isfile() and notice.size > 0

    name = "redis-tui-linux-" + uuid.uuid4().hex[:8]
    with tempfile.TemporaryDirectory(prefix="redis-tui-linux-tls-") as root:
        work = Path(root)
        make_certificates(work)
        make_client_certificate(work, "test-client")
        # The ephemeral fixture key is mounted read-only in the unprivileged test container.
        (work / "test-client.key").chmod(0o644)
        hostname = "redis.tui-test.invalid"
        run("docker", "network", "create", "--internal", name)
        try:
            run(
                "docker", "run", "-d", "--rm", "--name", name, "--network", name,
                "--network-alias", hostname, "-v", f"{work}:/tls:ro", "--user", "0",
                # Read the host's private fixture directory without the image entrypoint changing UID.
                "--entrypoint", "redis-server", "redis:7.4-alpine", "--port", "0", "--tls-port", "6380",
                "--tls-cert-file", "/tls/server.crt", "--tls-key-file", "/tls/server.key",
                "--tls-ca-cert-file", "/tls/ca.crt", "--tls-auth-clients", "yes",
                "--save", "", "--appendonly", "no",
            )
            def redis(*args):
                return run("docker", "exec", name, "redis-cli", "--tls", "--cacert", "/tls/ca.crt",
                           "--cert", "/tls/test-client.crt", "--key", "/tls/test-client.key",
                           "-p", "6380", "--raw", "-e", *args)

            for _ in range(30):
                try:
                    if redis("PING") == "PONG":
                        break
                except subprocess.CalledProcessError:
                    pass
                time.sleep(0.2)
            else:
                raise AssertionError("TLS Redis failed to start")
            secret = uuid.uuid4().hex
            key = "linux:package:example"
            assert redis("SET", key, '{"status":"ready"}') == "OK"
            stream = "test:package:stream"
            assert redis("XADD", stream, "1-0", "status", "queued") == "1-0"
            assert redis("XGROUP", "CREATE", stream, "package-workers", "0-0") == "OK"
            assert "1-0" in redis("XREADGROUP", "GROUP", "package-workers", "consumer", "STREAMS", stream, ">")
            assert redis("ACL", "SETUSER", "package-reader", "on", ">" + secret, "~*",
                         "+cluster|slots", "+info", "+scan", "+memory|usage", "+pttl", "+type", "+ttl",
                         "+latency|latest", "+config|get", "+client|list",
                         "+xrange", "+xinfo|stream", "+xinfo|groups", "+xpending") == "OK"

            handoff = work / "handoff"
            handoff.mkdir()
            handoff.chmod(0o777)
            (handoff / "check.json").write_text(
                json.dumps([{"key": key, "expect": {"type": "string", "ttl": "persistent"}}]),
                encoding="utf-8",
            )
            portable = [
                "run", "--rm", "--platform", platform,
                "--user", "65534:65534", "-v", f"{archive}:/tmp/client.tar.gz:ro",
                "-e", "TERM=xterm-256color",
            ]
            base = [
                *portable, "--network", name, "-v", f"{handoff}:/handoff",
                "-v", f"{work / 'ca.crt'}:/tmp/test-ca.crt:ro",
                "-v", f"{work / 'test-client.crt'}:/tmp/test-client.crt:ro",
                "-v", f"{work / 'test-client.key'}:/tmp/test-client.key:ro",
            ]
            launch = [
                "alpine:3.23@" + runtime_digest, "/bin/sh", "-ec",
                'tar -xzf /tmp/client.tar.gz -C /tmp; exec "$@"',
                "start", "/tmp/" + program,
            ]
            endpoint = [
                "--url", f"rediss://{hostname}:6380", "--user", "package-reader",
                "--ca-cert", "/tmp/test-ca.crt",
            ]
            connection = [*endpoint, "--prefix", "linux:"]
            identity = ["--tls-client-cert", "/tmp/test-client.crt", "--tls-client-key", "/tmp/test-client.key"]
            startup = subprocess.run(
                ["docker", *base, *launch, "--version"], capture_output=True, text=True, timeout=45,
            )
            assert startup.returncode == 0, startup.stderr
            assert startup.stdout.strip() == f"redis-tui-rust {version}"
            def capture_report(*options):
                return subprocess.run(
                    ["docker", *base, "--env", "PACKAGE_SMOKE_PASSWORD", *launch, *connection,
                     "--report", "--password-env", "PACKAGE_SMOKE_PASSWORD", *options],
                    env={**os.environ, "PACKAGE_SMOKE_PASSWORD": secret},
                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30,
                )

            result = capture_report(*identity, "--with-ttl")
            assert result.returncode == 0, result.stderr
            report = result.stdout
            snapshot = json.loads(report)
            assert not snapshot["has_gaps"]
            assert snapshot["connection"]["client_certificate_configured"]
            assert snapshot["sampling"]["scope"][0]["measured"] == 1
            assert snapshot["sampling"]["ranking"][0]["ttl_status"] == "persistent"
            assert snapshot["sampling"]["expiration"]["buckets"][0]["measured"] == 1
            metrics = snapshot["health"][0]["metrics"]
            assert metrics["replication"]["connected_replicas"] == 0
            assert metrics["persistence"]["aof_enabled"] is False
            assert metrics["keyspace"]["complete"] and metrics["keyspace"]["databases"]["0"]["keys"] == 2
            assert all(value not in report for value in (key, secret, hostname, "package-reader"))
            rejected = capture_report()
            assert rejected.returncode == 1 and not rejected.stdout, rejected.stderr
            invalid = capture_report(*identity, "--tls-name", "mismatch.tui-test.invalid")
            assert invalid.returncode == 1 and not invalid.stdout, invalid.stderr
            assert "not valid for name" in invalid.stderr, invalid.stderr

            checked = subprocess.run(
                ["docker", *base, "--env", "PACKAGE_SMOKE_PASSWORD", *launch, *endpoint, *identity,
                 "--check-connection", "--password-env", "PACKAGE_SMOKE_PASSWORD"],
                env={**os.environ, "PACKAGE_SMOKE_PASSWORD": secret},
                check=True, stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=30,
            )
            check_report = json.loads(checked.stdout)
            assert check_report["status"] == "ready" and check_report["routing"]["nodes"][0]["status"] == "ping_denied"
            assert not any(value in checked.stdout for value in (secret, hostname, "package-reader", "/tmp/test-client"))

            manifest = work / "exact keys.json"
            manifest.write_text(json.dumps([key, stream, "linux:missing"]), encoding="utf-8")
            inspected = subprocess.run(
                ["docker", *base, "--env", "PACKAGE_SMOKE_PASSWORD", "-v", f"{manifest}:/tmp/keys.json:ro",
                 *launch, *endpoint, *identity, "--inspect-keys", "/tmp/keys.json", "--password-env", "PACKAGE_SMOKE_PASSWORD"],
                env={**os.environ, "PACKAGE_SMOKE_PASSWORD": secret}, check=True,
                stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=30,
            )
            audit = json.loads(inspected.stdout)
            assert audit["counts"] == {"missing": 1, "read": 2}
            assert [row["type"] for row in audit["keys"]] == ["string", "stream", None]
            assert not any(value in inspected.stdout for value in (key, stream, secret, hostname, "linux:missing"))

            stream_check = {"key": stream, "expect": {"type": "stream", "max_estimated_bytes": 1024 * 1024}}
            manifest.write_text(json.dumps([stream_check] * 40 + [
                {"key": "linux:missing", "expect": {"exists": False}},
            ]), encoding="utf-8")

            def connections_received():
                info = redis("INFO", "stats")
                return int(re.search(r"^total_connections_received:(\d+)", info, re.M)[1])

            before = connections_received()
            verified = subprocess.run(
                ["docker", *base, "--env", "PACKAGE_SMOKE_PASSWORD", "-v", f"{manifest}:/tmp/keys.json:ro",
                 *launch, *endpoint, *identity, "--verify-keys", "/tmp/keys.json", "--password-env", "PACKAGE_SMOKE_PASSWORD"],
                env={**os.environ, "PACKAGE_SMOKE_PASSWORD": secret}, check=True,
                stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=30,
            )
            checked = json.loads(verified.stdout)
            assert checked["verification"]["counts"] == {"passed": 41}
            assert checked["keys"][0]["ttl_seconds"]["status"] == "not_requested"
            # One discovery socket, one shared metadata socket, and the final INFO query.
            assert connections_received() - before == 3

            with spawn("docker", [*base, "--name", name + "-interactive", "-it", *launch, *connection, *identity, "--askpass"], os.environ) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "单机", "按 Enter 开始采样")
                child.send("\r")
                read_screen(child, "大 Key 排行", key)
                child.send("\x1b[18~")
                read_screen(child, "导入 Key 验收规则")
                child.send("/handoff/check.json\r")
                read_screen(child, "Key 发布验收", "通过 1", key)
                child.send("\x1b[20~")
                read_screen(child, "对照连接名称")
                child.send("\r")
                read_screen(child, "对照 Redis", "Enter 验收两端")
                child.send("\x1b")
                read_screen(child, "验收结果", "全部 1/1")
                child.send("\r")
                read_screen(child, "规则详情", "永久", "通过")
                child.send("\x1b")
                read_screen(child, "验收结果", "全部 1/1")
                child.send("\x1b")
                read_screen(child, "大 Key 排行", key)
                child.send("s")
                read_screen(child, "各节点采样范围", "游标已结束")
                child.send("u")
                read_screen(child, "过期分布", "无过期时间")
                child.send("\r")
                read_screen(child, "无过期时间", key)
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1")
                child.send("w")
                read_screen(child, "连接压力", "客户端名称排行")
                child.send("\t")
                read_screen(child, "来源排行")
                child.send("r")
                read_screen(child, "来源排行", "间隔")
                child.send("\x1b")
                read_screen(child, "节点运行状态", "已读取 1/1")
                child.send("v")
                read_screen(child, "延迟事件", "未启用延迟监控", "阈值 0 ms")
                child.send("\x1b")
                read_screen(child, "节点运行状态", "已读取 1/1")
                assert redis("GET", key) == '{"status":"ready"}'
                assert not redis("GET", key + "-missing")
                assert not redis("GET", key + "-missing")
                child.send("L")
                read_screen(child, "节点运行状态", "自动刷新 5 秒", "最近", "命中 33.3%")
                child.send("T")
                read_screen(child, "监控时间线", "自动刷新 5 秒", "手动", "自动")
                child.send("\r")
                read_screen(child, "第 2 轮", "节点读数")
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15/handoff/timeline.json\r")
                read_screen(child, "已保存脱敏报告")
                child.send("E")
                read_screen(child, "导出关联报告", "F2 按路径创建密钥")
                child.send("package-test\t/handoff/link.key\x1bOQ")
                read_screen(child, "已创建关联密钥")
                child.send("\t\x15/handoff/linked.json\r")
                read_screen(child, "已保存关联报告", "节点读数")
                child.send("h")
                read_screen(child, "节点运行状态", "自动刷新 5 秒")
                child.send("j")
                read_screen(child, "复制与持久化", "自动刷新 5 秒", "副本在线 0", "AOF 已关闭")
                child.send("D")
                read_screen(child, "DB 与分片盘点", "DB 0 *", "带过期")
                child.send("\r")
                read_screen(child, "Key 浏览", key, "1 个结果")
                child.send("g")
                read_screen(child, "输入完整 Key")
                child.send(stream + "\r")
                read_screen(child, "Key 详情", stream, "queued")
                child.send("g")
                read_screen(child, "Stream 消费组", "package-workers")
                child.send("\r")
                read_screen(child, "待确认", "package-workers", "consumer", "1-0")
                child.send("\r")
                read_screen(child, "消息预览", "status = queued")
                child.send("/")
                read_screen(child, "查找预览文字")
                child.send("queued\r")
                read_screen(child, "匹配 1/1", "status = queued")
                stop(child)

            assert redis("REPLICAOF", "127.0.0.1", "1") == "OK"
            assert "master_link_status:down" in redis("INFO", "replication")
            with spawn("docker", [*base, "--name", name + "-monitor", "-it", *launch, *connection, *identity, "--askpass"], os.environ) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "单机", "按 Enter 开始采样")
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1", "复制断开")
                child.send("\x1b[19~")
                read_screen(child, "启用自动留证")
                child.send("/handoff\r")
                read_screen(child, "自动留证开启", "已保存 0 份")
                child.send("T")
                read_screen(child, "监控时间线", "复制断开 1")
                deadline = time.monotonic() + 30
                captured = None
                while time.monotonic() < deadline:
                    read_screen(child, "监控时间线")
                    files = sorted(handoff.glob("redis-tui-auto-*.json"))
                    if files:
                        captured = files[-1]
                        break
                    time.sleep(0.25)
                assert captured is not None, "No automatic evidence report appeared"
                read_screen(child, "已自动保存脱敏报告", "已保存 1 份")
                child.send("\x1b[19~")
                read_screen(child, "自动留证已关闭")
                stop(child)
            offline = [*portable, "--network", "none", "-v", f"{handoff}:/handoff:ro", "-it"]
            with spawn("docker", [*offline, *launch, "--connection-form"], os.environ) as child:
                read_screen(child, "连接 Redis", "F3 打开报告")
                child.send("\x1bOR/handoff/timeline.json\r")
                read_screen(child, "离线回放", "监控时间线", "距首轮")
                child.send("F")
                read_screen(child, "仅异常 0/", "没有已记录的异常")
                child.send("F\r")
                read_screen(child, "节点读数", "node-001")
                child.send("\x1b[17~")
                read_screen(child, "对比 1/2")
                child.send("/handoff/linked.json\r")
                read_screen(child, "对比 2/2")
                child.send("/handoff/linked.json\r")
                read_screen(child, "离线报告对比", "报告范围匹配", "匹配节点")
                child.send("\x1b")
                read_screen(child, "离线回放", "节点读数", "node-001")
                child.send("\x1b")
                read_screen(child, "监控时间线", "离线回放")
                child.send("\x1b")
                read_screen(child, "连接 Redis", "F3 打开报告")
                child.send(f"\x1bOR/handoff/{captured.name}\r")
                read_screen(child, "离线回放", "自动留证", "复制断开 1")
                child.send("\x1b")
                read_screen(child, "连接 Redis", "F3 打开报告")
                stop(child, "\x1b")
        finally:
            subprocess.run(
                ["docker", "rm", "-f", name, name + "-interactive", name + "-monitor"],
                check=False, capture_output=True, timeout=15,
            )
            run("docker", "network", "rm", name)
    print(f"PASS Linux {arch}: archive checksum, native executable, mutual TLS, ACL, terminal and redacted report")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: linux_package.py /path/to/Redis-TUI-VERSION-linux-ARCH.tar.gz")
    verify(Path(sys.argv[1]).resolve())
