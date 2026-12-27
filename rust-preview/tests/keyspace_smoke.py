#!/usr/bin/env python3
"""Verify DB inventory, bounded browse and failed DB switches with real Redis."""

import json
import os
import re
import subprocess
import sys
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    name = "redis-tui-keyspace-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def scan_calls():
        calls = re.search(r"^cmdstat_scan:calls=(\d+)", redis("INFO", "commandstats"), re.M)
        return int(calls[1]) if calls else 0

    try:
        for _ in range(30):
            try:
                if redis("PING") == "PONG":
                    break
            except subprocess.CalledProcessError:
                pass
            time.sleep(0.2)
        else:
            raise AssertionError("Redis failed to start")

        host = run("docker", "port", name, "6379/tcp")
        secret = uuid.uuid4().hex
        user = "keyspace-" + uuid.uuid4().hex[:8]
        prefix = "p-" + uuid.uuid4().hex[:6] + ":"
        admin = [binary, "--url", f"redis://{host}"]
        env = {**os.environ, "KEYSPACE_SMOKE_PASSWORD": secret, "TERM": "xterm-256color"}
        with spawn(binary, admin[1:], env, (24, 48)) as child:
            read_screen(child, "按 Enter 开始采样")
            child.send("D")
            read_screen(child, "DB 与分片盘点", "暂无含 Key 的 DB")
            assert scan_calls() == 0
            stop(child)

        assert redis("SET", prefix + "db0", "one") == "OK"
        assert redis("SET", prefix + "expire", "two", "EX", "3600") == "OK"
        assert redis("-n", "5", "SET", prefix + "db5", '{"origin":"from-db5"}') == "OK"
        assert redis("-n", "5", "SET", "private-outside-prefix", "different") == "OK"
        assert redis(
            "ACL", "SETUSER", user, "on", ">" + secret, "~*",
            "+cluster|slots", "+info", "+scan", "+memory|usage", "+type", "+ttl", "+getrange",
        ) == "OK"
        args = [*admin[1:], "--user", user, "--prefix", prefix]
        with spawn(binary, [*args, "--askpass"], env, (24, 48)) as child:
            child.expect_exact("Redis 密码")
            child.send(secret + "\r")
            read_screen(child, "DB 0", "按 Enter 开始采样")
            child.send("D")
            screen = read_screen(child, "2 个 DB", "DB 0 *", "DB 5", "带过期", "无过期")
            assert re.search(r"DB 0 \*\s+2\s+1\s+1", screen), screen
            assert re.search(r"DB 5\s+2\s+0\s+2", screen), screen
            assert scan_calls() == 0
            child.send("\x1b[B\r")
            read_screen(child, "DB 与分片盘点", "当前 DB 0", "无法切换到 DB 5")
            assert scan_calls() == 0
            assert redis("ACL", "SETUSER", user, "+select") == "OK"
            child.send("\r")
            screen = read_screen(child, "DB 5", "Key 浏览", prefix + "db5")
            assert prefix + "db0" not in screen and "private-outside-prefix" not in screen
            assert scan_calls() > 0
            child.send("\r")
            read_screen(child, "Key 详情", "from-db5")
            child.send("D")
            read_screen(child, "DB 5 *", "2 个 DB")
            stop(child)

        result = subprocess.run(
            [binary, *args, "--report", "--password-env", "KEYSPACE_SMOKE_PASSWORD"],
            env=env, check=True, capture_output=True, encoding="utf-8",
            stdin=subprocess.DEVNULL, timeout=20,
        )
        assert not any(term in result.stdout for term in (
            host, user, secret, prefix, "private-outside-prefix", "from-db5",
        ))
        dbs = json.loads(result.stdout)["health"][0]["metrics"]["keyspace"]
        assert dbs["complete"] and set(dbs["databases"]) == {"0", "5"}
        assert dbs["databases"]["0"]["keys"] == dbs["databases"]["5"]["keys"] == 2
        assert dbs["databases"]["0"]["expiring_keys"] == 1
        assert dbs["databases"]["5"]["expiring_keys"] == 0
        print("PASS standalone inventory reads real DB counts, keeps ACL failures in place, and uses bounded browse")
    finally:
        subprocess.run(["docker", "rm", "-f", name], check=True, capture_output=True, timeout=20)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
