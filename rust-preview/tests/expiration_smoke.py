#!/usr/bin/env python3
"""Exercise opt-in expiration sampling, grouped rankings, and partial ACL reads."""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    token = uuid.uuid4().hex[:10]
    name = "redis-tui-expiration-" + token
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
        endpoint = f"127.0.0.1:{port}"
        username = "observer-" + token
        secret = uuid.uuid4().hex
        prefix = f"private:{token}:"
        payload = f"secret-value-{uuid.uuid4().hex}"
        assert redis(
            "ACL", "SETUSER", username, "on", ">" + secret, "~*",
            "+cluster|slots", "+info", "+scan", "+memory|usage", "+pttl",
            "+type", "+ttl", "+getrange",
        ) == "OK"
        keys = {
            "persistent": prefix + "persistent",
            "within_hour": prefix + "short",
            "within_day": prefix + "medium",
            "later": prefix + "long",
        }
        assert redis("SET", keys["persistent"], payload) == "OK"
        assert redis("SET", keys["within_hour"], payload * 120, "EX", "600") == "OK"
        assert redis("SET", keys["within_day"], payload * 3, "EX", "7200") == "OK"
        assert redis("SET", keys["later"], payload * 2, "EX", "172800") == "OK"
        assert redis("SET", "outside:" + token, payload * 240) == "OK"
        sizes = {group: int(redis("MEMORY", "USAGE", key)) for group, key in keys.items()}

        env = {**os.environ, "EXPIRATION_PASSWORD": secret, "TERM": "xterm-256color"}
        connection = ["--url", f"redis://{endpoint}", "--user", username, "--prefix", prefix, "--top", "1"]
        forbidden = (endpoint, username, secret, prefix, payload, "NOPERM")

        def snapshot(expected_code, *options):
            result = subprocess.run(
                [binary, *connection, "--report", "--password-env", "EXPIRATION_PASSWORD", *options],
                stdin=subprocess.DEVNULL, capture_output=True, text=True, env=env, timeout=20,
            )
            assert (result.returncode, result.stderr) == (expected_code, "")
            assert not any(value in result.stdout for value in forbidden)
            report = json.loads(result.stdout)
            assert report["has_gaps"] is (expected_code == 2)
            return report["sampling"]

        def scan_counters():
            return re.findall(r"^cmdstat_(?:scan|pttl|memory\|usage):.+", redis("INFO", "commandstats"), re.M)

        def counts():
            return [line.split(",")[0] for line in scan_counters()]

        ordinary = snapshot(0)
        assert ordinary["expiration"] is None
        assert ordinary["ranking"][0]["ttl_status"] == "not_requested"
        assert all(not counter.startswith("cmdstat_pttl:") for counter in counts())

        full = snapshot(0, "--with-ttl")
        expiration = full["expiration"]
        assert expiration["within_hour_max_ms"] == 3_600_000
        assert expiration["within_day_max_ms"] == 86_400_000
        groups = {bucket["group"]: bucket for bucket in expiration["buckets"]}
        assert len(groups) == 6 and sum(group["measured"] for group in groups.values()) == 4
        assert groups["unknown"]["measured"] == groups["missing"]["measured"] == 0
        for name_for_group, size in sizes.items():
            group = groups[name_for_group]
            assert (group["measured"], group["estimated_bytes"], len(group["ranking"])) == (1, size, 1)
        assert full["ranking"] == groups["within_hour"]["ranking"]
        assert groups["persistent"]["ranking"][0]["ttl_ms_at_measurement"] is None
        assert groups["persistent"]["ranking"][0]["ttl_status"] == "persistent"
        assert 500_000 <= full["ranking"][0]["ttl_ms_at_measurement"] <= 600_000
        assert full["scope"][0]["ttl_unknown"] == 0

        assert redis("ACL", "SETUSER", username, "-pttl") == "OK"
        partial = snapshot(2, "--with-ttl")
        unknown = next(group for group in partial["expiration"]["buckets"] if group["group"] == "unknown")
        assert (unknown["measured"], unknown["ttl_permission_denied"]) == (4, 4)
        assert unknown["estimated_bytes"] == sum(sizes.values())
        scope = partial["scope"][0]
        assert (scope["matched"], scope["measured"], scope["ttl_unknown"], scope["ttl_permission_denied"]) == (4, 4, 4, 4)
        assert partial["ranking"][0]["ttl_status"] == "permission_denied"
        ttl_counters = [counter for counter in scan_counters() if counter.startswith("cmdstat_pttl:")]
        assert snapshot(0)["expiration"] is None
        assert ttl_counters == [counter for counter in scan_counters() if counter.startswith("cmdstat_pttl:")]
        assert redis("ACL", "SETUSER", username, f"(+pttl ~{keys['persistent']})") == "OK"
        mixed = snapshot(2, "--with-ttl")
        assert mixed["scope"][0]["ttl_unknown"] == 3
        assert mixed["expiration"]["buckets"][0]["ranking"][0]["ttl_status"] == "persistent"
        assert redis("ACL", "SETUSER", username, "+pttl") == "OK"
        print("PASS expiration is opt-in and grouped across the full sample; ACL denials preserve memory and redaction", flush=True)

        with tempfile.TemporaryDirectory(prefix="redis-tui-ttl-") as directory:
            report_file = Path(directory) / "expiration.json"
            with spawn(binary, [*connection, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "按Enter开始采样")
                child.send("\r")
                read_screen(child, "大Key排行", keys["within_hour"])
                child.send("u")
                read_screen(child, "过期分布", "无过期时间", "1 小时内")
                child.send("\r")
                screen = read_screen(child, "无过期时间", "Top 1", keys["persistent"])
                assert keys["within_hour"] not in screen
                child.send("\r")
                read_screen(child, "Key 详情", keys["persistent"], payload)
                child.send("\x1b")
                read_screen(child, "无过期时间", "Top 1", keys["persistent"])
                child.send("\x1b")
                read_screen(child, "过期分布", "内存占比")
                child.send("\x1b[B\r")
                read_screen(child, "1 小时内", "Top 1", keys["within_hour"])

                before_export = counts()
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(report_file) + "\r")
                read_screen(child, "已保存脱敏报告")
                raw = report_file.read_text()
                assert not any(value in raw for value in forbidden)
                assert json.loads(raw)["sampling"]["expiration"]["buckets"][0]["measured"] == 1
                assert counts() == before_export
                stop(child)
        print("PASS TUI switches from ranking to expiration, drills into live details, and exports without rescanning", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 expiration_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
