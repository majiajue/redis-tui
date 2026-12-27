#!/usr/bin/env python3
"""Exercise explicit copying on two independently formed disposable Redis clusters."""

import binascii
import json
import os
import random
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import run


def main(binary):
    name = "redis-tui-copy-" + uuid.uuid4().hex[:8]
    reserved = []
    for port in random.sample(range(20000, 24000), 40):
        sock = socket.socket()
        try:
            sock.bind(("127.0.0.1", port))
        except OSError:
            sock.close()
            continue
        reserved.append(sock)
        if len(reserved) == 6:
            break
    assert len(reserved) == 6
    ports = sorted(sock.getsockname()[1] for sock in reserved)
    for sock in reserved:
        sock.close()
    published = [arg for port in ports for arg in ("-p", f"127.0.0.1:{port}:{port}")]
    start = """
for port in "$@"; do
    redis-server --port "$port" --protected-mode no --cluster-enabled yes \
        --cluster-config-file "/tmp/redis-$port.conf" --cluster-announce-ip 127.0.0.1 \
        --cluster-announce-port "$port" --save '' --appendonly no --daemonize yes || exit 1
done
exec tail -f /dev/null
"""
    run("docker", "run", "-d", "--rm", "--name", name, *published,
        "redis:7.4-alpine", "sh", "-c", start, "redis", *map(str, ports))

    def redis(port, *args):
        return run("docker", "exec", name, "redis-cli", "--raw", "-c", "-e", "-p", str(port), *args)

    def ready(check):
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            try:
                if check():
                    return
            except subprocess.CalledProcessError:
                pass
            time.sleep(0.2)
        raise AssertionError("Disposable clusters did not reach expected state")

    def binary_command(port, *args, length):
        request = b"*%d\r\n" % len(args)
        request += b"".join(b"$%d\r\n%s\r\n" % (len(arg), arg) for arg in args)
        with socket.create_connection(("127.0.0.1", port), timeout=5) as connection:
            connection.sendall(request)
            with connection.makefile("rb") as stream:
                return stream.read(length)

    try:
        ready(lambda: all(redis(port, "PING") == "PONG" for port in ports))
        source, target = ports[:3], ports[3:]
        for cluster in (source, target):
            run("docker", "exec", name, "redis-cli", "--cluster", "create",
                *(f"127.0.0.1:{port}" for port in cluster), "--cluster-yes")
        ready(lambda: all("cluster_state:ok" in redis(port, "CLUSTER", "INFO") for port in ports))
        text, hashed, collision, missing = "private:ttl", "private:hash", "private:collision", "private:absent"
        binary_key = b"\x00\xff{orders}"
        slot = binascii.crc_hqx(b"orders", 0) % 16384
        binary_owner = 0 if slot <= 5460 else 1 if slot <= 10922 else 2
        payload = "private-payload"
        assert redis(source[0], "SET", text, payload, "PX", "120000") == "OK"
        assert redis(source[0], "HSET", hashed, "f", payload) == "1"
        assert redis(source[0], "SET", collision, "source-copy") == "OK"
        assert redis(target[0], "SET", collision, "keep-target") == "OK"
        assert binary_command(source[binary_owner], b"SET", binary_key, b"\x00\xff", length=5) == b"+OK\r\n"
        read_only_secret = uuid.uuid4().hex
        source_secret = uuid.uuid4().hex
        for port in source:
            assert redis(port, "ACL", "SETUSER", "copy-source", "on", ">" + source_secret, "~*",
                         "+cluster|slots", "+cluster|myid", "+memory|usage", "+dump", "+pttl",
                         "+multi", "+exec") == "OK"
        for port in target:
            assert redis(port, "ACL", "SETUSER", "test-reader", "on", ">" + read_only_secret, "~*",
                         "+cluster|slots", "+cluster|myid", "+exists") == "OK"

        with tempfile.TemporaryDirectory(prefix="redis-tui-copy-") as directory:
            path = Path(directory)
            def profile(name, port, user=""):
                (path / f"p-{name.encode().hex()}.connection").write_text(
                    f"redis-tui-connection-v1\n{name}\n127.0.0.1\n{port}\n{user}\n0\n\n\n",
                    encoding="utf-8",
                )
            profile("target", target[1])
            profile("current", source[1])
            profile("target-acl", target[1], "test-reader")
            manifest = path / "Keys to copy.json"
            manifest.write_text(json.dumps([text, hashed, collision, {"hex": binary_key.hex()}, missing]),
                                encoding="utf-8")
            env = {**os.environ, "REDIS_TUI_CONFIG_DIR": directory, "COPY_TEST_TARGET": read_only_secret,
                   "COPY_TEST_SOURCE": source_secret}

            def invoke(target_name, status, *args):
                result = subprocess.run(
                    [binary, "--url", f"redis://127.0.0.1:{source[2]}", "--user", "copy-source",
                     "--password-env", "COPY_TEST_SOURCE", "--copy-keys", manifest,
                     "--target-profile", target_name, *args],
                    env=env, text=True, capture_output=True, timeout=30,
                )
                assert result.returncode == status, (result.stdout, result.stderr)
                assert not any(value in result.stdout for value in
                               (text, hashed, collision, missing, payload, "127.0.0.1", read_only_secret,
                                source_secret, binary_key.hex()))
                return json.loads(result.stdout) if status in (0, 2) else result.stderr

            report = invoke("target", 0)
            assert report["mode"] == "preview"
            assert report["counts"] == {"ready": 3, "source_missing": 1, "target_exists": 1}
            assert redis(target[2], "EXISTS", text) == "0"
            assert len({row["slot"] for row in report["keys"]}) > 1
            assert "同一集群" in invoke("current", 1, "--apply-copy")
            denied = invoke("target-acl", 2, "--target-password-env", "COPY_TEST_TARGET", "--apply-copy")
            assert denied["counts"]["permission_denied"] == 3
            assert redis(target[0], "EXISTS", text) == "0"

            applied = invoke("target", 0, "--apply-copy")
            assert applied["mode"] == "copy"
            assert applied["counts"] == {"copied": 3, "source_missing": 1, "target_exists": 1}
            assert redis(target[2], "GET", text) == redis(source[1], "GET", text) == payload
            target_ttl = int(redis(target[0], "PTTL", text))
            source_ttl = int(redis(source[0], "PTTL", text))
            assert 0 < target_ttl <= 120000 and abs(target_ttl - source_ttl) < 3000
            assert redis(target[0], "PTTL", hashed) == "-1"
            assert redis(target[0], "HGET", hashed, "f") == payload
            assert redis(target[0], "GET", collision) == "keep-target"
            assert redis(source[0], "GET", collision) == "source-copy"
            assert binary_command(target[binary_owner], b"GET", binary_key, length=8) == b"$2\r\n\x00\xff\r\n"
            assert invoke("target", 0, "--apply-copy")["counts"] == {"source_missing": 1, "target_exists": 4}
            assert redis(source[0], "SETRANGE", "private:big", "5242879", "x") == "5242880"
            manifest.write_text(json.dumps(["private:big"]), encoding="utf-8")
            assert invoke("target", 2, "--apply-copy")["counts"] == {"source_over_limit": 1}
            assert redis(target[0], "EXISTS", "private:big") == "0"
        print("PASS cluster copy routes across two independent clusters, preserves TTL and binary Keys, skips collisions and is safe to repeat")
    finally:
        run("docker", "rm", "-f", name)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
