#!/usr/bin/env python3
"""Exercise resumable Key browsing against a disposable Redis instance."""

import os
import re
import subprocess
import sys
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    name = "redis-tui-browse-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def scan_calls():
        field = re.search(r"^cmdstat_scan:calls=(\d+)", redis("INFO", "commandstats"), re.M)
        return int(field[1]) if field else 0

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

        data = []
        for number in range(6123):
            key = f"browse:{number:04d}"
            data.append(f"*3\r\n$3\r\nSET\r\n${len(key)}\r\n{key}\r\n$2\r\nOK\r\n")
        seeded = subprocess.run(
            ["docker", "exec", "-i", name, "redis-cli", "--pipe"],
            input="".join(data), encoding="ascii", capture_output=True, check=True, timeout=15,
        )
        assert "errors: 0, replies: 6123" in seeded.stdout
        assert redis("-n", "5", "SET", "browse:db5", "separate") == "OK"
        port = run("docker", "port", name, "6379/tcp").rsplit(":", 1)[-1]
        env = {**os.environ, "TERM": "xterm-256color"}
        connection = ["--url", f"redis://127.0.0.1:{port}"]

        with spawn(binary, [*connection, "--prefix", "browse:"], env) as child:
            read_screen(child, "按 Enter 开始采样")
            child.send("b")
            read_screen(child, "第 1 批", "1000 个结果", "达到样本上限")
            child.send("]")
            read_screen(child, "第 2 批", "1000 个结果", "达到样本上限")
            calls = scan_calls()
            child.send("[")
            read_screen(child, "第 1 批", "1000 个结果")
            child.send("]")
            read_screen(child, "第 2 批", "1000 个结果")
            assert scan_calls() == calls

            for page in range(3, 7):
                child.send("]")
                read_screen(child, f"第 {page} 批", "1000 个结果")
            child.send("]")
            read_screen(child, "第 7 批", "123 个结果", "1/1 节点游标已结束")
            calls = scan_calls()
            for page in range(6, 2, -1):
                child.send("[")
                read_screen(child, f"第 {page} 批", "1000 个结果")
            child.send("[")
            read_screen(child, "第 3 批", "1000 个结果")
            assert scan_calls() == calls

            child.send("r")
            read_screen(child, "第 1 批", "1000 个结果")
            assert scan_calls() > calls
            child.send("f")
            read_screen(child, "编辑前缀")
            child.send("\x15missing:\r")
            read_screen(child, "第 1 批", "达到轮次上限", "按 ] 继续扫描")
            calls = scan_calls()
            child.send("]")
            read_screen(child, "第 2 批", "1/1 节点游标已结束", "这一批没有匹配结果")
            assert 0 < scan_calls() - calls < 50
            child.send("[")
            read_screen(child, "第 1 批", "达到轮次上限")
            child.send("d")
            read_screen(child, "切换 DB")
            child.send("\x155\r")
            read_screen(child, "已切换到 DB 5")
            child.send("f")
            read_screen(child, "编辑前缀")
            child.send("\x15browse:\r")
            read_screen(child, "DB 5", "第 1 批", "1/1 节点游标已结束", "browse:db5")
            stop(child)

        with spawn(binary, [*connection, "--prefix", "browse:"], env) as child:
            read_screen(child, "按 Enter 开始采样")
            child.send("b")
            read_screen(child, "第 1 批", "1000 个结果")
            assert redis("CLIENT", "PAUSE", "1200", "ALL") == "OK"
            child.send("]")
            read_screen(child, "正在继续扫描 Key")
            child.send("\x1b")
            read_screen(child, "第 2 批", "已取消", "] 下一批")
            assert redis("PING") == "PONG"
            child.send("]")
            read_screen(child, "第 3 批", "1000 个结果")
            calls = scan_calls()
            # A cursor belongs to the connection that produced it. A new process at the same
            # endpoint must never receive a stale cursor.
            assert int(redis("CLIENT", "KILL", "TYPE", "NORMAL", "SKIPME", "yes")) >= 1
            child.send("]")
            read_screen(child, "第 4 批", "0/1 节点游标已结束")
            assert scan_calls() == calls
            child.send("r")
            read_screen(child, "第 1 批", "1000 个结果")
            assert scan_calls() > calls
            stop(child)

        print("PASS resumable browse retains overflow and cancellation progress, bounds history, and refuses a stale connection")
    finally:
        subprocess.run(["docker", "rm", "-f", name], check=True, capture_output=True, timeout=20)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
