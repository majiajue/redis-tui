#!/usr/bin/env python3
"""Verify authenticated Sentinel discovery, promotion, and profile reuse."""

import argparse
import json
import os
import random
import socket
import subprocess
import tempfile
import time
import uuid
from contextlib import ExitStack
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop
from tls_smoke import make_certificates


START = """
primary=$1
replica=$2
stale=$3
service=$4
shift 4
for port in "$primary" "$replica"; do
    mkdir -p "/tmp/redis-$port"
    role=
    if [ "$port" = "$replica" ]; then role="--replicaof 127.0.0.1 $primary"; fi
    redis-server --port "$port" --dir "/tmp/redis-$port" --protected-mode no \
        --save '' --appendonly no --repl-diskless-sync-delay 0 --daemonize yes $role
done
for port in "$stale" "$@"; do
    monitored=$primary
    quorum=2
    if [ "$port" = "$stale" ]; then monitored=$replica; quorum=3; fi
    cat > "/tmp/sentinel-$port.conf" <<EOF
port $port
protected-mode no
dir /tmp
sentinel monitor $service 127.0.0.1 $monitored $quorum
sentinel down-after-milliseconds $service 3000
sentinel failover-timeout $service 10000
EOF
    redis-server "/tmp/sentinel-$port.conf" --sentinel --daemonize yes
done
exec tail -f /dev/null
"""


def pick_ports(count):
    sockets = []
    try:
        for port in random.sample(range(21100, 26000), 40):
            sock = socket.socket()
            try:
                sock.bind(("127.0.0.1", port))
            except OSError:
                sock.close()
                continue
            sockets.append(sock)
            if len(sockets) == count:
                return [sock.getsockname()[1] for sock in sockets]
        raise AssertionError("Insufficient loopback ports for test")
    finally:
        for sock in sockets:
            sock.close()


def ready(check, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if check():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.3)
    raise AssertionError("Sentinel fixture did not reach the expected state")


