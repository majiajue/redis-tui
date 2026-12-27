#!/usr/bin/env python3
"""Check replication and disk persistence diagnostics with disposable Redis."""

import json
import os
import subprocess
import sys
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


START = """
mkdir -p /tmp/primary /tmp/replica
redis-server --port 6379 --dir /tmp/primary --save '' --appendonly yes \
    --repl-diskless-sync yes --repl-diskless-sync-delay 0 --daemonize yes
redis-server --port 6380 --dir /tmp/replica --save '' --appendonly no \
    --replicaof 127.0.0.1 6379 --daemonize yes
exec tail -f /dev/null
"""


def ready(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        try:
            if check():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.2)
    raise AssertionError("Disposable Redis did not reach the expected state")


def main(binary):
    name = "redis-tui-durability-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name,
        "-p", "127.0.0.1::6379", "-p", "127.0.0.1::6380",
        "redis:7.4-alpine", "sh", "-ec", START,
    )

    def redis(port, *args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", "-p", str(port), *args)

    try:
        primary, replica = 6379, 6380
        ready(lambda: "master_link_status:up" in redis(replica, "INFO", "replication"))
        ready(lambda: "state=online" in redis(primary, "INFO", "replication"))
        user = "diagnostics-" + uuid.uuid4().hex[:8]
        password = uuid.uuid4().hex
        key = "private-key-" + uuid.uuid4().hex
        value = "private-value-" + uuid.uuid4().hex
        endpoints = {}
        for port in (primary, replica):
            assert redis(
                port, "ACL", "SETUSER", user, "on", ">" + password, "~*",
                "+cluster|slots", "+info", "+scan", "+memory|usage",
            ) == "OK"
            endpoints[port] = run("docker", "port", name, f"{port}/tcp")

        env = {**os.environ, "DURABILITY_PASSWORD": password, "TERM": "xterm-256color"}

        def connection(port):
            return ["--url", f"redis://{endpoints[port]}", "--user", user]

        def snapshot(port):
            result = subprocess.run(
                [binary, *connection(port), "--report", "--password-env", "DURABILITY_PASSWORD"],
                env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=20, check=True,
            )
            assert not any(term in result.stdout for term in (user, password, key, value, *endpoints.values(), "127.0.0.1"))
            document = json.loads(result.stdout)
            assert not document["has_gaps"]
            return document["health"][0]["metrics"]

        assert redis(primary, "SET", key, value) == "OK"
        assert redis(primary, "WAIT", "1", "5000") == "1"
        assert redis(primary, "BGSAVE").startswith("Background saving started")
        ready(lambda: "rdb_bgsave_in_progress:0" in redis(primary, "INFO", "persistence"))
        metrics = snapshot(primary)
        replication = metrics["replication"]
        assert replication["online_replicas"] == replication["connected_replicas"] == 1
        assert replication["offset_samples"] == 1 and replication["max_unacknowledged_bytes"] >= 0
        assert replication["max_ack_age_seconds"] >= 0
        assert 0 < replication["backlog_history_bytes"] <= replication["backlog_capacity_bytes"]
        persistence = metrics["persistence"]
        assert persistence["rdb_saves_since_start"] >= 1 and persistence["rdb_background_status"] == "ok"
        assert persistence["aof_enabled"] is True and persistence["aof_write_status"] == "ok"

        with spawn(binary, [*connection(primary), "--askpass"], env, (24, 48)) as child:
            child.expect_exact("Redis 密码")
            child.send(password + "\r")
            read_screen(child, "按 Enter 开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "已读取 1/1")
            child.send("j")
            read_screen(child, "复制与持久化", "副本在线 1", "AOF 写入 正常", "AOF fsync 待执行")
            run(
                "docker", "exec", name, "sh", "-ec",
                "mv /tmp/primary/dump.rdb /tmp/previous.rdb; mkdir /tmp/primary/dump.rdb",
            )
            assert redis(primary, "BGSAVE").startswith("Background saving started")
            ready(lambda: "rdb_last_bgsave_status:err" in redis(primary, "INFO", "persistence"))
            child.send("r")
            read_screen(child, "RDB 后台保存 失败", "AOF 写入 正常")
            child.send("\x1b")
            read_screen(child, "节点运行状态", "落盘失败")
            child.send("TF")
            read_screen(child, "监控时间线", "仅异常 1/2 轮", "落盘失败 1")
            child.send("\r")
            read_screen(child, "第 2 轮", "节点读数", "落盘失败")
            stop(child)
        assert snapshot(primary)["persistence"]["rdb_background_status"] == "error"
        print("PASS primary diagnostics and report show live replica ACKs, AOF status, and a real RDB save failure", flush=True)

        metrics = snapshot(replica)
        assert metrics["replica_link_up"] is True and metrics["replication"]["upstream_idle_seconds"] >= 0
        assert metrics["persistence"]["aof_enabled"] is False and metrics["persistence"]["aof_write_status"] is None
        with spawn(binary, [*connection(replica), "--askpass"], env) as child:
            child.expect_exact("Redis 密码")
            child.send(password + "\r")
            read_screen(child, "按 Enter 开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "已读取 1/1")
            child.send("j")
            read_screen(child, "上游链路 已连接", "全量同步 未进行", "AOF 已关闭")
            redis(primary, "SHUTDOWN", "NOSAVE")
            ready(lambda: "master_link_status:down" in redis(replica, "INFO", "replication"))
            child.send("r")
            read_screen(child, "上游链路 已断开", "断开时长")
            child.send("TF")
            read_screen(child, "监控时间线", "仅异常 1/2 轮", "复制断开 1")
            stop(child)
        metrics = snapshot(replica)
        assert metrics["replica_link_up"] is False and metrics["replication"]["upstream_down_seconds"] >= 0
        print("PASS replica diagnostics show upstream loss and disabled AOF", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 durability_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
