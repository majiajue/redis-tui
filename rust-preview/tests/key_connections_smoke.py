#!/usr/bin/env python3
"""Measure audit sockets and exercise recovery from a dropped metadata connection."""

import asyncio
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import run


class RedisRelay:
    def __init__(self, upstream_port, *, disconnect=False, response_delay=0, on_request=None):
        self.upstream_port = upstream_port
        self.disconnect = disconnect
        self.response_delay = response_delay
        self.on_request = on_request
        self.connections = 0
        self.dropped = 0
        self.clients = set()

    async def handle(self, reader, writer):
        self.connections += 1
        self.clients.add(writer)
        upstream = None

        async def relay(source, target, *, toward_redis=False):
            while packet := await source.read(64 * 1024):
                if toward_redis and self.disconnect and not self.dropped and b"\r\nTYPE\r\n" in packet:
                    self.dropped += 1
                    # Close both sides before the metadata request reaches Redis.
                    return
                if not toward_redis and self.response_delay:
                    await asyncio.sleep(self.response_delay)
                if toward_redis and self.on_request is not None:
                    await self.on_request(packet)
                target.write(packet)
                await target.drain()

        try:
            redis_reader, upstream = await asyncio.open_connection("127.0.0.1", self.upstream_port)
            tasks = [
                asyncio.create_task(relay(reader, upstream, toward_redis=True)),
                asyncio.create_task(relay(redis_reader, writer)),
            ]
            _, active = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in active:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
        finally:
            if upstream is not None:
                upstream.close()
            writer.close()
            self.clients.discard(writer)


async def audit(binary, port, manifest, env, connection_args, *, disconnect=False, response_delay=0):
    relay = RedisRelay(port, disconnect=disconnect, response_delay=response_delay)
    async with await asyncio.start_server(relay.handle, "127.0.0.1", 0) as listener:
        relay_port = listener.sockets[0].getsockname()[1]
        command = [binary, *connection_args(relay_port), "--verify-keys", manifest]
        start = time.perf_counter()
        process = await asyncio.create_subprocess_exec(
            *command, env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        try:
            stdout, stderr = await asyncio.wait_for(process.communicate(), 28)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
            raise
        finally:
            for client in list(relay.clients):
                client.close()
        elapsed = time.perf_counter() - start
        if process.returncode != 0:
            counts = json.loads(stdout).get("counts") if stdout else None
            raise AssertionError((process.returncode, counts, stderr.decode("utf-8", errors="replace")))
        assert not stderr, stderr
        return json.loads(stdout), relay.connections, relay.dropped, elapsed


def main(binary):
    name = "redis-tui-key-connections-" + uuid.uuid4().hex[:8]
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

        keys = [f"rollout:{index:03d}" for index in range(200)]
        pairs = [entry for key in keys for entry in (key, "isolated-fixture-value")]
        assert redis("-n", "5", "MSET", *pairs) == "OK"
        password = uuid.uuid4().hex
        assert redis(
            "ACL", "SETUSER", "rollout-reader", "on", ">" + password, "~rollout:*",
            "+cluster|slots", "+info", "+select", "+type",
        ) == "OK"
        port = int(run("docker", "port", name, "6379/tcp").rsplit(":", 1)[-1])
        env = {**os.environ, "REDIS_CONNECTION_TEST_PASSWORD": password}

        def connection_args(relay_port):
            return [
                "--url", f"redis://127.0.0.1:{relay_port}/5", "--user", "rollout-reader",
                "--password-env", "REDIS_CONNECTION_TEST_PASSWORD",
            ]

        with tempfile.TemporaryDirectory(prefix="redis-tui-connections-") as work:
            manifest = Path(work) / "rollout keys.json"
            manifest.write_text(json.dumps([
                {"key": key, "expect": {"type": "string"}} for key in keys
            ]), encoding="utf-8")
            for interrupt, expected in ((False, 2), (True, 3)):
                value, connections, dropped, _ = asyncio.run(
                    audit(binary, port, manifest, env, connection_args, disconnect=interrupt)
                )
                assert value["verification"]["counts"] == {"passed": 200}
                assert value["connection"]["db"] == 5
                assert len(value["keys"]) == 200 and not value["has_gaps"]
                assert connections == expected and dropped == int(interrupt), (interrupt, connections, dropped)

        print("PASS 200 checks use one metadata socket, with a single shared reconnect after that socket drops", flush=True)
    finally:
        subprocess.run(["docker", "rm", "-f", name], check=True, capture_output=True, timeout=20)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