def main(binary):
    token = uuid.uuid4().hex[:10]
    name = "redis-tui-sentinel-" + token
    service = "private-service-" + token
    primary, replica, stale, first, second, third, missing = pick_ports(7)
    sentinels = [first, second, third]
    ports = [primary, replica, stale, *sentinels]
    published = [value for port in ports for value in ("-p", f"127.0.0.1:{port}:{port}")]
    run(
        "docker", "run", "-d", "--rm", "--name", name, *published, "redis:7.4-alpine",
        "sh", "-ec", START, "sentinel-fixture", str(primary), str(replica), str(stale),
        service, *map(str, sentinels),
    )

    def redis(port, *args):
        return run("docker", "exec", name, "redis-cli", "-e", "--raw", "-p", str(port), *args)

    try:
        ready(lambda: "master_link_status:up" in redis(replica, "INFO", "replication"))
        ready(lambda: all(redis(port, "SENTINEL", "CKQUORUM", service).startswith("OK") for port in sentinels))
        ready(lambda: len(redis(first, "SENTINEL", "REPLICAS", service).splitlines()) > 0)
        redis_user, sentinel_user = "redis-" + token, "monitor-" + token
        redis_pw, sentinel_pw = uuid.uuid4().hex, uuid.uuid4().hex
        for port in (primary, replica):
            assert redis(
                port, "ACL", "SETUSER", redis_user, "on", ">" + redis_pw, "~*",
                "+role", "+select", "+scan", "+memory|usage", "+info", "+type", "+ttl", "+getrange",
            ) == "OK"
        for port in (stale, *sentinels):
            assert redis(
                port, "ACL", "SETUSER", sentinel_user, "on", ">" + sentinel_pw,
                "+sentinel|get-master-addr-by-name",
            ) == "OK"

        old_key, new_key = f"sample:{token}:original", f"sample:{token}:promoted"
        assert redis(primary, "-n", "1", "SET", old_key, '{"stage":"original"}') == "OK"
        assert redis(primary, "-n", "1", "WAIT", "1", "5000") == "1"
        assert redis(stale, "SENTINEL", "GET-MASTER-ADDR-BY-NAME", service).splitlines()[1] == str(replica)
        with tempfile.TemporaryDirectory(prefix="redis-tui-sentinel-profile-") as directory:
            root = Path(directory)
            profile_dir = root / "profiles"
            config = root / "sentinel.json"

            def configuration(path, nodes, service_name=service):
                path.write_text(json.dumps({
                    "service": service_name,
                    "endpoints": [f"redis://127.0.0.1:{port}" for port in nodes],
                    "username": sentinel_user,
                }), encoding="utf-8")

            configuration(config, [missing, stale, *sentinels])
            connection = ["--url", "redis://127.0.0.1:6379/1", "--user", redis_user]
            settings = ["--sentinel-config", str(config)]
            env = {
                **os.environ, "TERM": "xterm-256color", "REDIS_TUI_CONFIG_DIR": str(profile_dir),
                "SENTINEL_SMOKE_REDIS": redis_pw, "SENTINEL_SMOKE_MONITOR": sentinel_pw,
            }
            forbidden = (redis_user, redis_pw, sentinel_user, sentinel_pw, service, str(config), old_key, new_key, "127.0.0.1")

            def report(*fields):
                return subprocess.run(
                    [binary, *fields, "--prefix", "sample:", "--report", "--password-env", "SENTINEL_SMOKE_REDIS",
                     "--sentinel-password-env", "SENTINEL_SMOKE_MONITOR"],
                    capture_output=True, text=True, stdin=subprocess.DEVNULL, env=env, timeout=25,
                )

            def snapshot(*fields):
                result = report(*fields)
                assert result.returncode == 0, result.stderr
                assert not any(term in result.stdout for term in forbidden)
                document = json.loads(result.stdout)
                assert (document["connection"]["mode"], document["connection"]["db"]) == ("sentinel", 1)
                return document

            sample = snapshot(*connection, *settings)["sampling"]
            assert sample["scope"][0]["measured"] == 1
            unavailable = root / "different-service.json"
            configuration(unavailable, [first], "missing-" + token)
            unknown = report(*connection, "--sentinel-config", str(unavailable))
            assert unknown.returncode == 1 and not unknown.stdout and "未找到" in unknown.stderr
            stale_only = root / "stale.json"
            configuration(stale_only, [stale])
            refused = report(*connection, "--sentinel-config", str(stale_only))
            assert refused.returncode == 1 and not refused.stdout and "当前不是主节点" in refused.stderr
            misconfigured = subprocess.run(
                [binary, *connection, *settings, "--report", "--password-env", "SENTINEL_SMOKE_REDIS",
                 "--sentinel-password-env", "SENTINEL_SMOKE_REDIS"],
                env=env, capture_output=True, text=True, timeout=25,
            )
            assert misconfigured.returncode == 1 and not misconfigured.stdout
            assert "认证" in misconfigured.stderr or "password" in misconfigured.stderr.lower(), misconfigured.stderr

            def check(config_path, redis_env="SENTINEL_SMOKE_REDIS", sentinel_env="SENTINEL_SMOKE_MONITOR"):
                result = subprocess.run(
                    [binary, *connection, "--sentinel-config", config_path, "--check-connection",
                     "--password-env", redis_env, "--sentinel-password-env", sentinel_env],
                    env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=25,
                )
                assert not result.stderr and not any(value in result.stdout for value in forbidden)
                return result.returncode, json.loads(result.stdout)

            code, check_result = check(config)
            assert code == 0 and check_result["connection"] == {"mode": "sentinel", "db": 1}, check_result
            assert check_result["routing"]["nodes"][0]["status"] == "ping_denied"
            code, check_result = check(config, sentinel_env="SENTINEL_SMOKE_REDIS")
            assert code == 1 and check_result["failure"] == {"stage": "sentinel_lookup", "reason": "authentication_failed"}
            code, check_result = check(config, redis_env="SENTINEL_SMOKE_MONITOR")
            assert code == 1 and check_result["failure"] == {"stage": "sentinel_primary", "reason": "authentication_failed"}
            code, check_result = check(unavailable)
            assert code == 1 and check_result["failure"] == {"stage": "sentinel_lookup", "reason": "service_not_found"}
            code, check_result = check(stale_only)
            assert code == 1 and check_result["failure"] == {"stage": "sentinel_primary", "reason": "primary_not_confirmed"}
            print("PASS separate ACLs, unavailable endpoints, unknown service, and rejected stale replica", flush=True)

            with (
                spawn(binary, [*connection, *settings, "--prefix", "sample:", "--askpass", "--sentinel-askpass"], env) as child,
                ExitStack() as terminals,
            ):
                child.expect_exact("Redis 密码")
                child.send(redis_pw + "\r")
                child.expect_exact("Sentinel 密码")
                child.send(sentinel_pw + "\r")
                read_screen(child, "Sentinel", f"127.0.0.1:{primary}", "DB 1")
                child.send("D")
                read_screen(child, "DB 与分片盘点", "DB 1 *")
                child.send("\r")
                read_screen(child, "Key 浏览", old_key, "DB 1")
                child.send("t")
                child.send("\r")
                read_screen(child, "大Key排行", old_key)
                child.send("S")
                read_screen(child, "保存连接名称")
                child.send("sentinel-fixture\r")
                read_screen(child, "已保存连接 sentinel-fixture")
                saved = next(profile_dir.glob("*.connection")).read_text()
                assert saved.startswith("redis-tui-connection-v2\n")
                assert str(config) in saved and redis_pw not in saved and sentinel_pw not in saved
                child.send("a")
                read_screen(child, "基线1个Key")

                watcher = terminals.enter_context(spawn(binary, [
                    *connection, *settings, "--askpass", "--sentinel-askpass",
                ], env))
                watcher.expect_exact("Redis 密码")
                watcher.send(redis_pw + "\r")
                watcher.expect_exact("Sentinel 密码")
                watcher.send(sentinel_pw + "\r")
                read_screen(watcher, "Sentinel", f"127.0.0.1:{primary}", "DB 1")
                watcher.send("h")
                read_screen(watcher, "节点运行状态", "已读取 1/1", f"127.0.0.1:{primary}")
                watcher.send("L")
                read_screen(watcher, "自动刷新 5 秒", f"127.0.0.1:{primary}")

                assert redis(first, "SENTINEL", "FAILOVER", service) == "OK"
                ready(lambda: redis(replica, "ROLE").splitlines()[0] == "master", 45)
                ready(lambda: all(
                    redis(port, "SENTINEL", "GET-MASTER-ADDR-BY-NAME", service).splitlines()[1] == str(replica)
                    for port in sentinels
                ), 45)
                ready(lambda: redis(primary, "ROLE").splitlines()[0] == "slave", 45)
                assert redis(first, "SHUTDOWN", "NOSAVE") == ""
                assert redis(replica, "-n", "1", "SET", new_key, '{"stage":"promoted"}') == "OK"

                view = read_screen(watcher, "自动刷新 5 秒", "已读取 1/1", f"127.0.0.1:{replica}", "DB 1")
                assert f"127.0.0.1:{primary}" not in view
                watcher.send("Le")
                read_screen(watcher, "保存脱敏排障报告")
                timeline = root / "sentinel timeline.json"
                watcher.send("\x15" + str(timeline) + "\r")
                read_screen(watcher, "已保存脱敏报告")
                raw = timeline.read_text(encoding="utf-8")
                assert not any(value in raw for value in forbidden)
                timeline_report = json.loads(raw)
                events = timeline_report["health_history"]["rounds"]
                switched = next(event for event in events if event["routing_changed"])
                assert events[0]["nodes"][0]["node"] != switched["nodes"][0]["node"]
                assert timeline_report["health"][0]["node"] == switched["nodes"][0]["node"]
                stop(watcher)
                print("PASS live monitoring reroutes automatically after Sentinel promotion", flush=True)

                child.send("r")
                read_screen(child, "主节点已切换", "请重新采样", f"127.0.0.1:{replica}")
                child.send("a")
                read_screen(child, "请先完成一次有结果的大Key采样")
                child.send("r")
                read_screen(child, "大Key排行", old_key, new_key)
                child.send("g")
                read_screen(child, "输入完整 Key")
                child.send(new_key + "\r")
                read_screen(child, "Key详情", "JSON 预览", '"stage": "promoted"', f"127.0.0.1:{replica}")
                child.send("d")
                read_screen(child, "切换 DB")
                child.send("\x150\r")
                read_screen(child, "已切换到 DB 0")
                child.send("t")
                child.send("r")
                read_screen(child, "没有测量到匹配的 Key")
                stop(child)

            assert snapshot("--profile", "sentinel-fixture")["sampling"]["scope"][0]["measured"] == 2
            manifest = root / "promoted service.json"
            manifest.write_text(json.dumps([old_key, new_key]), encoding="utf-8")
            inspected = subprocess.run(
                [binary, "--profile", "sentinel-fixture", "--inspect-keys", manifest,
                 "--password-env", "SENTINEL_SMOKE_REDIS", "--sentinel-password-env", "SENTINEL_SMOKE_MONITOR"],
                env=env, check=True, capture_output=True, stdin=subprocess.DEVNULL, encoding="utf-8", timeout=25,
            )
            audit = json.loads(inspected.stdout)
            assert audit["connection"] == {"mode": "sentinel", "db": 1}
            assert audit["counts"] == {"read": 2}
            assert audit["primary_verification"] == {"confirmed": True, "replayed": False}
            assert not any(value in inspected.stdout for value in forbidden)
            with spawn(binary, ["--connection-form"], env) as child:
                read_screen(child, "命名连接", "sentinel-fixture")
                child.send("\r")
                read_screen(child, "连接 Redis", "Sentinel 密码")
                child.send(redis_pw + "\t" * 5 + sentinel_pw + "\r")
                read_screen(child, "Sentinel", f"127.0.0.1:{replica}", "DB 1")
                stop(child)
            print("PASS live promotion, cached baseline invalidation, DB switching, and password-free profile reuse", flush=True)
    finally:
        run("docker", "rm", "-f", name)


