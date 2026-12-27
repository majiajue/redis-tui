#!/usr/bin/env python3
"""Exercise local preview navigation and search against a disposable Redis."""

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
    name = "redis-tui-text-" + uuid.uuid4().hex[:8]
    run("docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no")

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def fetches():
        return int(re.search(r"cmdstat_getrange:calls=(\d+)", redis("INFO", "commandstats"))[1])

    try:
        for _ in range(50):
            try:
                if redis("PING") == "PONG":
                    break
            except subprocess.CalledProcessError:
                pass
            time.sleep(0.1)
        else:
            raise AssertionError("Redis failed to start")

        value = {"header": "HEAD-MARK", "early": "NEEDLE[1] FIRST-HIT",
                 "body": "测试" * 260, "late": "NEEDLE[1] LAST-HIT", "footer": "END-MARK"}
        assert redis("SET", "preview:json", json.dumps(value, ensure_ascii=False)) == "OK"
        assert redis("SET", "preview:text", "PLAIN-HEAD\n\n" + "文本" * 300 + "\nPLAIN-END") == "OK"
        endpoint = run("docker", "port", name, "6379/tcp")
        env = {**os.environ, "TERM": "xterm-256color"}

        def lookup(child, key):
            child.send("g")
            read_screen(child, "输入完整 Key")
            child.send(key + "\r")

        def find(child, query, *expected):
            child.send("/")
            read_screen(child, "查找预览文字")
            child.send("\x15" + query + "\r")
            return read_screen(child, *expected)

        with spawn(binary, ["--url", f"redis://{endpoint}"], env, dimensions=(25, 52)) as child:
            read_screen(child, "按 Enter 开始采样")
            lookup(child, "preview:json")
            read_screen(child, "JSON 预览", "HEAD-MARK")
            requests = fetches()
            child.send("\x1b[6~")
            read_screen(child, "JSON 预览", "测试测试测试测试")
            child.send("\x1b[F")
            read_screen(child, "JSON 预览", "END-MARK")
            child.send("\x1b[B")
            read_screen(child, "JSON 预览", "END-MARK")
            child.send("\x1b[H")
            read_screen(child, "JSON 预览", "HEAD-MARK")
            find(child, "NEEDLE[1]", "匹配 1/2", "FIRST-HIT")
            child.send("n")
            read_screen(child, "匹配 2/2", "LAST-HIT")
            child.received = ""
            child.setwinsize(29, 88)
            read_screen(child, "匹配 2/2", "LAST-HIT", "END-MARK")
            child.send("N")
            read_screen(child, "匹配 1/2", "FIRST-HIT")
            find(child, "needle[1]", "未找到匹配")
            cleared = find(child, "", "JSON 预览", "FIRST-HIT", "n/N 切换匹配")
            assert "未找到匹配" not in cleared, cleared
            assert fetches() == requests

            child.send("\x1b")
            read_screen(child, "大 Key 排行")
            lookup(child, "preview:text")
            read_screen(child, "String 预览", "PLAIN-HEAD")
            child.send("\x1b[F")
            read_screen(child, "String 预览", "PLAIN-END")
            child.send("\x1b[5~")
            read_screen(child, "String 预览", "文本文本文本文本")
            find(child, "PLAIN-HEAD", "匹配 1/1", "PLAIN-HEAD")
            stop(child)

        print("PASS terminal-width wrapping, resize, page jumps, plain and JSON find without Redis rereads")
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
