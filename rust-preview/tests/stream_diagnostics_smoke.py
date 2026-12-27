#!/usr/bin/env python3
"""Exercise Stream groups and bounded pending reads with a read-only Redis user."""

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
    name = "redis-tui-stream-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no", "--slowlog-log-slower-than", "0",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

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

        run("docker", "exec", name, "sh", "-ec", """
            i=1
            while [ "$i" -le 45 ]; do
                redis-cli -e XADD stream:jobs "$i-0" payload "job-$i" >/dev/null
                i=$((i+1))
            done
            redis-cli -e XADD stream:many '*' payload example >/dev/null
            i=1
            while [ "$i" -le 129 ]; do
                redis-cli -e XGROUP CREATE stream:many "group-$i" '$' >/dev/null
                i=$((i+1))
            done
        """)
        stream = "stream:jobs"
        group = "workers east"
        assert redis("XGROUP", "CREATE", stream, group, "0-0") == "OK"
        assert redis("XGROUP", "CREATE", stream, "caught-up", "$") == "OK"
        assert redis("XGROUP", "CREATE", stream, "unknown-lag", "15-0") == "OK"
        assert "job-24" in redis("XREADGROUP", "GROUP", group, "consumer-blue", "COUNT", "24", "STREAMS", stream, ">")
        assert redis("SLOWLOG", "RESET") == "OK"
        secret = uuid.uuid4().hex
        assert redis(
            "ACL", "SETUSER", "stream-inspector", "on", ">" + secret, "~stream:*",
            "+cluster|slots", "+info", "+type", "+ttl", "+memory|usage",
            "+xrange", "+xinfo|stream", "+xinfo|groups", "+xpending",
        ) == "OK"
        endpoint = run("docker", "port", name, "6379/tcp")
        env = {**os.environ, "TERM": "xterm-256color"}

        def open_key(child, key):
            child.send("g")
            read_screen(child, "输入完整 Key")
            child.send(key + "\r")
            read_screen(child, "Key 详情", key, "stream · 第 1 页")

        def group_calls():
            stats = redis("INFO", "commandstats")
            return int(re.search(r"cmdstat_xinfo\|groups:calls=(\d+)", stats).group(1))

        with spawn(binary, ["--url", f"redis://{endpoint}", "--user", "stream-inspector", "--askpass"], env) as child:
            child.expect_exact("Redis 密码")
            child.send(secret + "\r")
            read_screen(child, "按 Enter 开始采样")
            open_key(child, stream)
            child.send("g")
            groups = read_screen(child, "Stream 消费组", "尚未投递", "待确认", group, "caught-up", "unknown-lag")
            assert re.search(r"workers east\s+21\s+24\s+1", groups), groups
            assert re.search(r"caught-up\s+0\s+0\s+0", groups), groups
            assert re.search(r"unknown-lag\s+—\s+0\s+0", groups), groups
            child.send("\r")
            read_screen(child, "待确认", group, "第 1 页", "consumer-blue", "1-0", "投递次数")
            child.send(">")
            read_screen(child, "待确认", "第 2 页", "21-0", "24-0")
            child.send("<")
            read_screen(child, "待确认", "第 1 页", "1-0")
            child.send("\r")
            read_screen(child, "消息预览", "1-0", "payload = job-1")
            child.send("/")
            read_screen(child, "查找预览文字")
            child.send("job-1\r")
            read_screen(child, "匹配 1/1", "payload = job-1")
            assert redis("XDEL", stream, "1-0") == "1"
            child.send("r")
            read_screen(child, "消息预览", "当前 Stream 已无此消息内容")
            child.send("\x1b")
            read_screen(child, "待确认", "第 1 页", "1-0")
            child.send("\x1b")
            read_screen(child, "Stream 消费组", group)
            child.send("\x1b[B")
            child.send("\r")
            read_screen(child, "待确认", "caught-up", "当前没有待确认消息")
            child.send("P")
            read_screen(child, "输入 Stream 消费组名称")
            child.send(group + "\r")
            read_screen(child, "待确认", group, "consumer-blue")

            child.send("t")
            read_screen(child, "大 Key 排行")
            open_key(child, "stream:many")
            calls = group_calls()
            child.send("g")
            read_screen(child, "Stream 消费组", "共有 129 个消费组", "列表上限 128")
            assert group_calls() == calls
            assert redis("ACL", "SETUSER", "stream-inspector", "-xinfo|stream", "-xinfo|groups") == "OK"
            child.send("r")
            read_screen(child, "XINFO STREAM 读取失败", "当前 ACL 用户没有读取权限")
            child.send("P")
            read_screen(child, "输入 Stream 消费组名称")
            child.send("group-1\r")
            read_screen(child, "待确认", "group-1", "当前没有待确认消息")
            stop(child)

        logged = json.loads(run("docker", "exec", name, "redis-cli", "--json", "-e", "SLOWLOG", "GET", "128"))
        pending = [row[3] for row in logged if row[3][0].upper() == "XPENDING"]
        assert len(pending) >= 6 and all(len(command) == 6 and command[-1] == "21" for command in pending), pending
        assert not any(row[3][0].upper() in {"XREADGROUP", "XACK", "XCLAIM", "XAUTOCLAIM"} for row in logged)
        print("PASS live Stream groups, distinct lag and pending counts, 20-row pages and trimmed messages", flush=True)
        print("PASS large-group guard and direct group lookup with only XPENDING access", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 stream_diagnostics_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
