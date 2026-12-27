#!/usr/bin/env python3
"""Check exact Key audits, redaction, binary input and partial ACL readings."""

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
    token = uuid.uuid4().hex
    name = "redis-tui-key-audit-" + token[:8]
    peer_name = name + "-peer"
    run(
        "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
    )

    def redis(*args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", *args)

    def command_calls(command):
        field = re.search(rf"^cmdstat_{re.escape(command)}:calls=(\d+)", redis("INFO", "commandstats"), re.M)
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
            raise AssertionError("Redis did not start")

        host = run("docker", "port", name, "6379/tcp")
        user = "private-user-" + token
        password = uuid.uuid4().hex
        text_key, hash_key, absent = ("private-list-" + token + ":" + kind for kind in ("text", "hash", "absent"))
        fabricated_value = "private-value-" + uuid.uuid4().hex
        binary_key = b"private-binary-" + token.encode("ascii") + b"\x00\xff\n"
        assert redis("-n", "5", "SET", text_key, fabricated_value) == "OK"
        assert redis("-n", "5", "HSET", hash_key, "secret-field", fabricated_value) == "1"
        assert redis("-n", "5", "EXPIRE", hash_key, "3600") == "1"
        assert redis("-n", "5", "SET", "", fabricated_value) == "OK"
        values = [b"SET", binary_key, fabricated_value.encode()]
        request = b"*3\r\n" + b"".join(f"${len(value)}\r\n".encode() + value + b"\r\n" for value in values)
        seeded = subprocess.run(
            ["docker", "exec", "-i", name, "redis-cli", "-n", "5", "--pipe"],
            input=request, check=True, capture_output=True, timeout=15,
        )
        assert b"errors: 0, replies: 1" in seeded.stdout
        assert redis(
            "ACL", "SETUSER", user, "on", ">" + password, "~*",
            "+cluster|slots", "+info", "+select", "+type", "+ttl", "+memory|usage",
        ) == "OK"
        env = {**os.environ, "KEY_AUDIT_PASSWORD": password}
        connection = ["--url", f"redis://{host}/5", "--user", user, "--password-env", "KEY_AUDIT_PASSWORD"]
        forbidden = (host, user, password, text_key, hash_key, absent, fabricated_value, binary_key.hex(), "secret-field", "NOPERM")

        with tempfile.TemporaryDirectory(prefix="redis-tui-key-audit-") as directory:
            path = Path(directory) / "顾客告警 Key.json"
            path.write_text(json.dumps([text_key, hash_key, {"hex": binary_key.hex()}, absent, ""]), encoding="utf-8")

            def audit(status, *args):
                result = subprocess.run(
                    [binary, *connection, "--inspect-keys", path, *args], env=env,
                    stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=25,
                )
                assert result.returncode == status, result.stderr
                assert not any(fragment in result.stdout for fragment in forbidden), result.stdout
                return result

            value = json.loads(audit(0).stdout)
            assert value["schema"] == "redis-tui-key-audit" and value["schema_version"] == 1
            assert not value["has_gaps"] and value["counts"] == {"missing": 1, "read": 4}
            assert value["connection"] == {"mode": "standalone", "db": 5}
            rows = value["keys"]
            assert [item["key"] for item in rows] == [f"key-{idx:03}" for idx in range(1, 6)]
            assert [item["type"] for item in rows] == ["string", "hash", "string", None, "string"]
            assert rows[0]["ttl_seconds"] == {"status": "read", "value": -1}
            assert 3500 < rows[1]["ttl_seconds"]["value"] <= 3600
            assert rows[2]["estimated_bytes"]["value"] > 0
            assert rows[3]["status"] == "missing" and rows[3]["ttl_seconds"] is None
            assert {item["node"] for item in rows if item["type"]} == {"node-001"}
            assert command_calls("type") == command_calls("ttl") == command_calls("memory|usage") == 5
            assert command_calls("scan") == command_calls("get") == command_calls("getrange") == 0

            run("docker", "run", "-d", "--rm", "--name", peer_name, "-p", "127.0.0.1::6379",
                "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no")

            def peer_redis(*args):
                return run("docker", "exec", peer_name, "redis-cli", "--raw", "-e", *args)

            for _ in range(25):
                try:
                    if peer_redis("PING") == "PONG":
                        break
                except subprocess.CalledProcessError:
                    pass
                time.sleep(0.2)
            else:
                raise AssertionError("Peer Redis did not start")
            peer_host = run("docker", "port", peer_name, "6379/tcp")
            peer_password = uuid.uuid4().hex
            peer_user = "peer-" + token
            assert peer_redis("HSET", text_key, "peer-field", fabricated_value) == "1"
            assert peer_redis("HSET", hash_key, "peer-field", fabricated_value) == "1"
            assert peer_redis("ACL", "SETUSER", peer_user, "on", ">" + peer_password, "~*",
                              "+cluster|slots", "+info", "+type") == "OK"
            profiles = Path(directory) / "comparison-profiles"
            profiles.mkdir()
            peer_profile = "Private opposite environment"
            (profiles / f"p-{peer_profile.encode().hex()}.connection").write_text(
                f"redis-tui-connection-v1\n{peer_profile}\n127.0.0.1\n{peer_host.rsplit(':', 1)[1]}\n{peer_user}\n0\n\n\n",
                encoding="utf-8",
            )
            rules = [
                {"key": text_key, "expect": {"type": "hash"}},
                {"key": hash_key, "expect": {"ttl": {"min_seconds": 30}}},
                {"key": absent, "expect": {"exists": False}},
            ]
            path.write_text(json.dumps(rules), encoding="utf-8")
            output = path.with_name("跨环境验收结果.json")
            result_env = {**env, "TERM": "xterm-256color", "REDIS_TUI_CONFIG_DIR": str(profiles)}
            with spawn(binary, ["--url", f"redis://{host}/5", "--user", user, "--askpass"], result_env) as child:
                child.expect_exact("Redis 密码")
                child.send(password + "\r")
                read_screen(child, "大 Key 排行", "DB 5")
                child.send("\x1b[18~" + str(path) + "\r")
                read_screen(child, "Key 发布验收", "通过 2", "不符合 1")
                path.write_text("[]", encoding="utf-8")
                child.send("\x1b[20~")
                read_screen(child, "对照连接名称")
                child.send(peer_profile + "\r")
                read_screen(child, "对照 Redis", peer_profile, "Enter 验收两端")
                child.send("wrong-password\r")
                read_screen(child, "对照连接失败", "对照 Redis")
                child.send("\x15" + peer_password + "\r")
                view = read_screen(child, "跨环境 Key 验收", "DB 5", "对照 standalone", "DB 0",
                                   "规则结果不同 2", "全部 3/3")
                assert peer_password not in view and password not in view
                child.send("x\r")
                read_screen(child, "规则第 1 项", "预期", "当前", "对照", "hash", "string")
                child.send("e")
                read_screen(child, "保存脱敏 Key 验收报告")
                child.send("\x15" + str(output) + "\r")
                read_screen(child, "已保存脱敏 Key 验收报告")
                raw = output.read_text()
                assert not any(value in raw for value in (*forbidden, peer_host, peer_profile, peer_user, peer_password))
                pair = json.loads(raw)
                assert pair["schema"] == "redis-tui-key-audit-comparison"
                assert pair["rule_differences"] == ["key-001", "key-002"]
                assert pair["current"]["connection"]["db"] == 5 and pair["peer"]["connection"]["db"] == 0
                assert pair["peer"]["verification"]["counts"] == {"passed": 2, "indeterminate": 1}
                child.send("r")
                read_screen(child, "对照 Redis", "留空可连接无密码实例")
                child.send("\x1b")
                read_screen(child, "跨环境 Key 验收", "规则第 1 项")
                child.send("\x1b")
                read_screen(child, "结果不同", "2/3")
                child.send("\x1b")
                read_screen(child, "大 Key 排行", "DB 5")
                stop(child)

            def verify(entries, status, *options):
                path.write_text(json.dumps(entries), encoding="utf-8")
                result = subprocess.run(
                    [binary, *connection, "--verify-keys", path, *options], env=env,
                    stdin=subprocess.DEVNULL, capture_output=True, encoding="utf-8", timeout=25,
                )
                assert result.returncode == status, (result.stdout, result.stderr)
                assert not any(fragment in result.stdout for fragment in forbidden), result.stdout
                if "--report" not in options and status != 1:
                    assert result.stderr == ""
                    return json.loads(result.stdout)
                assert not result.stdout
                return result.stderr

            calls = tuple(command_calls(command) for command in ("type", "ttl", "memory|usage"))
            checks = [
                {"key": text_key, "expect": {"type": "string", "ttl": "persistent"}},
                {"key": hash_key, "expect": {"type": "hash", "ttl": {"min_seconds": 3000, "max_seconds": 3600}}},
                {"hex": binary_key.hex(), "expect": {"max_estimated_bytes": 4096}},
                {"key": absent, "expect": {"exists": False}},
                {"key": "", "expect": {"exists": True}},
            ]
            result = verify(checks, 0)
            assert result["verification"] == {"status": "passed", "counts": {"passed": 5}}
            assert result["keys"][0]["estimated_bytes"] == {"status": "not_requested"}
            assert result["keys"][2]["ttl_seconds"] == {"status": "not_requested"}
            assert result["keys"][3]["status"] == "missing"
            assert result["keys"][3]["verification"]["checks"] == {"exists": "passed"}
            assert result["keys"][4]["estimated_bytes"] == {"status": "not_requested"}
            after = tuple(command_calls(command) for command in ("type", "ttl", "memory|usage"))
            assert tuple(end - start for start, end in zip(calls, after)) == (5, 2, 1)
            inspected = json.loads(audit(0).stdout)
            assert inspected["verification"]["counts"] == {"passed": 5}
            assert inspected["keys"][0]["estimated_bytes"]["status"] == "read"

            result = verify([
                {"key": absent, "expect": {"type": "hash"}},
                {"key": text_key, "expect": {"ttl": {"min_seconds": 0}}},
                {"key": hash_key, "expect": {"ttl": "persistent", "max_estimated_bytes": 0}},
            ], 3)
            assert not result["has_gaps"] and result["verification"]["counts"] == {"failed": 3}
            assert result["keys"][0]["verification"]["checks"]["exists"] == "failed"
            assert result["keys"][1]["verification"]["checks"]["ttl"] == "failed"
            assert result["keys"][2]["verification"]["checks"]["max_estimated_bytes"] == "failed"

            start = command_calls("type")
            for entries in (
                [text_key],
                [{"key": text_key, "hex": "deadbeef", "expect": {"exists": True}}],
                [{"key": text_key, "expect": {}}],
                [{"key": text_key, "expect": {"exists": False, "type": "string"}}],
                [{"key": text_key, "expect": {"type": "private-unknown-type"}}],
                [{"key": text_key, "expect": {"ttl": {"min_seconds": 2, "max_seconds": 1}}}],
                [{"key": text_key, "expect": {"ttl": {}}}],
            ):
                error = verify(entries, 1)
                assert text_key not in error and "private-unknown-type" not in error
            assert command_calls("type") == start
            assert "--report" in verify(checks, 2, "--report")

            path.write_text(json.dumps([text_key, hash_key, {"hex": binary_key.hex()}, absent, ""]), encoding="utf-8")

            assert redis("ACL", "SETUSER", user, "-memory|usage", "-ttl") == "OK"
            value = json.loads(audit(2).stdout)
            assert value["has_gaps"] and value["counts"] == {"missing": 1, "partial": 4}
            assert value["keys"][0]["estimated_bytes"] == {"status": "permission_denied"}
            assert value["keys"][0]["ttl_seconds"] == {"status": "permission_denied"}
            assert value["keys"][3]["status"] == "missing"

            result = verify([
                {"key": text_key, "expect": {"type": "string"}},
                {"key": absent, "expect": {"exists": False}},
            ], 0)
            assert result["verification"]["status"] == "passed" and not result["has_gaps"]
            result = verify([{"key": hash_key, "expect": {"max_estimated_bytes": 4096}}], 2)
            assert result["verification"]["status"] == "indeterminate"
            assert result["keys"][0]["verification"]["checks"] == {"exists": "passed", "max_estimated_bytes": "indeterminate"}
            result = verify([{"key": hash_key, "expect": {"type": "string", "ttl": "persistent"}}], 3)
            assert result["has_gaps"] and result["verification"]["status"] == "failed"
            assert result["keys"][0]["verification"]["checks"] == {"exists": "passed", "type": "failed", "ttl": "indeterminate"}

            path.write_text(json.dumps([text_key, hash_key, {"hex": binary_key.hex()}, absent, ""]), encoding="utf-8")
            assert redis("ACL", "SETUSER", user, "-type") == "OK"
            value = json.loads(audit(2).stdout)
            assert value["counts"] == {"permission_denied": 5}
            assert all(row["type"] is None for row in value["keys"])

            assert "--report" in audit(2, "--report").stderr
            assert "--prefix" in audit(2, "--prefix", "this-is-an-exact-list").stderr
            assert command_calls("scan") == command_calls("get") == command_calls("getrange") == 0

            for payload in (["should-be-private", {"hex": "G2"}], [], ["k"] * 201, ["x" * 4097], {"invalid": text_key}):
                path.write_text(json.dumps(payload), encoding="utf-8")
                failed = subprocess.run(
                    [binary, "--url", "redis://127.0.0.1:1", "--inspect-keys", path],
                    capture_output=True, encoding="utf-8", timeout=5,
                )
                assert failed.returncode == 1 and not failed.stdout
                assert not any(fragment in failed.stderr for fragment in forbidden)
                assert "名单" in failed.stderr or "个 Key" in failed.stderr
            with path.open("wb") as file:
                file.truncate(1024 * 1024 + 1)
            failed = audit(1)
            assert failed.stdout == "" and "1 MiB" in failed.stderr

            assert redis("ACL", "SETUSER", user, "+type") == "OK"
            rules = [
                {"key": hash_key, "expect": {"ttl": "persistent"}},
                {"key": text_key, "expect": {"type": "hash"}},
                {"hex": binary_key.hex(), "expect": {"type": "string"}},
                {"key": absent, "expect": {"exists": False}},
            ]
            path.write_text(json.dumps(rules), encoding="utf-8")
            output = path.with_name("验收报告.json")
            result_env = {**env, "TERM": "xterm-256color"}
            with spawn(binary, ["--url", f"redis://{host}/5", "--user", user, "--askpass"], result_env) as child:
                child.expect_exact("Redis 密码")
                child.send(password + "\r")
                read_screen(child, "大 Key 排行", "F7 验收", "DB 5")
                child.send("\x1b[18~")
                read_screen(child, "导入 Key 验收规则")
                child.send(f'{path.with_name("missing.json")}\r')
                read_screen(child, "导入 Key 验收规则", "无法访问 Key 名单")
                child.send(f'\x15"{path}"\r')
                read_screen(child, "Key 发布验收", "通过 2", "不符合 1", "无法确认 1", "全部 4/4")
                child.send("f")
                read_screen(child, "不符合 1/4", text_key)
                child.send("\r")
                read_screen(child, "规则第 2 项", "预期", "实际", "hash", "string")

                child.send("e")
                read_screen(child, "保存脱敏 Key 验收报告")
                child.send(f'\x15"{path}"\r')
                read_screen(child, "无法保存报告")
                assert json.loads(path.read_text()) == rules
                child.send(f'\x15"{output}"\r')
                read_screen(child, "已保存脱敏 Key 验收报告")
                raw = output.read_text()
                assert not any(fragment in raw for fragment in (*forbidden, str(path)))
                batch = json.loads(raw)
                assert batch["connection"] == {"mode": "standalone", "db": 5}
                assert batch["verification"]["counts"] == {"passed": 2, "failed": 1, "indeterminate": 1}
                assert batch["keys"][1]["verification"]["checks"]["type"] == "failed"

                child.send("\x1b")
                read_screen(child, "不符合 1/4")
                child.send("f\r")
                read_screen(child, "规则第 1 项", "永久", "权限不足", "无法确认")
                child.send("\x1b")
                read_screen(child, "无法确认 1/4")

                assert redis("CLIENT", "PAUSE", "1800", "ALL") == "OK"
                child.send("r")
                read_screen(child, "正在只读检查 Key 规则")
                child.send("\x1b")
                read_screen(child, "操作已取消", "无法确认 1/4")

                assert redis("ACL", "SETUSER", user, "+ttl") == "OK"
                child.send("r")
                read_screen(child, "无法确认 0/4", "不符合 2", "该筛选下没有结果")
                child.send("f")
                read_screen(child, "通过 2/4", "private-binary-")
                child.send("\x1b")
                read_screen(child, "大 Key 排行", "DB 5")
                stop(child)
            assert command_calls("scan") == command_calls("get") == command_calls("getrange") == 0

        print("PASS Key audit and verification cover binary Keys, expectation exit codes, redaction, and least-privilege command selection")
        print("PASS F7 verifies the active DB, filters results, exports redacted JSON and preserves results on cancel")
        print("PASS F9 compares independent Redis endpoints, keeps the original rules and session, and redacts paired results")
    finally:
        subprocess.run(["docker", "rm", "-f", peer_name], check=False, capture_output=True, timeout=20)
        subprocess.run(["docker", "rm", "-f", name], check=True, capture_output=True, timeout=20)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
