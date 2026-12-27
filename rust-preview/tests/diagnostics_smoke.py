#!/usr/bin/env python3
"""Verify live diagnostics, ACL failures, and slow-log display on disposable Redis."""

import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def main(binary):
    name = "redis-tui-diagnostics-" + uuid.uuid4().hex[:8]
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    run(
        "docker", "run", "-d", "--name", name, "-p", f"127.0.0.1:{port}:6379",
        "redis:7.4-alpine", "redis-server", "--save", "", "--appendonly", "no",
        "--slowlog-log-slower-than", "0", "--maxmemory", "96mb", "--enable-debug-command", "local",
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

        secret = uuid.uuid4().hex
        assert redis(
            "ACL", "SETUSER", "tui-observer", "on", ">" + secret, "~*",
            "+cluster|slots", "+info", "+slowlog|get",
        ) == "OK"

        assert redis("SET", "hit:key", "present") == "OK"
        assert redis("CONFIG", "RESETSTAT") == "OK"
        assert redis("GET", "hit:key") == "present"
        for _ in range(3):
            assert redis("GET", "miss:key") == ""

        env = {**os.environ, "TERM": "xterm-256color", "PATH": "/usr/bin:/bin"}
        with spawn(binary, [
            "--url", f"redis://127.0.0.1:{port}", "--user", "tui-observer", "--askpass",
        ], env) as child:
            child.expect_exact("Redis 密码")
            child.send(secret + "\r")
            read_screen(child, "按Enter开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "已读取1/1", "96.0MiB", "累计", "命中25.0%")
            read_screen(child, "采于1秒前", "命中25.0%")

            for _ in range(3):
                assert redis("GET", "hit:key") == "present"
            assert redis("GET", "miss:key") == ""
            child.send("r")
            read_screen(child, "最近", "命中75.0%")
            print("PASS initial and interval hit rates match Redis counters", flush=True)

            key = "private-key-" + uuid.uuid4().hex
            value = "private-value-" + uuid.uuid4().hex
            assert redis("HSET", key, "field", value) == "1"
            child.send("\r")
            view = read_screen(child, "慢日志", "HSET", "耗时", "Unix秒")
            assert key not in view and value not in view
            assert key not in child.received and value not in child.received
            child.send("\x1b")
            read_screen(child, "节点运行状态", "已读取1/1")
            print("PASS slow log shows command and timing without key names or arguments", flush=True)

            child.send("i")
            read_screen(child, "命令统计", "按总耗时降序", "P99为累计值", "GET")
            for _ in range(3):
                assert redis("GET", "hit:key") == "present"
            assert redis("EXISTS", key) == "1"
            child.send("r")
            read_screen(child, "最近", "命令排行", "EXISTS")
            child.send("s")
            view = read_screen(child, "按调用次数降序", "GET", "EXISTS")
            assert view.index("GET") < view.index("EXISTS")
            child.send("s")
            read_screen(child, "按累计P99降序")
            child.send("v")
            read_screen(child, "累计·按累计P99降序")
            child.send("v")
            read_screen(child, "最近", "命令排行")

            with tempfile.TemporaryDirectory(prefix="redis-tui-command-report-") as directory:
                report = Path(directory) / "commands.json"
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(report) + "\r")
                read_screen(child, "已保存脱敏报告")
                raw = report.read_text()
                assert all(secret_value not in raw for secret_value in (key, value, secret, f"127.0.0.1:{port}"))
                document = json.loads(raw)
                commands = document["commands"]
                assert commands["node"] == document["health"][0]["node"]
                cumulative = {row["command"]: row for row in commands["cumulative"]}
                interval = {row["command"]: row for row in commands["interval"]["rows"]}
                assert cumulative["GET"]["calls"] == 11
                assert cumulative["GET"]["cumulative_p99_us"] is not None
                assert cumulative["HSET"]["calls"] == 1
                assert interval["GET"]["calls"] == 3 and interval["EXISTS"]["calls"] == 1
                assert "HSET" not in interval and commands["interval"]["elapsed_ms"] > 0

            assert redis("CONFIG", "RESETSTAT") == "OK"
            assert redis("CONFIG", "SET", "latency-tracking", "no") == "OK"
            assert redis("GET", "hit:key") == "present"
            child.send("r")
            read_screen(child, "区间不可比", "P99不可用", "GET")
            child.send("\x1b")
            read_screen(child, "节点运行状态", "已读取1/1")
            print("PASS command profiling tracks interval deltas, detects reset, and exports sanitized cumulative P99", flush=True)

            assert redis("ACL", "SETUSER", "tui-observer", "-slowlog|get") == "OK"
            child.send("\r")
            read_screen(child, "SLOWLOG GET读取失败", "权限不足", "已读取1/1")

            assert redis("ACL", "SETUSER", "tui-observer", "-info") == "OK"
            child.send("i")
            read_screen(child, "INFO commandstats读取失败", "权限不足")
            child.send("r")
            read_screen(child, "已读取0/1", "当前ACL用户无权执行INFO")

            assert redis("ACL", "SETUSER", "tui-observer", "+info") == "OK"
            assert redis("CLIENT", "PAUSE", "3800", "ALL") == "OK"
            child.send("r")
            read_screen(child, "已读取0/1", "节点请求超时")
            assert redis("PING") == "PONG"
            child.send("r")
            read_screen(child, "已读取1/1")

            child.send("v")
            read_screen(child, "LATENCY LATEST读取失败", "权限不足")
            assert redis("ACL", "SETUSER", "tui-observer", "+latency|latest") == "OK"
            child.send("v")
            read_screen(child, "延迟事件", "当前没有记录", "无法读取监控阈值")
            assert redis("ACL", "SETUSER", "tui-observer", "+config|get") == "OK"
            child.send("r")
            read_screen(child, "延迟事件", "未启用延迟监控", "阈值 0 ms")
            assert redis("CONFIG", "SET", "latency-monitor-threshold", "75") == "OK"
            child.send("r")
            read_screen(child, "延迟事件", "当前没有记录", "监控阈值 75 ms")

            assert redis("DEBUG", "SLEEP", "0.18") == "OK"
            time.sleep(1.05)
            assert redis("DEBUG", "SLEEP", "0.11") == "OK"
            child.send("r")
            read_screen(child, "事件列表", "command", "峰值 ms")
            child.send("\r")
            read_screen(child, "LATENCY HISTORY读取失败", "权限不足")
            assert redis("ACL", "SETUSER", "tui-observer", "+latency|history") == "OK"
            child.send("\r")
            read_screen(child, "延迟事件历史", "command", "2 个记录点", "相对峰值")

            with tempfile.TemporaryDirectory(prefix="redis-tui-latency-report-") as directory:
                report = Path(directory) / "latency.json"
                child.send("e")
                read_screen(child, "保存脱敏排障报告")
                child.send("\x15" + str(report) + "\r")
                read_screen(child, "已保存脱敏报告")
                raw = report.read_text()
                assert all(value not in raw for value in (key, value, secret, f"127.0.0.1:{port}"))
                document = json.loads(raw)
                latency = document["latency"]
                assert latency["node"] == document["health"][0]["node"]
                event = next(row for row in latency["events"] if row["event"] == "command")
                points = latency["history"]["points"]
                assert latency["history"]["event"] == "command" and len(points) == 2
                assert points[0]["unix_seconds"] > points[1]["unix_seconds"]
                assert points[0]["latency_ms"] >= 110 and points[1]["latency_ms"] >= 180
                assert event["latest"] == points[0] and event["peak_ms"] >= points[1]["latency_ms"]
            child.send("\x1b")
            read_screen(child, "事件列表", "command")
            child.send("\x1b")
            read_screen(child, "节点运行状态", "已读取1/1")
            stop(child)
        print("PASS INFO and SLOWLOG ACL denials are visible, and a stalled node recovers on refresh", flush=True)
        print("PASS latency events distinguish missing permissions and disabled monitoring, show history and export redacted evidence", flush=True)

        with spawn(binary, ["--url", f"redis://127.0.0.1:{port}"], env, (24, 48)) as child:
            read_screen(child, "按Enter开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "已读取1/1", f"127.0.0.1:{port}", "状态")
            child.send("i")
            read_screen(child, "命令统计", f"127.0.0.1:{port}", "P99不可用", "调用")
            stop(child)
        print("PASS compact terminal retains the node address and diagnostic status", flush=True)

        def info_calls():
            return int(re.search(r"^cmdstat_info:calls=(\d+)", redis("INFO", "commandstats"), re.M)[1])

        with spawn(binary, ["--url", f"redis://127.0.0.1:{port}"], env) as child:
            read_screen(child, "按 Enter 开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "已读取 1/1", "96.0 MiB")
            child.send("L")
            read_screen(child, "自动刷新 5 秒", "最近")
            assert redis("CONFIG", "SET", "maxmemory", "112mb") == "OK"
            read_screen(child, "自动刷新 5 秒", "112.0 MiB")
            for period in (10, 30, 5):
                child.send("I")
                read_screen(child, f"自动刷新 {period} 秒")

            assert redis("CLIENT", "PAUSE", "4600", "ALL") == "OK"
            child.send("LL")
            read_screen(child, "节点运行状态", "自动刷新中")
            start = time.monotonic()
            child.send("j")
            read_screen(child, "复制与持久化", "自动刷新中")
            assert time.monotonic() - start < 2.8, "navigation blocked by the background read"
            timeout_view = read_screen(child, "复制与持久化", "节点请求超时")
            assert "副本在线" not in timeout_view, timeout_view
            read_screen(child, "复制与持久化", "自动刷新 5 秒", "副本在线 0")
            child.send("\x1b")
            read_screen(child, "节点运行状态", "累计", "112.0 MiB")

            child.send("t")
            read_screen(child, "大 Key 排行", "按 Enter 开始采样")
            calls = info_calls()
            time.sleep(5.6)
            assert info_calls() == calls + 1, "monitor sent INFO after leaving diagnostics"
            stop(child)
        print("PASS automatic INFO refresh stays interactive, replaces timed out readings, recovers and stops on exit", flush=True)

        with spawn(binary, ["--url", f"redis://127.0.0.1:{port}"], env) as child:
            read_screen(child, "按 Enter 开始采样")
            child.send("h")
            read_screen(child, "节点运行状态", "112.0 MiB")
            old_id = re.search(r"^run_id:(\S+)", redis("INFO", "server"), re.M)[1]
            assert run("docker", "restart", "-t", "1", name) == name
            assert run("docker", "port", name, "6379/tcp") == f"127.0.0.1:{port}"
            for _ in range(25):
                try:
                    new_id = re.search(r"^run_id:(\S+)", redis("INFO", "server"), re.M)[1]
                    if new_id != old_id:
                        break
                except subprocess.CalledProcessError:
                    pass
                time.sleep(0.2)
            else:
                raise AssertionError("Redis did not restart with a new run ID")
            child.send("L")
            read_screen(child, "自动刷新 5 秒", "实例变更", "累计", "96.0 MiB")
            child.send("LT")
            read_screen(child, "监控时间线", "2/120 轮", "实例变更 1")
            stop(child)
        print("PASS a real restart on the original endpoint drops the earlier process interval", flush=True)

        def send(socket, *args):
            data = [arg.encode() for arg in args]
            socket.sendall(b"*%d\r\n" % len(data) + b"".join(
                b"$%d\r\n%s\r\n" % (len(arg), arg) for arg in data
            ))

        endpoint = ("127.0.0.1", port)
        assert redis("ACL", "SETUSER", "pressure-reader", "on", ">" + secret, "~*",
                     "+cluster|slots", "+info") == "OK"
        assert redis("SET", "pressure:blob", "x") == "OK"
        assert redis("SETRANGE", "pressure:blob", "4194303", "x") == "4194304"
        with (socket.create_connection(endpoint, timeout=5) as blocked,
              socket.create_connection(endpoint, timeout=5) as added,
              socket.create_connection(endpoint, timeout=5) as buffered):
            send(blocked, "CLIENT", "SETNAME", "orders-api")
            assert blocked.recv(32) == b"+OK\r\n"
            send(blocked, "BLPOP", "pressure:empty", "0")
            with spawn(binary, ["--url", f"redis://{endpoint[0]}:{port}", "--user", "pressure-reader",
                                "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "大 Key 排行")
                child.send("h")
                read_screen(child, "节点运行状态", "w 连接压力")
                child.send("w")
                read_screen(child, "CLIENT LIST 读取失败", "权限不足")
                assert redis("ACL", "SETUSER", "pressure-reader", "+client|list") == "OK"
                child.send("w")
                read_screen(child, "连接压力", "客户端名称排行", "orders-api", "阻塞 1")
                send(added, "CLIENT", "SETNAME", "orders-api")
                assert added.recv(32) == b"+OK\r\n"
                buffered.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                send(buffered, "CLIENT", "SETNAME", "slow-reader")
                assert buffered.recv(32) == b"+OK\r\n"
                for _ in range(4):
                    send(buffered, "GET", "pressure:blob")
                for _ in range(25):
                    raw = redis("CLIENT", "LIST")
                    if any("name=slow-reader" in row and re.search(r"\bomem=[1-9]\d*\b", row)
                           for row in raw.splitlines()):
                        break
                    time.sleep(0.2)
                else:
                    raise AssertionError("Fixture did not accumulate a client output buffer")
                child.send("r")
                view = read_screen(child, "间隔", "orders-api", "+1", "slow-reader")
                order_row = next(row for row in view.splitlines() if "orders-api" in row)
                assert re.search(r"orders-api\s+2\s+\+1\b", order_row), order_row
                child.send("\t")
                read_screen(child, "来源排行")
                child.send("\t")
                read_screen(child, "阻塞连接", "orders-api", "持续")
                child.send("\t")
                read_screen(child, "输出缓冲排行", "slow-reader")
                child.send("\x1b")
                read_screen(child, "节点运行状态")
                stop(child)
        print("PASS client pressure shows live groups, blocked clients, output buffers and refresh deltas", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 diagnostics_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
