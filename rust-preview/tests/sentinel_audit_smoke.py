#!/usr/bin/env python3
"""Defend a batch audit against a Sentinel switch and a failed final confirmation."""

import asyncio
import json
import os
import re
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

from key_connections_smoke import RedisRelay
from sentinel_smoke import START, pick_ports, ready
from terminal_fixture import run


def main(binary):
    token = uuid.uuid4().hex[:10]
    name = "redis-tui-sentinel-audit-" + token
    primary, replica, stale, first, second, third, independent = pick_ports(7)
    service = "audit-service-" + token
    monitors = [first, second, third]
    published = ["-p", f"127.0.0.1::{primary}", "-p", f"127.0.0.1::{replica}"]
    published += [item for port in (stale, independent, *monitors) for item in ("-p", f"127.0.0.1:{port}:{port}")]
    start_independent = '''
port=$1
shift
mkdir -p "/tmp/redis-$port"
redis-server --port "$port" --dir "/tmp/redis-$port" --protected-mode no \\
    --save '' --appendonly no --daemonize yes
'''
    run(
        "docker", "run", "-d", "--rm", "--name", name, *published, "redis:7.4-alpine",
        "sh", "-ec", start_independent + START, "sentinel-audit", str(independent), str(primary), str(replica), str(stale),
        service, *map(str, monitors),
    )

    def redis(port, *args):
        return run("docker", "exec", name, "redis-cli", "-e", "--raw", "-p", str(port), *args)

    try:
        ready(lambda: "master_link_status:up" in redis(replica, "INFO", "replication"))
        ready(lambda: all(redis(port, "SENTINEL", "CKQUORUM", service).startswith("OK") for port in monitors))
        ready(lambda: len(redis(first, "SENTINEL", "REPLICAS", service).splitlines()) > 0)
        data_user, monitor_user = "data-" + token, "monitor-" + token
        data_password, monitor_password = uuid.uuid4().hex, uuid.uuid4().hex
        for port in (primary, replica, independent):
            assert redis(
                port, "ACL", "SETUSER", data_user, "on", ">" + data_password, "~*",
                "+role", "+select", "+type", "+ttl", "+memory|usage",
            ) == "OK"
        for port in (stale, *monitors):
            assert redis(
                port, "ACL", "SETUSER", monitor_user, "on", ">" + monitor_password,
                "+sentinel|get-master-addr-by-name",
            ) == "OK"

        key = "private-audit-key-" + token
        replacement = key + ":next"
        expiring = "private-expiring-key-" + token
        assert redis(primary, "-n", "1", "SET", key, "old-private-value") == "OK"
        assert redis(primary, "-n", "1", "HSET", replacement, "state", "new-private-value") == "1"
        assert redis(primary, "-n", "1", "SET", expiring, "old-private-value", "EX", "3600") == "OK"
        assert redis(primary, "-n", "1", "WAIT", "1", "5000") == "1"
        mapped_primary = int(run("docker", "port", name, f"{primary}/tcp").rsplit(":", 1)[-1])
        mapped_replica = int(run("docker", "port", name, f"{replica}/tcp").rsplit(":", 1)[-1])
        env = {**os.environ, "SENTINEL_AUDIT_DATA": data_password, "SENTINEL_AUDIT_MONITOR": monitor_password}
        forbidden = (token, key, expiring, "old-private-value", "new-private-value", data_password, monitor_password, "127.0.0.1")

        with tempfile.TemporaryDirectory(prefix="redis-tui-sentinel-audit-") as work:
            config = Path(work) / "sentinel.json"
            manifest = Path(work) / "verification.json"
            manifest.write_text(json.dumps([
                {"key": key, "expect": {"type": "string"}},
                {"key": expiring, "expect": {"ttl": {"min_seconds": 60}}},
            ]), encoding="utf-8")

            async def inspect(ports, expected_exit):
                config.write_text(json.dumps({
                    "service": service, "username": monitor_user,
                    "endpoints": [f"redis://127.0.0.1:{port}" for port in ports],
                }), encoding="utf-8")
                child = await asyncio.create_subprocess_exec(
                    binary, "--url", "redis://127.0.0.1:6379/1", "--sentinel-config", config,
                    "--user", data_user, "--password-env", "SENTINEL_AUDIT_DATA",
                    "--sentinel-password-env", "SENTINEL_AUDIT_MONITOR",
                    "--verify-keys", manifest,
                    env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                )
                try:
                    stdout, stderr = await asyncio.wait_for(child.communicate(), 27)
                except TimeoutError:
                    child.kill()
                    await child.wait()
                    raise
                assert child.returncode == expected_exit, (child.returncode, stdout, stderr)
                assert not stderr and not any(secret in stdout.decode("utf-8") for secret in forbidden)
                return json.loads(stdout)

            def promote():
                assert redis(first, "SENTINEL", "FAILOVER", service) == "OK"
                ready(lambda: redis(replica, "ROLE").splitlines()[0] == "master")
                assert redis(replica, "-n", "1", "RENAME", replacement, key) == "OK"
                ready(lambda: all(
                    redis(port, "SENTINEL", "GET-MASTER-ADDR-BY-NAME", service).splitlines()[1] == str(replica)
                    for port in monitors
                ))

            async def exercise():
                promotion = None

                async def switch_after_discovery(packet):
                    nonlocal promotion
                    if b"\r\nTYPE\r\n" in packet:
                        if promotion is None:
                            promotion = asyncio.create_task(asyncio.to_thread(promote))
                        await promotion

                async def wait_for_replacement(packet):
                    if promotion is not None and b"\r\nTYPE\r\n" in packet:
                        await promotion

                old_primary = RedisRelay(mapped_primary, on_request=switch_after_discovery)
                new_primary = RedisRelay(mapped_replica, on_request=wait_for_replacement)
                async with (
                    await asyncio.start_server(old_primary.handle, "127.0.0.1", primary),
                    await asyncio.start_server(new_primary.handle, "127.0.0.1", replica),
                ):
                    replay = await inspect(monitors, 3)
                    assert promotion is not None and promotion.done()
                    assert replay["connection"] == {"mode": "sentinel", "db": 1}
                    assert replay["primary_verification"] == {"confirmed": True, "replayed": True}
                    assert replay["verification"]["counts"] == {"failed": 1, "passed": 1}
                    assert replay["keys"][0]["type"] == "hash"
                    await confirm_failure()
                    await confirm_conflict()

            async def confirm_failure():
                discovery_calls = 0

                async def deny_final_confirmation(packet):
                    nonlocal discovery_calls
                    if b"GET-MASTER-ADDR-BY-NAME" in packet:
                        discovery_calls += 1
                        if discovery_calls == 2:
                            assert await asyncio.to_thread(
                                redis, first, "ACL", "SETUSER", monitor_user, "-sentinel|get-master-addr-by-name",
                            ) == "OK"

                monitored = RedisRelay(first, on_request=deny_final_confirmation)
                async with await asyncio.start_server(monitored.handle, "127.0.0.1", 0) as listener:
                    monitored_port = listener.sockets[0].getsockname()[1]
                    # The metadata would clearly fail this check. It must not fail the rollout
                    # once the final primary confirmation cannot be completed.
                    manifest.write_text(json.dumps([{"key": key, "expect": {"type": "string"}}]), encoding="utf-8")
                    try:
                        unconfirmed = await inspect([monitored_port], 2)
                    finally:
                        assert await asyncio.to_thread(
                            redis, first, "ACL", "SETUSER", monitor_user, "+sentinel|get-master-addr-by-name",
                        ) == "OK"
                    assert discovery_calls == 2
                    assert unconfirmed["primary_verification"] == {"confirmed": False, "replayed": False}
                    assert unconfirmed["verification"]["counts"] == {"indeterminate": 1}
                    assert unconfirmed["counts"] == {"primary_unconfirmed": 1}
                    assert unconfirmed["keys"][0]["type"] is None
                    assert unconfirmed["keys"][0]["node"] is None

            async def confirm_conflict():
                assert redis(stale, "SENTINEL", "REMOVE", service) == "OK"
                assert redis(stale, "SENTINEL", "MONITOR", service, "127.0.0.1", str(independent), "1") == "OK"

                def role_calls():
                    counter = re.search(r"^cmdstat_role:calls=(\d+)", redis(independent, "INFO", "commandstats"), re.M)
                    return int(counter[1]) if counter else 0

                before = role_calls()
                manifest.write_text(json.dumps([{"key": key, "expect": {"type": "hash"}}]), encoding="utf-8")
                conflict = await inspect([first, stale], 2)
                assert role_calls() - before == 1
                assert conflict["primary_verification"] == {"confirmed": False, "replayed": False}
                assert conflict["counts"] == {"primary_unconfirmed": 1}
                assert conflict["verification"]["counts"] == {"indeterminate": 1}

            asyncio.run(exercise())

        print("PASS Sentinel audit replays live promotion, withholds unconfirmed reads, and rejects conflicting primaries", flush=True)
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
