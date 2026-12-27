#!/usr/bin/env python3
"""Compare two real Redis snapshots, including aliases that change with rank."""

import copy
import json
import os
import re
import secrets
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    name = "redis-tui-diff-" + uuid.uuid4().hex[:8]
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def invoke(expected, *args, diagnostic=False):
        result = subprocess.run(
            [binary, *args], stdin=subprocess.DEVNULL, capture_output=True,
            encoding="utf-8", timeout=20,
        )
        assert result.returncode == expected, (args, result.returncode, result.stderr)
        if not diagnostic and expected in (0, 2):
            assert result.stderr == "", result.stderr
        return result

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

        port = run("docker", "port", name, "6379/tcp").rsplit(":", 1)[-1]
        endpoint = f"127.0.0.1:{port}"
        prefix = "private-prefix-" + uuid.uuid4().hex + ":"
        first, second = prefix + "grow", prefix + "steady"
        series = "private-deployment-" + uuid.uuid4().hex
        marker = "private-payload-" + uuid.uuid4().hex
        raw_process = re.search(r"run_id:(\w+)", redis("INFO", "server"))[1]
        forbidden = (endpoint, prefix, first, second, series, marker, raw_process, "run_id")
        redis("SET", first, marker)
        redis("SET", second, marker * 5)

        with tempfile.TemporaryDirectory(prefix="redis-tui-diff-") as work:
            directory = Path(work)
            env = {
                **os.environ, "TERM": "xterm-256color",
                "REDIS_TUI_CONFIG_DIR": str(directory / "isolated-profiles"),
            }
            key = directory / "link.key"
            key.write_bytes(secrets.token_bytes(32))
            other_key = directory / "other.key"
            other_key.write_bytes(secrets.token_bytes(32))
            link = ["--report-link-key", key, "--report-series", series]

            def snapshot(name, *options, key_prefix=prefix, url=f"redis://{endpoint}"):
                result = invoke(0, "--report", "--url", url, "--prefix", key_prefix, *options)
                assert not any(value in result.stdout for value in forbidden), result.stdout
                path = directory / (name + ".json")
                path.write_text(result.stdout, encoding="utf-8")
                return path, json.loads(result.stdout)

            def compare(expected, before, after):
                result = invoke(expected, "--compare-reports", before, after, "--diff-json")
                assert not any(value in result.stdout for value in forbidden), result.stdout
                diff = json.loads(result.stdout)
                assert diff["schema"] == "redis-tui-incident-diff" and diff["schema_version"] == 1
                assert diff["incomplete"] is (expected == 2)
                return diff

            older, before = snapshot("Before rollout", *link)
            redis("SET", first, marker * 80)
            redis("-n", "5", "SET", prefix + "other-db", marker, "EX", "3600")
            newer, after = snapshot("after", *link)
            assert before["linking"] == after["linking"]
            before_rows = before["sampling"]["ranking"]
            after_rows = after["sampling"]["ranking"]
            assert before_rows[0]["key_link"] == after_rows[1]["key_link"]
            assert before_rows[0]["key"] != after_rows[1]["key"]
            diff = compare(0, older, newer)
            assert not any(
                token in json.dumps(diff) for token in (
                    before["linking"]["scope"], before_rows[0]["key_link"],
                    before["health"][0]["node_link"], before["health"][0]["process_link"],
                )
            )
            assert diff["linked_scope"] and diff["sampling_alignment"] == "aligned"
            assert diff["snapshots"]["before"]["sampling"]["measured"] == 2
            assert diff["nodes"][0]["process"] == "same" and diff["nodes"][0]["evicted_keys_delta"] == 0
            assert diff["nodes"][0]["database_changes"] == [{
                "db": 5,
                "keys": {"before": 0, "after": 1, "difference": 1},
                "expiring_keys": {"before": 0, "after": 1, "difference": 1},
            }]
            growth, steady = diff["ranked_keys"]
            assert growth["key"] == {"before": "key-002", "after": "key-001"}
            assert growth["estimated_bytes"]["difference"] > 1000
            assert steady["estimated_bytes"]["difference"] == 0
            human = invoke(0, "--compare-reports", older, newer).stdout
            assert "事故报告对比" in human and "key-002" in human and "+0" in human
            assert "DB 5" in human and "Key 0 → 1 (+1)" in human

            for case_name, options, arguments in (
                ("unlinked", [], {}),
                ("other-deployment", ["--report-link-key", key, "--report-series", series + "-other"], {}),
                ("other-key", ["--report-link-key", other_key, "--report-series", series], {}),
                ("other-db", link, {"url": f"redis://{endpoint}/1"}),
            ):
                unrelated, data = snapshot(case_name, *options, **arguments)
                if not options:
                    assert "linking" not in data and "node_link" not in data["health"][0]
                    assert "key_link" not in data["sampling"]["ranking"][0]
                    assert compare(2, unrelated, unrelated)["snapshots"]["before"]["health_readings"] == 1
                diff = compare(2, older, unrelated)
                assert not diff["linked_scope"] and not diff["nodes"] and not diff["ranked_keys"]

            other_prefix, _ = snapshot("other-prefix", *link, key_prefix=prefix + "grow")
            diff = compare(2, older, other_prefix)
            assert diff["linked_scope"] and diff["nodes"] and not diff["ranked_keys"]
            assert diff["sampling_alignment"] == "different_prefix"

            def modified(name, transform):
                document = copy.deepcopy(after)
                transform(document)
                path = directory / (name + ".json")
                path.write_text(json.dumps(document), encoding="utf-8")
                return path

            legacy = modified("legacy", lambda report: report["health"][0]["metrics"].pop("keyspace"))
            assert compare(0, older, legacy)["nodes"][0]["database_changes"] is None
            partial_keyspace = modified("partial-keyspace", lambda report: report["health"][0]["metrics"]["keyspace"].update(complete=False))
            assert compare(0, older, partial_keyspace)["nodes"][0]["database_changes"] is None

            def counters(document):
                metrics = document["health"][0]["metrics"]
                metrics["evicted_keys"] += 5
                metrics["rejected_connections"] += 3

            diff = compare(0, older, modified("counters", counters))
            assert diff["nodes"][0]["evicted_keys_delta"] == 5
            assert diff["nodes"][0]["rejected_connections_delta"] == 3

            def reset_counter(document):
                document["health"][0]["metrics"]["evicted_keys"] = 0

            incremented = modified("before-counter-reset", counters)
            reset = modified("after-counter-reset", reset_counter)
            diff = compare(0, incremented, reset)
            assert diff["nodes"][0]["evicted_keys_delta"] is None

            restarted = modified("restarted", lambda report: report["health"][0].update(process_link="f" * 64))
            diff = compare(0, older, restarted)
            assert diff["nodes"][0]["process"] == "changed"
            assert diff["nodes"][0]["evicted_keys_delta"] is None
            assert diff["nodes"][0]["used_memory_bytes"]["difference"] is not None

            # A node removed from a cluster can change the remaining nodes' local aliases.
            shifted = modified("shifted", lambda report: report["health"][0].update(node="node-002"))
            assert compare(0, older, shifted)["nodes"][0]["node"] == {
                "before": "node-001", "after": "node-002",
            }

            def duplicate(document):
                document["sampling"]["ranking"].append(copy.deepcopy(document["sampling"]["ranking"][0]))

            diff = compare(0, older, modified("duplicate", duplicate))
            assert len(diff["ranked_keys"]) == 1
            assert diff["ranked_keys"][0]["estimated_bytes"]["difference"] == 0

            gaps = modified("partial", lambda report: report.update(has_gaps=True))
            assert compare(2, older, gaps)["snapshots"]["after"]["has_gaps"]
            method = modified("different-method", lambda report: report["sampling"].update(redis_memory_usage_samples=99))
            assert compare(2, older, method)["sampling_alignment"] == "different_measurement"
            invalid = modified("unsupported", lambda report: report.update(schema_version=999))
            assert invoke(1, "--compare-reports", older, invalid).stdout == ""
            assert invoke(1, "--compare-reports", newer, older).stdout == ""
            conflict = invoke(2, "--compare-reports", older, newer, "--url", "redis://localhost:1", diagnostic=True)
            assert conflict.stdout == "" and "--url" in conflict.stderr
            large = directory / "oversized.json"
            with large.open("wb") as stream:
                stream.truncate(16 * 1024 * 1024 + 1)
            assert invoke(1, "--compare-reports", older, large).stdout == ""
            key.write_bytes(b"short")
            assert "32 字节" in invoke(1, "--report", "--url", "redis://localhost:1", *link).stderr

            local_key = directory / "Comparison key.bin"
            tui_before = directory / "TUI before.json"
            tui_after = directory / "TUI after.json"
            existing = newer.read_bytes()
            with spawn(binary, ["--url", f"redis://{endpoint}", "--prefix", prefix], env) as child:
                read_screen(child, "大 Key 排行", "E 关联导出")
                child.send("E")
                read_screen(child, "请先采样或读取节点状态")
                child.send("\r")
                read_screen(child, "大 Key 排行", first)
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1")
                child.send("E")
                read_screen(child, "导出关联报告", "报告系列", "F2 按路径创建密钥")
                child.send(f'{series}\t"{local_key}"\x1bOQ')
                read_screen(child, "已创建关联密钥")
                generated = local_key.read_bytes()
                assert len(generated) == 32
                assert stat.S_IMODE(local_key.stat().st_mode) == 0o600
                child.send("\x1bOQ")
                read_screen(child, "关联密钥文件已存在")
                assert local_key.read_bytes() == generated
                child.send(f"\t\x15{newer}\r")
                read_screen(child, "导出关联报告", "无法保存报告")
                assert newer.read_bytes() == existing
                child.send(f'\x15"{tui_before}"\r')
                read_screen(child, "已保存关联报告", "节点运行状态")

                redis("SET", first, marker * 700)
                redis("SET", prefix + "v2", marker)
                redis("-n", "4", "SET", prefix + "test-expiration", marker, "EX", "3600")
                child.send("t\r")
                read_screen(child, "大 Key 排行", prefix + "v2")
                child.send("h")
                read_screen(child, "节点运行状态", "已读取 1/1")
                child.send("r")
                read_screen(child, "节点运行状态", "最近")
                child.send("T")
                read_screen(child, "监控时间线", "2/120 轮")
                child.send("E")
                read_screen(child, "导出关联报告", series, local_key.name)
                child.send(f"\x15{tui_after}\r")
                read_screen(child, "已保存关联报告", "监控时间线")
                stop(child)

            for path in (tui_before, tui_after):
                raw = path.read_text(encoding="utf-8")
                assert not any(value in raw for value in (*forbidden, str(local_key), "Comparison key"))
                assert "health_history" in json.loads(raw)
            diff = compare(0, tui_before, tui_after)
            assert diff["sampling_alignment"] == "aligned"
            databases = {row["db"]: row for row in diff["nodes"][0]["database_changes"]}
            assert databases[0]["keys"]["difference"] == 1
            assert databases[4]["expiring_keys"] == {"before": 0, "after": 1, "difference": 1}
            assert diff["ranked_keys"][0]["estimated_bytes"]["difference"] > 1000
            cross_method, _ = snapshot("linked-by-cli", "--report-link-key", local_key, "--report-series", series)
            assert compare(0, tui_after, cross_method)["sampling_alignment"] == "aligned"

            run("docker", "stop", name)
            f6 = "\x1b[17~"
            with spawn(binary, ["--connection-form", "--url", "redis://127.0.0.1:1"], env) as child:
                read_screen(child, "连接 Redis", "F6 对比报告")
                child.send(f6 + str(directory / "missing.json") + "\r")
                read_screen(child, "对比 1/2", "无法访问处理前报告")
                child.send(f'\x15\x1b[200~"{older}"\x1b[201~\r')
                read_screen(child, "对比 2/2")
                child.send(str(large) + "\r")
                read_screen(child, "对比 2/2", "处理后报告超过 16 MiB")
                child.send("\x15" + str(newer) + "\r")
                view = read_screen(child, "离线报告对比", "报告范围匹配", "Key 0 → 1 (+1)")
                assert not any(value in view for value in forbidden)
                child.send("/DB 5\r")
                read_screen(child, "匹配 1/1", "Key 0 → 1 (+1)")
                child.send("\x1b[F")
                read_screen(child, "两次 Top N 中匹配 2 个 Key", "key-002")
                child.send(f6 + str(newer) + "\r")
                read_screen(child, "对比 2/2")
                child.send(str(older) + "\r")
                read_screen(child, "报告时间顺序有误", "对比 2/2")
                child.send("\x1b")
                read_screen(child, "匹配 1/1", "两次 Top N 中匹配 2 个 Key")
                child.send(f6 + str(older) + "\r")
                read_screen(child, "对比 2/2")
                child.send(str(directory / "unlinked.json") + "\r")
                view = read_screen(child, "存在对比限制", "共同的关联范围", "处理前", "处理后")
                assert "匹配节点" not in view and not any(value in view for value in forbidden)
                child.send("\x1b")
                read_screen(child, "连接 Redis", "F6 对比报告", "redis://127.0.0.1:1")
                stop(child, "\x1b")

            profiles = Path(env["REDIS_TUI_CONFIG_DIR"])
            profiles.mkdir(exist_ok=True)
            profile_name = "Staging Redis"
            (profiles / f"p-{profile_name.encode().hex()}.connection").write_text(
                f"redis-tui-connection-v1\n{profile_name}\n127.0.0.1\n{port}\n\n0\n\n\n",
                encoding="utf-8",
            )
            with spawn(binary, ["--connection-form"], env, dimensions=(25, 64)) as child:
                read_screen(child, "命名连接", profile_name, "F6 对比报告")
                child.send("/staging\r")
                read_screen(child, "查找 staging", profile_name)
                child.send(f6 + str(older) + "\r")
                read_screen(child, "对比 2/2")
                child.send(str(newer) + "\r")
                read_screen(child, "离线报告对比", "报告范围匹配")
                child.send("\x1b")
                read_screen(child, "命名连接", "查找 staging", profile_name)
                stop(child)
    finally:
        subprocess.run(["docker", "rm", "-f", name], check=False, capture_output=True)
    print("PASS offline incident comparison links ranked keys across reorderings, protects identifiers, and handles report gaps")
    print("PASS linked TUI export creates and reuses a private key, preserves existing files, and compares with CLI captures")
    print("PASS F6 compares real snapshots after Redis stops, preserves the active result on cancel, and returns to the original form")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
