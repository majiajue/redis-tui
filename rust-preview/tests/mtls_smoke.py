#!/usr/bin/env python3
"""Verify Redis and Sentinel mutual TLS against distinct client authorities."""

import binascii
import json
import os
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

from sentinel_smoke import pick_ports, ready
from terminal_fixture import read_screen, run, spawn, stop
from tls_smoke import make_certificates, make_client_certificate


START = """
data=$1
shift
for port in "$data" "$@"; do
    cluster=""
    trust=/fixture/data-ca/ca.crt
    if [ "$port" != "$data" ]; then
        cluster="--cluster-enabled yes --cluster-config-file /tmp/nodes-$port.conf
                 --cluster-announce-ip 127.0.0.1 --cluster-announce-tls-port $port
                 --tls-cluster yes --tls-replication yes"
        trust=/fixture/cluster-trust.pem
    fi
    redis-server --port 0 --tls-port "$port" --protected-mode no --save '' --appendonly no \
        --tls-cert-file /fixture/server.crt --tls-key-file /fixture/server.key \
        --tls-ca-cert-file "$trust" --tls-auth-clients yes \
        --tls-client-cert-file /fixture/data-client.crt --tls-client-key-file /fixture/data-client.key \
        --daemonize yes $cluster
done
cp /fixture/sentinel.conf /tmp/mtls-sentinel.conf
exec redis-server /tmp/mtls-sentinel.conf --sentinel
"""


def make_authority(directory, name):
    directory.mkdir()
    run(
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        "-subj", f"/CN={name}", "-keyout", "ca.key", "-out", "ca.crt", cwd=directory,
    )


