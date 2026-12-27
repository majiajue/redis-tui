#!/usr/bin/env python3
"""Verify report privacy, partial-result semantics, and local file handling."""

import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    name = "redis-tui-report-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
        "--slowlog-log-slower-than", "0",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def info_calls():
        return int(re.search(r"^cmdstat_info:calls=(\d+)", redis("INFO", "commandstats"), re.M)[1])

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
        username = "observer-" + uuid.uuid4().hex
        secret = uuid.uuid4().hex
        prefix = "private-namespace-" + uuid.uuid4().hex + ":"
        one = prefix + "group:" + uuid.uuid4().hex
        two = prefix + "group:" + uuid.uuid4().hex
        payload = "private-value-" + uuid.uuid4().hex
        assert redis(
            "ACL", "SETUSER", username, "on", ">" + secret, "~*",
            "+cluster|slots", "+scan", "+memory|usage", "+info", "+slowlog|get",
            "+select",
        ) == "OK"
        assert redis("SET", one, payload) == "OK"
        assert redis("SET", two, payload) == "OK"
        assert redis("SET", "outside:" + uuid.uuid4().hex, payload) == "OK"

        env = {
            **os.environ, "REPORT_SMOKE_PASSWORD": secret,
            "TERM": "xterm-256color", "PATH": "/usr/bin:/bin",
        }
        connection = ["--url", f"redis://{endpoint}", "--user", username, "--prefix", prefix]
        forbidden = (endpoint, username, secret, prefix, one, two, payload, "NOPERM")

        def snapshot(expected_code, *options):
            result = subprocess.run(
                [binary, *connection, "--report", "--password-env", "REPORT_SMOKE_PASSWORD", *options],
                stdin=subprocess.DEVNULL, capture_output=True, text=True, env=env,
            )
            assert result.returncode == expected_code, result.stderr
            assert result.stderr == ""
            assert not any(value in result.stdout for value in forbidden), result.stdout
            value = json.loads(result.stdout)
            assert value["schema"] == "redis-tui-incident" and value["schema_version"] == 1
            assert value["has_gaps"] is (expected_code == 2)
            return value

        value = snapshot(0)
        scope = value["sampling"]["scope"][0]
        assert (scope["matched"], scope["measured"]) == (2, 2)
        assert value["sampling"]["prefix_filtered"]
        assert len(value["sampling"]["ranking"]) == 2
        assert value["health"][0]["status"] == "read"
        assert value["health"][0]["node"] == scope["node"]
        assert "run_id" not in json.dumps(value)
        assert "health_history" not in value

        limited = snapshot(0, "--samples-per-node", "1")["sampling"]
        assert limited["per_node_match_limit"] == 1
        assert limited["scope"][0]["matched"] == 1
        assert limited["scope"][0]["status"] == "sample_limit"
        assert not limited["all_selected_cursors_exhausted"]

        assert redis("ACL", "SETUSER", username, "-info") == "OK"
        value = snapshot(2)
        assert value["health"][0]["status"] == "permission_denied"
        assert value["sampling"]["scope"][0]["measured"] == 2
        assert redis("ACL", "SETUSER", username, "+info", "-memory|usage") == "OK"
        value = snapshot(2)
        scope = value["sampling"]["scope"][0]
        assert (scope["matched"], scope["measured"], scope["measurement_errors"]) == (2, 0, 2)
        assert value["health"][0]["status"] == "read"
        assert redis("ACL", "SETUSER", username, "+memory|usage") == "OK"
        failed = subprocess.run(
            [binary, *connection, "--report", "--password-env", "REPORT_SMOKE_PASSWORD"],
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
            env={key: value for key, value in env.items() if key != "REPORT_SMOKE_PASSWORD"},
        )
        assert failed.returncode == 1 and failed.stdout == ""
        print("PASS headless JSON preserves sampling scope and redaction, with full, partial, and fatal exit codes", flush=True)

        with tempfile.TemporaryDirectory(prefix="redis-tui-report-smoke-") as directory:
            report = Path(directory) / "Incident handoff.json"
            with spawn(binary, [*connection, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "按Enter开始采样")
                child.send("e")
                read_screen(child, "请先采样或读取节点状态")
                child.send("\r")
                read_screen(child, "大Key排行", "内存")
                child.send("a")
                read_screen(child, "基线2个Key", "基线已固定")
                assert redis("SET", one, payload * 200) == "OK"
                child.send("r")
                read_screen(child, "大Key增长对比", "可比2/2")
                child.send("h")
                read_screen(child, "节点运行状态", "已读取1/1")

                def collection_calls():
                    counters = redis("INFO", "commandstats")
                    counts = dict(re.findall(r"^cmdstat_(scan|memory\|usage):calls=(\d+)", counters, re.M))
                    return counts

                original_calls = collection_calls()
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(report) + "\r")
                read_screen(child, "已保存脱敏报告")
                assert original_calls == collection_calls()
                original = report.read_bytes()
                assert stat.S_IMODE(report.stat().st_mode) == 0o600
                assert not any(value.encode() in original for value in forbidden)
                value = json.loads(original)
                assert value["health"][0]["status"] == "read"
                assert len(value["sampling"]["namespaces"]) == 1
                assert {entry["key"] for entry in value["sampling"]["ranking"]} == {
                    entry["key"] for entry in value["comparison"]["keys"]
                }
                assert any(row["difference_bytes"] > 0 for row in value["comparison"]["keys"])
                assert value["comparison"]["recheck_age_ms"] >= 0
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(report) + "\r")
                read_screen(child, "换一个新文件名")
                assert report.read_bytes() == original

                assert redis("HSET", two + "-log", "field", payload) == "1"
                child.send("\r")
                read_screen(child, "慢日志", "HSET")
                log_report = Path(directory) / "Slow log handoff.json"
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(log_report) + "\r")
                read_screen(child, "已保存脱敏报告")
                raw = log_report.read_bytes()
                assert not any(value.encode() in raw for value in forbidden)
                value = json.loads(raw)
                assert value["slowlog"]["node"] == value["health"][0]["node"]
                assert any(row["command"] == "HSET" for row in value["slowlog"]["entries"])
                stop(child)
            with spawn(binary, [*connection, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "按 Enter 开始采样")
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1")
                assert redis("ACL", "SETUSER", username, "-info") == "OK"
                child.send("r")
                read_screen(child, "已读取 0/1", "权限不足")
                assert redis("ACL", "SETUSER", username, "+info") == "OK"
                child.send("r")
                read_screen(child, "节点运行状态", "已读取 1/1")
                assert redis("GET", one)
                assert not redis("GET", one + "-missing")
                assert not redis("GET", one + "-missing")
                child.send("L")
                read_screen(child, "节点运行状态", "自动刷新 5 秒")
                child.send("T")
                read_screen(child, "监控时间线", "4/120 轮", "失败 1")
                child.send("F")
                read_screen(child, "仅异常 1/4 轮", "失败 1")
                child.send("\r")
                read_screen(child, "第 2 轮", "权限不足", endpoint, "自动刷新")
                baseline = info_calls()
                observed = baseline
                for checks in range(1, 41):
                    read_screen(child, "第 2 轮", "权限不足", "自动刷新")
                    observed = info_calls()
                    if observed > baseline + checks:
                        break
                else:
                    raise AssertionError(("Automatic INFO did not run while viewing round 2", baseline, observed))
                read_screen(child, "第 2 轮", "权限不足", endpoint)
                child.send("\x1b")
                read_screen(child, "监控时间线", "仅异常")
                child.send("F")
                deadline = time.monotonic() + 12
                while time.monotonic() < deadline:
                    view = read_screen(child, "监控时间线")
                    count = re.search(r"(\d+)/120", view)
                    if count and int(count[1]) >= 5:
                        break
                else:
                    raise AssertionError("Automatic round was not added to the timeline")
                child.send("Le")
                read_screen(child, "保存脱敏排障报告")
                timeline = Path(directory) / "Timeline handoff.json"
                child.send("\x15" + str(timeline) + "\r")
                read_screen(child, "已保存脱敏报告")
                raw = timeline.read_text()
                assert not any(value in raw for value in forbidden) and "run_id" not in raw
                report = json.loads(raw)
                history = report["health_history"]
                assert history["round_limit"] == 120 and history["per_round_node_limit"] == 64
                assert history["discarded_rounds"] == 0
                rounds = history["rounds"]
                assert len(rounds) >= 5 and not report["has_gaps"]
                assert [r["sequence"] for r in rounds] == list(range(1, len(rounds) + 1))
                assert [r["source"] for r in rounds[:3]] == ["manual"] * 3
                assert all(r["source"] == "automatic" for r in rounds[3:])
                assert [r["nodes"][0]["status"] for r in rounds[:3]] == ["read", "permission_denied", "read"]
                assert rounds[1]["nodes"][0]["metrics"] is None
                assert rounds[2]["nodes"][0]["metrics"]["interval_ms"] is None
                assert abs(rounds[3]["nodes"][0]["metrics"]["interval_hit_rate_pct"] - 100 / 3) < 1e-8
                assert all(r["nodes"][0]["node"] == report["health"][0]["node"] for r in rounds)
                child.send("d")
                read_screen(child, "切换 DB")
                child.send("\x151\r")
                read_screen(child, "已切换到 DB 1")
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1")
                child.send("T")
                read_screen(child, "监控时间线", "1/120 轮")
                stop(child)

            def replay(path):
                with spawn(binary, ["--replay-report", str(path)], env) as child:
                    view = read_screen(child, "离线回放", "单机", "DB 0", "监控时间线", "距首轮")
                    assert endpoint not in view
                    child.send("F")
                    read_screen(child, f"仅异常 1/{len(rounds)} 轮", "失败 1")
                    child.send("\r")
                    read_screen(child, "第 2 轮", "权限不足", "node-001")
                    child.send("choLredp")
                    view = read_screen(child, "离线回放", "第 2 轮", "权限不足")
                    assert endpoint not in view and "保存脱敏排障报告" not in view
                    child.send("\x1b")
                    read_screen(child, "监控时间线", "仅异常")
                    stop(child, "\x1b")

            before = info_calls()
            replay(timeline)
            legacy = Path(directory) / "1.26 Timeline.json"
            for row in rounds:
                del row["replication_failures"]
                del row["persistence_failures"]
            legacy.write_text(json.dumps(report), encoding="utf-8")
            replay(legacy)
            assert info_calls() == before + 1
            malformed = Path(directory) / "Malformed timeline.json"
            rounds[0]["nodes"][0]["node"] = "private-node-should-not-echo"
            malformed.write_text(json.dumps(report), encoding="utf-8")
            result = subprocess.run([binary, "--replay-report", malformed], env=env, text=True, capture_output=True, timeout=10)
            assert result.returncode == 1 and "第 1 轮节点无效" in result.stderr and not result.stdout
            assert "private-node-should-not-echo" not in result.stderr
            conflict = subprocess.run([binary, "--replay-report", timeline, "--url", f"redis://{endpoint}"],
                                      env=env, text=True, capture_output=True, timeout=10)
            assert conflict.returncode == 2 and not conflict.stdout

            f3 = "\x1bOR"
            profile_dir = Path(directory) / "profiles"
            launch_env = {**env, "REDIS_TUI_CONFIG_DIR": str(profile_dir)}
            with spawn(binary, ["--connection-form", "--url", f"redis://{endpoint}"], launch_env) as child:
                read_screen(child, "连接 Redis", endpoint, "F3 打开报告")
                child.send(f3 + str(timeline.with_name("Missing.json")) + "\r")
                read_screen(child, "无法访问回放报告", endpoint)
                child.send(f3)
                read_screen(child, "粘贴 JSON 文件路径")
                child.send(f'\x1b[200~"{timeline}"\x1b[201~\r')
                read_screen(child, "离线回放", "DB 0", "监控时间线")
                child.send("F\r")
                read_screen(child, "第 2 轮", "权限不足", "F3 换报告")
                child.send(f3 + str(malformed) + "\r")
                view = read_screen(child, "第 1 轮节点无效", "第 2 轮", "离线回放")
                assert "private-node-should-not-echo" not in view
                child.send("\x1b")
                read_screen(child, "仅异常", "离线回放")
                child.send("\x1b")
                read_screen(child, "连接 Redis", endpoint)
                stop(child, "\x1b")

            report["connection"]["db"] = 1
            malformed_node = rounds[0]["nodes"][0]
            malformed_node["node"] = report["health"][0]["node"]
            legacy.write_text(json.dumps(report), encoding="utf-8")
            profile_dir.mkdir(exist_ok=True)
            profile_name = "Report test"
            (profile_dir / f"p-{profile_name.encode().hex()}.connection").write_text(
                f"redis-tui-connection-v1\n{profile_name}\n127.0.0.1\n{port}\n\n0\n\n\n",
                encoding="utf-8",
            )
            with spawn(binary, ["--connection-form"], launch_env) as child:
                read_screen(child, "命名连接", profile_name, "F3 打开报告")
                child.send("/Report\r")
                read_screen(child, "查找 Report", profile_name)
                child.send(f3 + str(timeline) + "\r")
                read_screen(child, "离线回放", "DB 0")
                child.send("F\r")
                read_screen(child, "第 2 轮", "权限不足")
                child.send(f3 + str(legacy) + "\r")
                view = read_screen(child, "离线回放", "DB 1", f"{len(rounds)}/120 轮")
                assert "仅异常" not in view
                child.send("\x1b")
                read_screen(child, "命名连接", "查找 Report", profile_name)
                stop(child)

            evidence = Path(directory) / "值班报告"
            evidence.mkdir()
            assert redis("REPLICAOF", "127.0.0.1", "1") == "OK"
            assert "master_link_status:down" in redis("INFO", "replication")
            with spawn(binary, [*connection, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "大 Key 排行")
                child.send("h")
                read_screen(child, "节点运行状态", "复制断开", "F8 留证")
                child.send("T")
                read_screen(child, "监控时间线", "1/120 轮", "复制断开")
                assert not list(evidence.iterdir())
                child.send("\x1b[19~")
                read_screen(child, "启用自动留证")
                child.send(str(evidence / "missing") + "\r")
                read_screen(child, "启用自动留证", "无法访问留证目录")
                child.send(f'\x15"{evidence}"\r')
                read_screen(child, "自动留证", "已保存 0 份", "2/120 轮")
                assert not list(evidence.glob("*.json"))
                read_screen(child, "已自动保存脱敏报告", "已保存 1 份")

                [captured] = evidence.glob("redis-tui-auto-*.json")
                assert stat.S_IMODE(captured.stat().st_mode) == 0o600
                raw = captured.read_text()
                assert not any(value in raw for value in (*forbidden, str(evidence), "127.0.0.1:1"))
                data = json.loads(raw)
                recent = data["health_history"]["rounds"][-2:]
                assert [row["source"] for row in recent] == ["automatic", "automatic"]
                assert [row["replication_failures"] for row in recent] == [1, 1]
                assert data["automatic_capture"] == {
                    "sequence": recent[-1]["sequence"], "triggers": {"replication": 1},
                }
                read_screen(child, "4/120 轮", "已保存 1 份")
                assert list(evidence.glob("*.json")) == [captured]
                child.send("\x1b[19~")
                read_screen(child, "自动留证已关闭")
                stop(child)

            with spawn(binary, ["--connection-form", "--url", "redis://127.0.0.1:1"], launch_env) as child:
                read_screen(child, "连接 Redis", "F3 打开报告")
                child.send(f3 + str(captured) + "\r")
                read_screen(child, "离线回放", "自动留证", "复制断开", "第 3 轮")
                child.send("F")
                read_screen(child, "仅异常 3/3 轮")
                stop(child)
        print("PASS TUI export reuses observations, redacts slow logs, and preserves file permissions and contents", flush=True)
        print("PASS pinned history keeps failed and recovered observations while refreshing, redacts exports, and resets on DB change", flush=True)
        print("PASS replay filters exported and older timelines offline and rejects malformed or connected input", flush=True)
        print("PASS F3 opens and switches reports while preserving the connection form and named connections", flush=True)
        print("PASS F8 captures after two automatic replication failures, suppresses repeats and opens the saved timeline offline", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 incident_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
