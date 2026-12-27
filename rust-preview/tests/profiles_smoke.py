#!/usr/bin/env python3
"""Verify the startup connection picker against disposable Redis servers."""

import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


@contextmanager
def redis_fixture(key):
    name = "redis-tui-profiles-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    try:
        for _ in range(25):
            try:
                if redis("PING") == "PONG":
                    break
            except subprocess.CalledProcessError:
                pass
            time.sleep(0.2)
        else:
            raise AssertionError("Redis failed to start")
        port = run("docker", "port", name, "6379/tcp").rsplit(":", 1)[-1]
        password = uuid.uuid4().hex
        assert redis(
            "ACL", "SETUSER", "reader", "on", ">" + password, "~*",
            "+cluster|slots", "+scan", "+memory|usage",
        ) == "OK"
        assert redis("SET", key, "fixture") == "OK"
        yield port, password
    finally:
        run("docker", "rm", "-f", name)


def main(binary, launcher=None):
    with (
        tempfile.TemporaryDirectory(prefix="redis-tui-profiles-smoke-") as directory,
        redis_fixture("atlas:example") as (atlas_port, atlas_password),
        redis_fixture("zephyr:example") as (zephyr_port, zephyr_password),
    ):
        root = Path(directory) / "profiles"
        env = {
            **os.environ, "REDIS_TUI_CONFIG_DIR": str(root),
            "TERM": "xterm-256color", "PATH": "/usr/bin:/bin",
        }
        atlas, zephyr = "Atlas 主库", "Zephyr QA"
        atlas_url = f"redis://127.0.0.1:{atlas_port}"
        zephyr_url = f"redis://127.0.0.1:{zephyr_port}"
        last_used = root / ".last-used"

        def profile_path(name):
            return root / ("p-" + name.encode().hex() + ".connection")

        def startup():
            if launcher:
                return spawn("/bin/sh", [str(launcher)], env)
            return spawn(binary, ["--connection-form"], env)

        def check(password):
            result = subprocess.run(
                [binary, "--url", atlas_url, "--user", "reader", "--password-env", "CHECK_FIXTURE_SECRET", "--check-connection"],
                env={**env, "CHECK_FIXTURE_SECRET": password}, stdin=subprocess.DEVNULL,
                capture_output=True, text=True, timeout=15,
            )
            assert not result.stderr, result.stderr
            assert all(value not in result.stdout for value in (atlas_url, "127.0.0.1", password, "reader"))
            return result.returncode, json.loads(result.stdout)

        code, verified = check(atlas_password)
        assert code == 0 and verified["status"] == "ready"
        assert verified["routing"]["nodes"][0]["status"] == "ping_denied"
        code, denied = check(zephyr_password)
        assert code == 1 and denied["failure"] == {"stage": "redis_connect", "reason": "authentication_failed"}, denied

        with startup() as child:
            read_screen(child, "连接 Redis", "127.0.0.1:6379")
            child.send("\x15" + atlas_url + "\treader\t" + atlas_password + "\x1bOS")
            read_screen(child, "连接检查通过", "已响应 · ACL 禁止 PING", "Esc 返回表单")
            assert not last_used.exists()
            child.send("\r")
            read_screen(child, "大 Key 排行", f"127.0.0.1:{atlas_port}")
            child.send("S")
            read_screen(child, "保存连接名称")
            child.send(atlas + "\r")
            read_screen(child, "已保存连接", atlas)
            assert last_used.read_text() == atlas
            assert profile_path(atlas).read_text().splitlines() == [
                "redis-tui-connection-v1", atlas, "127.0.0.1", atlas_port, "reader", "0", "", "",
            ]
            stop(child)

        legacy = ("\r\n".join([
            "\ufeffredis-tui-connection-v1", zephyr, "127.0.0.1", zephyr_port, "reader", "0", "", "",
        ]) + "\r\n").encode()
        profile_path(zephyr).write_bytes(legacy)

        with startup() as child:
            read_screen(child, "命名连接", atlas_url, zephyr_url)
            child.send("/")
            read_screen(child, "查找连接名称或地址")
            child.send("NO MATCH\r")
            read_screen(child, "没有匹配的连接")
            child.send("/\x15ZEPHYR\r")
            view = read_screen(child, "查找 ZEPHYR", zephyr_url)
            assert atlas_url not in view
            child.send("\r")
            read_screen(child, "连接 Redis", zephyr, "留空可连接无密码实例")
            child.send("\x1b")
            read_screen(child, "命名连接", "查找 ZEPHYR", zephyr_url)
            child.send("/\x15" + atlas_port + "\r")
            view = read_screen(child, "查找 " + atlas_port, atlas_url)
            assert zephyr_url not in view
            child.send("\r")
            read_screen(child, "连接 Redis", atlas, "留空可连接无密码实例")
            child.send(atlas_password + "\r")
            read_screen(child, "大 Key 排行", atlas)
            child.send("\r")
            read_screen(child, "atlas:example")

            child.send("p/\x15ZEPHYR\r\r")
            read_screen(child, "连接 Redis", zephyr, "留空可连接无密码实例")
            child.send(atlas_password + "\x1bOS")
            read_screen(child, "连接检查", "认证失败", "检查 Redis ACL 用户名和密码")
            child.send("\x1b")
            read_screen(child, "连接 Redis", zephyr, "F4 测试连接")
            child.send("\r")
            read_screen(child, "连接 Redis 失败")
            assert last_used.read_text() == atlas
            child.send("\x1b")
            read_screen(child, "命名连接", "查找 ZEPHYR")
            child.send("\x1b")
            read_screen(child, "大 Key 排行", "atlas:example")

            child.send("p/\x15ZEPHYR\r\r")
            read_screen(child, "连接 Redis", zephyr, "留空可连接无密码实例")
            child.send(zephyr_password + "\r")
            view = read_screen(child, "大 Key 排行", zephyr, "按 Enter 开始采样")
            assert "atlas:example" not in view
            child.send("\r")
            read_screen(child, "zephyr:example")
            assert last_used.read_text() == zephyr
            stop(child)

        with startup() as child:
            read_screen(child, "命名连接", atlas_url, zephyr_url)
            child.send("\r")
            read_screen(child, "连接 Redis", zephyr, "留空可连接无密码实例")
            child.send("\x1b")
            read_screen(child, "命名连接")
            stop(child)

        with spawn(binary, ["--connection-form", "--url", atlas_url], env) as child:
            read_screen(child, "连接 Redis", atlas_url)
            stop(child, "\x1b")

        last_used.write_text("removed-profile")
        with startup() as child:
            read_screen(child, "命名连接", atlas_url, zephyr_url)
            child.send("\r")
            read_screen(child, "连接 Redis", atlas, "留空可连接无密码实例")
            child.send("\x1b")
            read_screen(child, "命名连接")
            stop(child)

        assert profile_path(zephyr).read_bytes() == legacy
        assert all(
            password.encode() not in file.read_bytes()
            for password in (atlas_password, zephyr_password)
            for file in root.iterdir() if file.is_file()
        )
        print("PASS startup picker filters legacy and new profiles and selects the last successful connection", flush=True)
        print("PASS connection checks accept an ACL-denied PING, classify wrong credentials, and preserve the active session", flush=True)
        print("PASS failed switches preserve the active results, successful switches isolate results, and passwords stay out of profiles", flush=True)


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        raise SystemExit("Usage: profiles_smoke.py /path/to/redis-tui-rust [/path/to/Start.command]")
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve() if len(sys.argv) == 3 else None)