def main(binary):
    token = uuid.uuid4().hex[:8]
    name = "redis-tui-mtls-" + token
    service = "private-service-" + token
    data, sentinel, *primaries = pick_ports(5)
    ports = [data, sentinel, *primaries]
    publish = [arg for port in ports for arg in ("-p", f"127.0.0.1:{port}:{port}")]
    with tempfile.TemporaryDirectory(prefix="redis-tui-mtls-") as directory:
        work = Path(directory)
        make_certificates(work)
        make_authority(work / "data-ca", "Redis Client CA")
        make_authority(work / "sentinel-ca", "Sentinel Client CA")
        make_client_certificate(work, "data-client", work / "data-ca")
        make_client_certificate(work, "sentinel-client", work / "sentinel-ca")
        server_ca = (work / "ca.crt").read_bytes()
        (work / "cluster-trust.pem").write_bytes((work / "data-ca" / "ca.crt").read_bytes() + server_ca)
        (work / "sentinel-trust.pem").write_bytes((work / "sentinel-ca" / "ca.crt").read_bytes() + server_ca)
        (work / "sentinel.conf").write_text(
            f"port 0\ntls-port {sentinel}\nprotected-mode no\ntls-replication yes\ntls-auth-clients yes\n"
            "tls-cert-file /fixture/server.crt\ntls-key-file /fixture/server.key\n"
            "tls-ca-cert-file /fixture/sentinel-trust.pem\n"
            "tls-client-cert-file /fixture/data-client.crt\ntls-client-key-file /fixture/data-client.key\n"
            f"sentinel monitor {service} 127.0.0.1 {data} 1\n",
            encoding="utf-8",
        )
        run(
            "docker", "run", "-d", "--rm", "--name", name, *publish, "-v", f"{work}:/fixture:ro",
            "redis:7.4-alpine", "sh", "-ec", START, "redis", str(data), *map(str, primaries),
        )

        def redis(port, *args):
            identity = "sentinel-client" if port == sentinel else "data-client"
            return run("docker", "exec", name, "redis-cli", "-e", "--raw", "--tls",
                       "--cacert", "/fixture/ca.crt", "--cert", f"/fixture/{identity}.crt",
                       "--key", f"/fixture/{identity}.key", "-p", str(port), *args)

        try:
            ready(lambda: redis(sentinel, "PING") == "PONG")
            secret = uuid.uuid4().hex
            username = "mtls-reader"
            region = ((0, 5460), (5461, 10922), (10923, 16383))
            for epoch, (port, (lower, upper)) in enumerate(zip(primaries, region), start=1):
                assert redis(port, "CLUSTER", "SET-CONFIG-EPOCH", str(epoch)) == "OK"
                assert redis(port, "CLUSTER", "ADDSLOTSRANGE", str(lower), str(upper)) == "OK"
            for index, port in enumerate(primaries):
                for other in primaries[index + 1:]:
                    assert redis(port, "CLUSTER", "MEET", "127.0.0.1", str(other)) == "OK"
            ready(lambda: all("cluster_state:ok" in redis(port, "CLUSTER", "INFO") for port in primaries))
            for port, (lower, upper) in zip(primaries, region):
                for index in range(100):
                    if lower <= binascii.crc_hqx(str(index).encode(), 0) % 16384 <= upper:
                        assert redis(port, "SET", f"private:{{{index}}}", "cluster") == "OK"
                        break
                else:
                    raise AssertionError("Could not seed each primary")
            assert redis(data, "SET", "private:fixture", '{"validated":"mutual"}') == "OK"
            for port in (data, *primaries):
                assert redis(port, "ACL", "SETUSER", username, "on", ">" + secret, "~*",
                             "+cluster|slots", "+role", "+info", "+scan", "+memory|usage",
                             "+type", "+ttl", "+getrange") == "OK"
            assert redis(sentinel, "ACL", "SETUSER", "sentinel-reader", "on", ">" + secret,
                         "+sentinel|get-master-addr-by-name") == "OK"

            env = {**os.environ, "TERM": "xterm-256color", "MTLS_REDIS_TEST": secret,
                   "REDIS_TUI_CONFIG_DIR": str(work / "profiles")}
            trust = ["--ca-cert", str(work / "ca.crt"), "--tls-name", "redis.tui-test.invalid"]
            identity = ["--tls-client-cert", str(work / "data-client.crt"),
                        "--tls-client-key", str(work / "data-client.key")]
            address = ["--url", f"rediss://127.0.0.1:{data}", "--user", username]

            def report(*args):
                return subprocess.run(
                    [binary, *args, "--report", "--prefix", "private:", "--password-env", "MTLS_REDIS_TEST"],
                    env=env, text=True, capture_output=True, stdin=subprocess.DEVNULL, timeout=25,
                )

            def snapshot(*args):
                result = report(*args)
                assert result.returncode == 0, result.stderr
                assert not any(term in result.stdout for term in (str(work), secret, username,
                               "sentinel-reader", service, "private:", "127.0.0.1"))
                payload = json.loads(result.stdout)
                assert payload["connection"]["client_certificate_configured"] and not payload["has_gaps"]
                return payload

            def rejected(*args):
                result = report(*args)
                assert result.returncode == 1 and not result.stdout, result
                return result.stderr

            assert snapshot(*address, *trust, *identity)["sampling"]["scope"][0]["measured"] == 1
            rejected(*address, *trust)
            assert "请同时指定" in rejected(*address, *trust, *identity[:2])
            assert "rediss://" in rejected("--url", f"redis://127.0.0.1:{data}", *identity)
            rejected(*address, *trust, "--tls-client-cert", str(work / "sentinel-client.crt"),
                     "--tls-client-key", str(work / "sentinel-client.key"))
            rejected(*address, *trust, *identity[:2], "--tls-client-key", str(work / "sentinel-client.key"))
            assert "not valid for name" in rejected(*address, *trust[:2], "--tls-name", "wrong.invalid", *identity)
            print("PASS Redis mutual TLS accepts the assigned certificate and rejects missing, wrong, and mismatched identities", flush=True)

            cluster = snapshot("--url", f"rediss://127.0.0.1:{primaries[0]}", "--user", username, *trust, *identity)
            assert cluster["connection"]["routable_slots"] == 16384
            assert [row["measured"] for row in cluster["sampling"]["scope"]] == [1, 1, 1]
            monitor = work / "sentinel.json"

            def monitor_config(name):
                monitor.write_text(json.dumps({
                    "service": service, "endpoints": [f"rediss://127.0.0.1:{sentinel}"], "username": "sentinel-reader",
                    "ca_cert": "ca.crt", "tls_name": "redis.tui-test.invalid",
                    "client_cert": f"{name}.crt", "client_key": f"{name}.key",
                }), encoding="utf-8")

            sentinel_args = ["--sentinel-config", str(monitor), "--sentinel-password-env", "MTLS_REDIS_TEST"]
            monitor_config("data-client")
            assert "Sentinel 查询主节点失败" in rejected(*address, *trust, *identity, *sentinel_args)
            monitor_config("sentinel-client")
            assert snapshot(*address, *trust, *identity, *sentinel_args)["connection"]["mode"] == "sentinel"
            print("PASS TLS Cluster discovery and Sentinel with a separate client trust boundary", flush=True)

            with spawn(binary, [*address, *trust, *identity, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "单机", "mTLS", "按 Enter 开始采样")
                child.send("S")
                read_screen(child, "保存连接名称")
                child.send("mutual-tls\r")
                read_screen(child, "已保存连接 mutual-tls")
                stop(child)
            stored = next((work / "profiles").glob("*.connection")).read_text(encoding="utf-8")
            assert stored.startswith("redis-tui-connection-v4\n")
            assert str(work / "data-client.crt") in stored and str(work / "data-client.key") in stored
            assert secret not in stored and "BEGIN" not in stored
            assert snapshot("--profile", "mutual-tls")["sampling"]["scope"][0]["measured"] == 1
            with spawn(binary, ["--connection-form"], env) as child:
                read_screen(child, "命名连接", "mutual-tls")
                child.send("\r")
                read_screen(child, "连接 Redis", "mutual-tls", "客户端证书 PEM", "客户端私钥 PEM")
                child.send(secret + "\r")
                read_screen(child, "mTLS", "按 Enter 开始采样")
                stop(child)
            print("PASS mTLS named profile stores certificate paths and reconnects", flush=True)
        finally:
            run("docker", "rm", "-f", name)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 mtls_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
