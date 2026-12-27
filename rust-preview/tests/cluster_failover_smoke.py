#!/usr/bin/env python3
"""Exercise cluster migration, failover, ACL permissions, and TUI recovery on disposable Redis."""

import argparse
import binascii
import json
import os
import random
import re
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("--mapped", action="store_true", help="Publish different loopback ports and route through a map")
options = parser.parse_args()
binary = options.binary.resolve()
if not binary.is_file():
    raise SystemExit(f"Redis TUI executable not found: {binary}")
env = {**os.environ, "TERM": "xterm-256color", "PATH": "/usr/bin:/bin"}
name = "redis-tui-failover-" + uuid.uuid4().hex[:8]
sockets = []
for port in random.sample(range(18000, 19900), 40):
    sock = socket.socket()
    try:
        sock.bind(("127.0.0.1", port))
    except OSError:
        sock.close()
        continue
    sockets.append(sock)
    if len(sockets) == 6:
        break
assert len(sockets) == 6
ports = sorted(sock.getsockname()[1] for sock in sockets)
for sock in sockets:
    sock.close()
startup = """
for port in "$@"; do
    redis-server --port "$port" --protected-mode no --cluster-enabled yes \
        --cluster-config-file "/tmp/redis-$port.conf" --cluster-announce-ip 127.0.0.1 \
        --cluster-announce-port "$port" --cluster-node-timeout 1500 --save '' --appendonly no --daemonize yes || exit 1
done
exec tail -f /dev/null
"""
def redis(port, *args):
    return run("docker", "exec", name, "redis-cli", "--raw", "-e", "-p", str(port), *args)

def ready(check, seconds=25):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except subprocess.CalledProcessError:
            pass
        time.sleep(.3)
    raise AssertionError("Disposable cluster did not reach expected state")

def node_table(port):
    return {fields[0]: (int(fields[1].split("@")[0].rsplit(":", 1)[1]), fields[2].split(","), fields[3])
            for line in redis(port, "CLUSTER", "NODES").splitlines()
            if len(fields := line.split()) >= 8}

def promote(old, replica, observer):
    assert redis(replica, "CLUSTER", "FAILOVER") == "OK"
    ready(lambda: redis(replica, "ROLE").splitlines()[0] == "master")
    ready(lambda: redis(old, "ROLE").splitlines()[0] == "slave")
    ready(lambda: any(port == replica and "master" in flags for port, flags, _ in node_table(observer).values()))
    ready(lambda: all("cluster_state:ok" in redis(port, "CLUSTER", "INFO") for port in (old, replica, observer)))

def open_key(child, key):
    child.send("g")
    read_screen(child, "输入完整Key")
    child.send(key + "\r")


@contextmanager
def stale_slots_seed(slots):
    """Replay a genuine pre-failover slot reply to reproduce stale discovery."""
    def encode(value):
        if isinstance(value, dict):
            value = [item for pair in value.items() for item in pair]
        if isinstance(value, list):
            return f"*{len(value)}\r\n".encode() + b"".join(map(encode, value))
        if isinstance(value, int):
            return f":{value}\r\n".encode()
        if value is None:
            return b"$-1\r\n"
        raw = value.encode("utf-8")
        return b"$%d\r\n%s\r\n" % (len(raw), raw)

    slot_reply = encode(slots)

    class Seed(socketserver.StreamRequestHandler):
        def handle(self):
            self.request.settimeout(5)
            while header := self.rfile.readline():
                parts = []
                for _ in range(int(header[1:])):
                    length = int(self.rfile.readline()[1:])
                    parts.append(self.rfile.read(length).upper())
                    assert self.rfile.read(2) == b"\r\n"
                if parts == [b"CLUSTER", b"SLOTS"]:
                    self.wfile.write(slot_reply)
                elif parts[0] in (b"AUTH", b"CLIENT"):
                    self.wfile.write(b"+OK\r\n")
                else:
                    self.wfile.write(b"-ERR unsupported discovery command\r\n")

    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Seed) as server:
        server.daemon_threads = True
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"127.0.0.1:{server.server_address[1]}"
        finally:
            server.shutdown()
            worker.join()


def slot_command_calls():
    total = 0
    for port in ports:
        counter = re.search(r"^cmdstat_cluster\|slots:calls=(\d+)", redis(port, "INFO", "commandstats"), re.M)
        total += int(counter[1]) if counter else 0
    return total