def tls_smoke(binary):
    name = "redis-tui-sentinel-tls-" + uuid.uuid4().hex[:8]
    data_port, sentinel_port = pick_ports(2)
    hostname = "redis.tui-test.invalid"
    with tempfile.TemporaryDirectory(prefix="redis-tui-sentinel-tls-") as directory:
        work = Path(directory)
        make_certificates(work)
        (work / "startup.sh").write_text(
            f"redis-server --port 0 --tls-port {data_port} --protected-mode no "
            "--tls-auth-clients no --tls-cert-file /tls/server.crt --tls-key-file /tls/server.key "
            "--tls-ca-cert-file /tls/ca.crt --save '' --appendonly no --daemonize yes\n"
            "cp /tls/sentinel.conf /tmp/sentinel.conf\n"
            "exec redis-server /tmp/sentinel.conf --sentinel\n",
            encoding="utf-8",
        )
        (work / "sentinel.conf").write_text(
            f"port 0\ntls-port {sentinel_port}\nprotected-mode no\n"
            "tls-auth-clients no\ntls-replication yes\n"
            "tls-cert-file /tls/server.crt\ntls-key-file /tls/server.key\ntls-ca-cert-file /tls/ca.crt\n"
            f"sentinel monitor tls-service 127.0.0.1 {data_port} 1\n",
            encoding="utf-8",
        )
        run(
            "docker", "run", "-d", "--rm", "--name", name,
            "-p", f"127.0.0.1:{data_port}:{data_port}", "-p", f"127.0.0.1:{sentinel_port}:{sentinel_port}",
            "-v", f"{work}:/tls:ro", "redis:7.4-alpine", "sh", "-e", "/tls/startup.sh",
        )
        try:
            def redis(port, *args):
                return run("docker", "exec", name, "redis-cli", "-p", str(port), "--tls",
                           "--cacert", "/tls/ca.crt", "--raw", "-e", *args)

            ready(lambda: redis(sentinel_port, "PING") == "PONG")
            assert redis(data_port, "SET", "tls:sentinel:fixture", "safe") == "OK"
            args = ["--url", "rediss://127.0.0.1:6379", "--ca-cert", str(work / "ca.crt")]

            def invoke(sentinel_name, redis_name, *mode):
                config = work / "tls-sentinel.json"
                config.write_text(json.dumps({
                    "service": "tls-service", "endpoints": [f"rediss://127.0.0.1:{sentinel_port}"],
                    "ca_cert": "ca.crt", "tls_name": sentinel_name,
                }), encoding="utf-8")
                return subprocess.run(
                    [binary, *args, "--tls-name", redis_name, "--sentinel-config", config, *mode],
                    capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=20,
                )

            valid = invoke(hostname, hostname, "--prefix", "tls:", "--report")
            assert valid.returncode == 0, valid.stderr
            assert json.loads(valid.stdout)["sampling"]["scope"][0]["measured"] == 1
            manifest = work / "tls-keys.json"
            manifest.write_text(json.dumps([{
                "key": "tls:sentinel:fixture", "expect": {"type": "string"},
            }]), encoding="utf-8")
            verified = invoke(hostname, hostname, "--verify-keys", manifest)
            assert verified.returncode == 0, verified.stderr
            audit = json.loads(verified.stdout)
            assert audit["primary_verification"] == {"confirmed": True, "replayed": False}
            assert audit["verification"] == {"status": "passed", "counts": {"passed": 1}}

            bad_sentinel = invoke("sentinel-mismatch.invalid", hostname, "--report")
            assert bad_sentinel.returncode == 1 and "Sentinel 查询主节点失败" in bad_sentinel.stderr
            bad_data = invoke(hostname, "data-mismatch.invalid", "--report")
            assert bad_data.returncode == 1 and "无法确认 Redis 主节点" in bad_data.stderr
            assert not bad_sentinel.stdout and not bad_data.stdout
            assert all("not valid for name" in result.stderr for result in (bad_sentinel, bad_data))
            for sentinel_name, redis_name, stage in [
                ("sentinel-mismatch.invalid", hostname, "sentinel_lookup"),
                (hostname, "data-mismatch.invalid", "sentinel_primary"),
            ]:
                checked = invoke(sentinel_name, redis_name, "--check-connection")
                assert checked.returncode == 1 and not checked.stderr, checked.stderr
                failure = json.loads(checked.stdout)["failure"]
                assert failure == {"stage": stage, "reason": "certificate_rejected"}, failure
            print("PASS real TLS Sentinel and Redis use separate verification names and reject either mismatch", flush=True)
        finally:
            run("docker", "rm", "-f", name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--tls", action="store_true")
    options = parser.parse_args()
    (tls_smoke if options.tls else main)(options.binary.resolve())