published = [
    part for port in ports
    for part in ("-p", f"127.0.0.1:{'' if options.mapped else port}:{port}")
]
run("docker", "run", "-d", "--rm", "--name", name, *published, "redis:7.4-alpine", "sh", "-c", startup, "redis", *map(str, ports))
directory = tempfile.TemporaryDirectory(prefix="redis-tui-cluster-map-")
try:
    ready(lambda: all(redis(port, "PING") == "PONG" for port in ports))
    primaries, followers = ports[:3], ports[3:]
    for epoch, port in enumerate(ports, start=1):
        assert redis(port, "CLUSTER", "SET-CONFIG-EPOCH", str(epoch)) == "OK"
    for port, (start, end) in zip(primaries, [(0, 5460), (5461, 10922), (10923, 16383)]):
        assert redis(port, "CLUSTER", "ADDSLOTSRANGE", str(start), str(end)) == "OK"
    # Explicit handshakes keep the fixture independent of peer discovery through gossip.
    for index, port in enumerate(ports):
        for peer in ports[index + 1:]:
            assert redis(port, "CLUSTER", "MEET", "127.0.0.1", str(peer)) == "OK"
    ready(lambda: all("cluster_state:ok" in redis(p, "CLUSTER", "INFO") for p in ports))
    for primary, follower in zip(primaries, followers):
        assert redis(follower, "CLUSTER", "REPLICATE", redis(primary, "CLUSTER", "MYID")) == "OK"
    def assigned():
        members = node_table(ports[0])
        replicas = {members[primary_id][0]: port for port, flags, primary_id in members.values()
                    if "slave" in flags and primary_id in members}
        return (members, replicas) if len(replicas) == 3 else None
    members, replicas = ready(assigned)
    ready(lambda: all("master_link_status:up" in redis(replica, "INFO", "replication") for replica in replicas.values()))
    old1, old2, observer = sorted(replicas)
    ready(lambda: all(node_id in redis(old1, "CLUSTER", "SLOTS") for node_id in members))
    replica1, replica2 = replicas[old1], replicas[old2]
    keys = []
    for i, old in enumerate([old1, old2]):
        for number in range(400):
            key = f"failover:{{{i}-{number}}}"
            try:
                assert redis(old, "SET", key, f'{{"owner":{i},"value":"kept"}}') == "OK"
                keys.append(key)
                break
            except subprocess.CalledProcessError as error:
                if "MOVED" not in (error.stderr or "") and "MOVED" not in (error.stdout or ""):
                    raise
        else:
            raise AssertionError("No test key owned by primary")

    secret = uuid.uuid4().hex
    assert redis(old2, "EXPIRE", keys[1], "7200") == "1"
    for port in ports:
        assert redis(port, "ACL", "SETUSER", "tui-read", "on", ">" + secret, "~*",
                     "+cluster|slots", "+scan", "+type", "+ttl", "+pttl", "+memory|usage", "+asking", "+hscan",
                     "+getrange", "+info", "+xrange", "+xinfo|stream", "+xinfo|groups", "+xpending") == "OK"
    assert "no permissions" in redis(old1, "ACL", "DRYRUN", "tui-read", "SET", keys[0], "blocked")
    routed = {port: run("docker", "port", name, f"{port}/tcp") for port in ports}
    args = ["--url", f"redis://{routed[old1]}", "--prefix", "failover:", "--user", "tui-read"]
    if options.mapped:
        assert all(f"127.0.0.1:{port}" not in routed.values() for port in ports)
        mapping = Path(directory.name) / "cluster.txt"
        partial = Path(directory.name) / "partial.txt"
        partial.write_text(f"127.0.0.1:{old1} {routed[old1]}\n")
        mapping.write_text("".join(f"127.0.0.1:{port} {routed[port]}\n" for port in ports))
        result = subprocess.run(
            [binary, *args, "--cluster-map", str(partial), "--report", "--password-env", "MAP_SMOKE_SECRET"],
            env={**env, "MAP_SMOKE_SECRET": secret},
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
        )
        assert result.returncode == 2, result.stderr
        snapshot = json.loads(result.stdout)
        assert snapshot["has_gaps"] and snapshot["connection"]["address_mapping"]
        assert snapshot["connection"]["unmapped_nodes"] == 5
        assert 0 < snapshot["connection"]["routable_slots"] < 16384
        assert len(snapshot["sampling"]["scope"]) == 1 and len(snapshot["health"]) == 1
        assert "127.0.0.1:" not in result.stdout and str(partial) not in result.stdout
        print("PASS a partial address map restricts reads to the mapped node and reports missing coverage", flush=True)

        def check_map(path):
            checked = subprocess.run(
                [binary, "--url", f"redis://{routed[old1]}", "--user", "tui-read", "--cluster-map", path,
                 "--check-connection", "--password-env", "MAP_SMOKE_SECRET"],
                env={**env, "MAP_SMOKE_SECRET": secret}, stdin=subprocess.DEVNULL,
                capture_output=True, text=True, timeout=25,
            )
            assert not checked.stderr, checked.stderr
            assert not any(value in checked.stdout for value in ("127.0.0.1", str(path), secret, "tui-read"))
            return checked.returncode, json.loads(checked.stdout)

        code, checked = check_map(mapping)
        assert code == 0 and checked["status"] == "ready", checked
        assert [node["status"] for node in checked["routing"]["nodes"]] == ["ping_denied"] * 3
        code, checked = check_map(partial)
        assert code == 2 and checked["routing"]["unmapped_endpoints"] == 5
        assert checked["routing"]["covered_slots"] == 5461

        with socket.socket() as unreachable:
            unreachable.bind(("127.0.0.1", 0))
            unreachable_addr = f"127.0.0.1:{unreachable.getsockname()[1]}"
            broken = Path(directory.name) / "unreachable.txt"
            broken.write_text("".join(
                f"127.0.0.1:{port} {unreachable_addr if port == old2 else routed[port]}\n" for port in ports
            ))
            code, checked = check_map(broken)
            nodes = checked["routing"]["nodes"]
            assert code == 2 and checked["routing"]["covered_slots"] == 16384, checked
            assert sorted(node["status"] for node in nodes) == ["failed", "ping_denied", "ping_denied"], nodes
            assert next(node for node in nodes if node["status"] == "failed")["reason"] in {"connection_refused", "timeout"}, nodes
        print("PASS connection check distinguishes partial slots and a failed mapped node from healthy discovery", flush=True)
    map_options = ["--cluster-map", str(mapping)] if options.mapped else []
    result = subprocess.run(
        [binary, *args, *map_options, "--report", "--with-ttl", "--password-env", "MAP_SMOKE_SECRET"],
        env={**env, "MAP_SMOKE_SECRET": secret},
        stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, result.stderr
    snapshot = json.loads(result.stdout)
    sample = snapshot["sampling"]
    assert sorted(row["measured"] for row in sample["scope"]) == [0, 1, 1]
    groups = {row["group"]: row for row in sample["expiration"]["buckets"]}
    assert groups["persistent"]["measured"] == groups["within_day"]["measured"] == 1
    assert groups["persistent"]["ranking"][0]["node"] != groups["within_day"]["ranking"][0]["node"]
    print("PASS prefix-filtered expiration groups combine the readings from multiple primaries", flush=True)

    primaries_stats = [row["metrics"]["keyspace"] for row in snapshot["health"] if row["topology_role"] == "primary"]
    assert len(primaries_stats) == 3 and all(row["complete"] for row in primaries_stats)
    assert sorted(row["databases"].get("0", {}).get("keys", 0) for row in primaries_stats) == [0, 1, 1]
    with spawn(binary, [*args, *map_options, "--askpass"], env) as child:
        child.expect_exact("Redis 密码")
        child.send(secret + "\r")
        read_screen(child, "全部 3 个主节点", "按 Enter 开始采样")
        child.send("D")
        screen = read_screen(child, "分片 Key 盘点", "已读 3/3", "2 Key", "槽位 16384/16384")
        assert not any(f"127.0.0.1:{port}" in screen for port in followers)
        child.send("\r")
        screen = read_screen(child, "Key 浏览", keys[0], "1/1 节点")
        assert keys[1] not in screen
        child.send("D")
        read_screen(child, "分片 Key 盘点", "已读 3/3")
        assert redis(old2, "ACL", "SETUSER", "tui-read", "-info") == "OK"
        try:
            child.send("r")
            screen = read_screen(child, "已读 2/3", "已读节点 1 Key")
            assert re.search(rf"127\.0\.0\.1:{old2}\s+—", screen), screen
        finally:
            assert redis(old2, "ACL", "SETUSER", "tui-read", "+info") == "OK"
        stop(child)
    print("PASS cluster inventory counts primaries once, shows missing nodes, and browses a selected shard", flush=True)

    # Keep these temporary Keys in the first primary's slot to cross the batch boundary there.
    extra_keys = [f"{keys[0]}:browse:{number:04d}" for number in range(1001)]
    pairs = [item for key in extra_keys for item in (key, "test")]
    assert redis(old1, "MSET", *pairs) == "OK"
    try:
        with spawn(binary, [*args, *map_options, "--askpass"], env) as child:
            child.expect_exact("Redis 密码")
            child.send(secret + "\r")
            read_screen(child, "按 Enter 开始采样")
            child.send("b")
            read_screen(child, "第 1 批", "1000 个结果", "另有 2 个节点尚未扫描")
            child.send("]")
            read_screen(child, "第 2 批", "3 个结果", "3/3 节点游标已结束", keys[1])
            stop(child)
    finally:
        assert redis(old1, "DEL", *extra_keys) == str(len(extra_keys))
    print("PASS continuation drains the active shard before visiting the remaining primaries", flush=True)

    with spawn(binary, [*args, "--connection-form" if options.mapped else "--askpass"], env) as child:
        if options.mapped:
            read_screen(child, "连接 Redis", "集群映射文件")
            child.send("\t\t" + secret + "\t\t\t" + str(mapping) + "\r")
        else:
            child.expect_exact("Redis 密码")
            child.send(secret + "\r")
        read_screen(child, "全部3个主节点", "按Enter开始采样")
        child.send("o")
        read_screen(child, "集群拓扑", "可路由槽位16384/16384", "3副本", f"127.0.0.1:{replica1}")
        if options.mapped:
            read_screen(child, "转发到", routed[old1], "未映射0节点")
        child.send("h")
        read_screen(child, "节点运行状态", "已读取6/6")
        child.send("j")
        first_node = read_screen(child, "复制与持久化", "1/6", "RDB 后台保存")
        child.send("\x1b[B")
        next_node = read_screen(child, "复制与持久化", "2/6", "RDB 后台保存")
        node_address = r"127\.0\.0\.1:\d+"
        assert re.search(node_address, first_node).group() != re.search(node_address, next_node).group()
        child.send("\x1b[A")
        read_screen(child, "复制与持久化", "1/6")
        child.send("\x1b")
        read_screen(child, "节点运行状态", "已读取6/6")
        child.send("i")
        first = read_screen(child, "命令统计", "命令排行")
        first_address = re.search(r"127\.0\.0\.1:\d+", first).group(0)
        child.send("r")
        read_screen(child, "命令统计", "最近")
        child.send("\x1b")
        read_screen(child, "节点运行状态", "已读取6/6")
        child.send("\x1b[Bi")
        second = read_screen(child, "命令统计", "累计", "命令排行")
        second_address = re.search(r"127\.0\.0\.1:\d+", second).group(0)
        assert first_address != second_address and "最近" not in second
        print("PASS command profiling targets the selected cluster node and keeps its interval separate", flush=True)
        child.send("t")
        ids = {port: node_id for node_id, (port, _, _) in members.items()}
        for number in range(400):
            tag = f"migrate-{number}"
            migrating = f"migrating:{{{tag}}}:hash"
            try:
                assert redis(old1, "HSET", migrating, *(value for i in range(25) for value in (f"field-{i:02d}", f"value-{i:02d}"))) == "25"
                break
            except subprocess.CalledProcessError as error:
                if "MOVED" not in (error.stderr or "") and "MOVED" not in (error.stdout or ""):
                    raise
        else:
            raise AssertionError("No test slot for ASK")
        slot = binascii.crc_hqx(tag.encode(), 0) % 16384
        nearby = f"migrating:{{{tag}}}:neighbor"
        stream = f"migrating:{{{tag}}}:stream"
        assert redis(old1, "SET", nearby, '{"value":"old-primary"}') == "OK"
        assert redis(old1, "XADD", stream, "1-0", "payload", "migrated-event") == "1-0"
        assert redis(old1, "XGROUP", "CREATE", stream, "migrating-workers", "0-0") == "OK"
        assert "migrated-event" in redis(old1, "XREADGROUP", "GROUP", "migrating-workers", "consumer",
                                         "STREAMS", stream, ">")
        assert redis(observer, "CLUSTER", "SETSLOT", str(slot), "IMPORTING", ids[old1]) == "OK"
        assert redis(old1, "CLUSTER", "SETSLOT", str(slot), "MIGRATING", ids[observer]) == "OK"
        assert redis(old1, "MIGRATE", "127.0.0.1", str(observer), migrating, "0", "3000") == "OK"
        assert redis(old1, "MIGRATE", "127.0.0.1", str(observer), stream, "0", "3000") == "OK"
        manifest = Path(directory.name) / "migrating keys.json"
        manifest.write_text(json.dumps([migrating, nearby, stream, keys[1]]), encoding="utf-8")
        check = subprocess.run(
            [binary, "--url", f"redis://{routed[old1]}", "--user", "tui-read", *map_options,
             "--inspect-keys", manifest, "--password-env", "MAP_SMOKE_SECRET"],
            env={**env, "MAP_SMOKE_SECRET": secret}, stdin=subprocess.DEVNULL, capture_output=True,
            encoding="utf-8", timeout=25, check=True,
        )
        audit = json.loads(check.stdout)
        assert audit["connection"] == {"mode": "cluster", "db": 0} and audit["counts"] == {"read": 4}
        checked = audit["keys"]
        assert [row["type"] for row in checked] == ["hash", "string", "stream", "string"]
        assert checked[0]["node"] == checked[2]["node"]
        assert len({row["node"] for row in checked}) == 3
        assert not any(value in check.stdout for value in (migrating, nearby, stream, keys[1], "127.0.0.1", secret))
        manifest.write_text(json.dumps([
            {"key": migrating, "expect": {"type": "hash"}},
            {"key": stream, "expect": {"max_estimated_bytes": 1024 * 1024}},
            {"key": keys[1], "expect": {"ttl": {"min_seconds": 60}}},
        ]), encoding="utf-8")
        check = subprocess.run(
            [binary, "--url", f"redis://{routed[old1]}", "--user", "tui-read", *map_options,
             "--verify-keys", manifest, "--password-env", "MAP_SMOKE_SECRET"],
            env={**env, "MAP_SMOKE_SECRET": secret}, stdin=subprocess.DEVNULL, capture_output=True,
            encoding="utf-8", timeout=25, check=True,
        )
        verified = json.loads(check.stdout)
        assert verified["verification"]["counts"] == {"passed": 3}
        assert verified["keys"][0]["estimated_bytes"]["status"] == "not_requested"
        assert verified["keys"][1]["ttl_seconds"]["status"] == "not_requested"
        assert verified["keys"][1]["estimated_bytes"]["value"] > 0
        assert verified["keys"][2]["ttl_seconds"]["value"] >= 60
        print("PASS exact-key audit and verification route ASK metadata reads during migration", flush=True)
        open_key(child, migrating)
        read_screen(child, "Key详情", "hash", "第1页", "field-00", f"127.0.0.1:{observer}")
        child.send(">")
        read_screen(child, "第2页", "field-20")
        child.send("\x1b")
        read_screen(child, "大Key排行")
        open_key(child, stream)
        read_screen(child, "Key详情", "migrated-event", f"127.0.0.1:{observer}")
        child.send("g")
        read_screen(child, "Stream 消费组", "migrating-workers")
        child.send("\r")
        read_screen(child, "待确认", "migrating-workers", "consumer", "1-0")
        child.send("\r")
        read_screen(child, "消息预览", "migrated-event")
        child.send("t")
        read_screen(child, "大Key排行")
        open_key(child, nearby)
        read_screen(child, "JSON预览", "old-primary", f"127.0.0.1:{old1}")
        child.send("\x1b")
        read_screen(child, "大Key排行")
        assert redis(old1, "MIGRATE", "127.0.0.1", str(observer), nearby, "0", "3000") == "OK"
        for node in (observer, old1, old2):
            assert redis(node, "CLUSTER", "SETSLOT", str(slot), "NODE", ids[observer]) == "OK"
        ready(lambda: redis(old1, "EXISTS", keys[0]) == "1" and redis(old2, "EXISTS", keys[1]) == "1")
        print("PASS ASK routes a migrating hash and Stream inspection while nearby reads still reach the original primary", flush=True)
        child.send("\r")
        read_screen(child, *keys)
        child.send("a")
        read_screen(child, "基线2个Key", "基线已固定")
        child.send("t")
        stale_slots = json.loads(redis(old1, "--json", "CLUSTER", "SLOTS"))
        promote(old1, replica1, observer)
        child.send("hr")
        read_screen(child, "节点运行状态", "已读取6/6", "角色变化")
        child.send("T")
        read_screen(child, "监控时间线", "6/6", "角色变化 2")
        child.send("\r")
        read_screen(child, "节点读数", "角色变化", f"127.0.0.1:{old1}")
        child.send("\x1b")
        read_screen(child, "监控时间线")
        child.send("\x1b")
        read_screen(child, "节点运行状态", "角色变化")
        child.send("t")
        read_screen(child, "大Key排行")
        open_key(child, keys[0])
        read_screen(child, "Key详情", "JSON预览", "kept", f"127.0.0.1:{replica1}", "已刷新集群拓扑并重新定位Key")
        child.send("\x1b")
        read_screen(child, "大Key排行", "按Enter开始采样")
        child.send("a")
        read_screen(child, "请先完成一次有结果的大Key采样")
        print("PASS INFO detects the role change; MOVED lookup follows the new primary without reusing baseline", flush=True)

        # Spread 120 checks across slots that belonged to the demoted primary. Interleave the
        # slots so the first four lookups cannot share a refresh keyed to just one slot.
        ranges = [(start, end) for start, end, master, *_ in stale_slots if master[1] == old1]
        groups = []
        for index in range(256):
            tag = f"batch-verify-{index}"
            slot = binascii.crc_hqx(tag.encode(), 0) % 16384
            if any(start <= slot <= end for start, end in ranges):
                group = [f"verify:{{{tag}}}:{number:03}" for number in range(40)]
                assert redis(replica1, "MSET", *(item for key in group for item in (key, "fixture"))) == "OK"
                groups.append(group)
                if len(groups) == 3:
                    break
        assert len(groups) == 3
        stale_keys = [item for row in zip(*groups) for item in row]

        def verify_stale(batch_keys, expected_code):
            manifest.write_text(json.dumps([{"key": key, "expect": {"type": "string"}} for key in batch_keys]), encoding="utf-8")
            with stale_slots_seed(stale_slots) as seed:
                check = subprocess.run(
                    [binary, "--url", f"redis://{seed}", "--user", "tui-read", *map_options,
                     "--verify-keys", manifest, "--password-env", "MAP_SMOKE_SECRET"],
                    env={**env, "MAP_SMOKE_SECRET": secret}, stdin=subprocess.DEVNULL, capture_output=True,
                    encoding="utf-8", timeout=25,
                )
            assert check.returncode == expected_code, (check.returncode, check.stdout, check.stderr)
            assert not check.stderr
            assert all(key not in check.stdout for key in batch_keys)
            return json.loads(check.stdout)

        before = slot_command_calls()
        moved = verify_stale(stale_keys, 0)
        assert slot_command_calls() - before == 1
        assert moved["verification"]["counts"] == {"passed": 120}
        assert moved["routing"] == {"refresh_attempts": 1, "refreshes_applied": 1, "refreshes_deferred": 0}
        print("PASS 120 post-failover Keys share one successful CLUSTER SLOTS refresh", flush=True)

        try:
            for port in ports:
                assert redis(port, "ACL", "SETUSER", "tui-read", "-cluster|slots") == "OK"
            blocked = verify_stale([*groups[0][:4], keys[1]], 2)
            assert blocked["verification"]["counts"] == {"indeterminate": 4, "passed": 1}
            assert blocked["routing"] == {"refresh_attempts": 1, "refreshes_applied": 0, "refreshes_deferred": 3}
        finally:
            for port in ports:
                assert redis(port, "ACL", "SETUSER", "tui-read", "+cluster|slots") == "OK"
        print("PASS failed routing refresh is shared and affected checks stay indeterminate", flush=True)

        promote(old2, replica2, observer)
        try:
            redis(old2, "SHUTDOWN", "NOSAVE")
        except subprocess.CalledProcessError:
            pass
        absent = "absent:" + keys[1].split(":", 1)[1]
        open_key(child, absent)
        read_screen(child, "已刷新集群拓扑，重试Key失败", "Key不存在或已经过期")
        open_key(child, keys[1])
        read_screen(child, "Key详情", "JSON预览", "kept", f"127.0.0.1:{replica2}")
        child.send("\x1b")
        read_screen(child, "大Key排行")
        child.send("o")
        read_screen(child, "集群拓扑")
        child.send("r")
        read_screen(child, "已刷新集群拓扑", "可路由槽位16384/16384")
        child.send("t")
        child.send("\r")
        read_screen(child, *keys)
        child.send("s")
        read_screen(child, "各节点采样范围", f"127.0.0.1:{replica1}", f"127.0.0.1:{replica2}")
        stop(child)
    print("PASS old primary stopped; missing-key retry retained new topology; scan uses both promoted primaries", flush=True)
finally:
    directory.cleanup()
    run("docker", "rm", "-f", name)
    assert not run("docker", "ps", "-aq", "-f", "name=^" + name + "$")
