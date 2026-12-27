#!/usr/bin/env python3
"""Verify real OpenSSH transport, host verification, TLS, and saved profiles."""

import binascii
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop
from tls_smoke import make_certificates, make_client_certificate


DOCKERFILE = """
FROM redis:7.4-alpine
RUN apk add --no-cache openssh-server && mkdir -p /run/sshd \
    && adduser -D -s /bin/sh fixture && passwd -d fixture
"""

START = """
redis-server --port 6379 --bind 127.0.0.1 --save '' --appendonly no --daemonize yes
redis-server --port 0 --tls-port 6380 --bind 127.0.0.1 \
    --tls-cert-file /fixture/server.crt --tls-key-file /fixture/server.key \
    --tls-ca-cert-file /fixture/ca.crt --tls-auth-clients yes \
    --save '' --appendonly no --daemonize yes
cp /fixture/sentinel.conf /tmp/sentinel.conf
redis-server /tmp/sentinel.conf --sentinel --daemonize yes
for port in 7000 7001 7002; do
    redis-server --port "$port" --bind 127.0.0.1 --save '' --appendonly no \
        --cluster-enabled yes --cluster-config-file "/tmp/nodes-$port.conf" \
        --cluster-announce-ip 127.0.0.1 --cluster-announce-port "$port" --daemonize yes
done
exec /usr/sbin/sshd -D -e -f /fixture/sshd_config
"""

SSHD_CONFIG = """
Port 2222
HostKey /fixture/host_key
PidFile /tmp/sshd.pid
AuthorizedKeysFile /fixture/client_key.pub
AllowUsers fixture
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
StrictModes no
AllowTcpForwarding local
PermitOpen 127.0.0.1:6379 127.0.0.1:6380 127.0.0.1:26379 127.0.0.1:7000 127.0.0.1:7001 127.0.0.1:7002
ForceCommand /bin/false
"""


def ready(check):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        try:
            if check():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.2)
    raise AssertionError("SSH fixture did not become ready")


def main(binary):
    name = "redis-tui-sshd-" + uuid.uuid4().hex[:8]
    image = name + ":fixture"
    subprocess.run(["docker", "build", "--quiet", "-t", image, "-"], input=DOCKERFILE,
                   text=True, check=True, capture_output=True, timeout=160)

    def redis(port, *args):
        tls = ["--tls", "--cacert", "/fixture/ca.crt", "--cert", "/fixture/client.crt",
               "--key", "/fixture/client.key"] if port == 6380 else []
        return run("docker", "exec", name, "redis-cli", "--raw", "-e", "-p", str(port), *tls, *args)

    try:
        with tempfile.TemporaryDirectory(prefix="redis-tui-ssh-") as directory:
            work = Path(directory)
            make_certificates(work)
            make_client_certificate(work, "client")
            for key in ("host_key", "client_key"):
                run("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(work / key))
            (work / "sshd_config").write_text(SSHD_CONFIG, encoding="utf-8")
            (work / "sentinel.conf").write_text(
                "port 26379\nbind 127.0.0.1\ndir /tmp\nsentinel monitor ssh-discovery 127.0.0.1 6379 1\n",
                encoding="utf-8",
            )
            run(
                "docker", "run", "-d", "--rm", "--name", name, "-p", "127.0.0.1::2222",
                "-v", f"{work}:/fixture:ro", image, "sh", "-ec", START,
            )
            ready(lambda: redis(7002, "PING") == "PONG")
            port = run("docker", "port", name, "2222/tcp").rsplit(":", 1)[-1]
            assert run("docker", "port", name).splitlines() == [f"2222/tcp -> 127.0.0.1:{port}"]
            config = work / "ssh_config"
            known_hosts = work / "known_hosts"
            known_hosts.touch()
            config.write_text(
                f"Host private-bastion\n  HostName 127.0.0.1\n  Port {port}\n  User fixture\n"
                f"  IdentityFile \"{work / 'client_key'}\"\n  IdentitiesOnly yes\n"
                f"  UserKnownHostsFile \"{known_hosts}\"\n  GlobalKnownHostsFile none\n",
                encoding="utf-8",
            )
            user, secret = "private-inspector", uuid.uuid4().hex
            sentinel_user, sentinel_secret = "private-monitor", uuid.uuid4().hex
            for target in (6379, 6380, 7000, 7001, 7002):
                assert redis(target, "ACL", "SETUSER", user, "on", ">" + secret, "~*", "+role", "+select",
                             "+cluster|slots", "+info", "+scan", "+memory|usage", "+type", "+ttl", "+getrange") == "OK"
            assert redis(26379, "ACL", "SETUSER", sentinel_user, "on", ">" + sentinel_secret,
                         "+sentinel|get-master-addr-by-name") == "OK"
            assert redis(6379, "-n", "2", "SET", "tunnel:example", '{"path":"bastion"}') == "OK"
            assert redis(6380, "SET", "tunnel:tls", "pem") == "OK"
            for epoch, (first, last) in enumerate(((0, 5460), (5461, 10922), (10923, 16383)), 1):
                assert redis(6999 + epoch, "CLUSTER", "SET-CONFIG-EPOCH", str(epoch)) == "OK"
                assert redis(6999 + epoch, "CLUSTER", "ADDSLOTSRANGE", str(first), str(last)) == "OK"
            for source, target in ((7000, 7001), (7000, 7002), (7001, 7002)):
                assert redis(source, "CLUSTER", "MEET", "127.0.0.1", str(target)) == "OK"
            ready(lambda: all("cluster_state:ok" in redis(target, "CLUSTER", "INFO") for target in range(7000, 7003)))
            for start, end, target in ((0, 5460, 7000), (5461, 10922, 7001), (10923, 16383, 7002)):
                slot = lambda tag: binascii.crc_hqx(str(tag).encode(), 0) % 16384
                tag = next(number for number in range(100) if start <= slot(number) <= end)
                assert redis(target, "SET", f"tunnel:{{{tag}}}", "cluster") == "OK"

            env = {
                **os.environ, "TERM": "xterm-256color", "REDIS_TUI_CONFIG_DIR": str(work / "profiles"),
                "SSH_SMOKE_REDIS_PASSWORD": secret, "SSH_SMOKE_SENTINEL_PASSWORD": sentinel_secret,
            }
            ssh = ["--ssh-host", "private-bastion", "--ssh-config", str(config)]

            def report(*fields):
                return subprocess.run(
                    [binary, *fields, "--report", "--password-env", "SSH_SMOKE_REDIS_PASSWORD", "--prefix", "tunnel:"],
                    env=env, stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=25,
                )

            plain = ["--url", "redis://127.0.0.1:6379/2", "--user", user]
            unknown = report(*plain, *ssh)
            assert unknown.returncode == 1 and not unknown.stdout and "Host key verification failed" in unknown.stderr, unknown.stderr
            unknown_no_password = subprocess.run([binary, "--url", "redis://127.0.0.1:6379", *ssh, "--report"],
                                                 env=env, text=True, capture_output=True, timeout=12)
            assert unknown_no_password.returncode == 1 and "Host key verification failed" in unknown_no_password.stderr
            host_key = (work / "host_key.pub").read_text().split()
            known_hosts.write_text(f"[127.0.0.1]:{port} {host_key[0]} {host_key[1]}\n", encoding="ascii")

            def snapshot(*fields):
                result = report(*fields)
                assert result.returncode == 0, result.stderr
                assert not any(term in result.stdout for term in (secret, sentinel_secret, "private-bastion", str(config),
                               user, sentinel_user, "tunnel:", "127.0.0.1", "ssh-discovery"))
                view = json.loads(result.stdout)
                assert view["connection"]["ssh_tunnel"] and not view["has_gaps"]
                return view

            data = snapshot(*plain, *ssh)
            assert data["connection"]["db"] == 2 and data["sampling"]["scope"][0]["measured"] == 1
            tls = ["--url", "rediss://127.0.0.1:6380", "--user", user, "--ca-cert", str(work / "ca.crt"),
                   "--tls-client-cert", str(work / "client.crt"), "--tls-client-key", str(work / "client.key")]
            mutual = snapshot(*tls, *ssh, "--tls-name", "redis.tui-test.invalid")
            assert mutual["connection"]["client_certificate_configured"]
            assert mutual["sampling"]["scope"][0]["measured"] == 1
            bad_name = report(*tls, *ssh, "--tls-name", "unrelated-name.invalid")
            assert bad_name.returncode == 1 and "not valid for name" in bad_name.stderr and not bad_name.stdout, bad_name.stderr
            print("PASS OpenSSH host-key verification and Redis mutual TLS through the tunnel", flush=True)

            cluster = snapshot("--url", "redis://127.0.0.1:7000", "--user", user, *ssh)
            assert cluster["connection"]["routable_slots"] == 16384
            assert [node["measured"] for node in cluster["sampling"]["scope"]] == [1, 1, 1]
            sentinel_path = work / "sentinel.json"
            sentinel_path.write_text(json.dumps({"service": "ssh-discovery", "endpoints": ["redis://127.0.0.1:26379"],
                                                 "username": sentinel_user}), encoding="utf-8")
            sentinel = snapshot(*plain, *ssh, "--sentinel-config", str(sentinel_path),
                                "--sentinel-password-env", "SSH_SMOKE_SENTINEL_PASSWORD")
            assert sentinel["connection"]["mode"] == "sentinel" and sentinel["sampling"]["scope"][0]["measured"] == 1
            print("PASS Cluster nodes and Sentinel discovery use the same bastion", flush=True)

            with spawn(binary, [*plain, *ssh, "--askpass"], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "DB 2", "SSH", "按 Enter 开始采样")
                child.send("g")
                read_screen(child, "输入完整 Key")
                child.send("tunnel:example\r")
                read_screen(child, "Key 详情", "JSON 预览", "bastion")
                child.send("S")
                read_screen(child, "保存连接名称")
                child.send("ssh-fixture\r")
                read_screen(child, "已保存连接 ssh-fixture")
                stop(child)
            saved = next((work / "profiles").glob("*.connection")).read_text()
            assert saved.startswith("redis-tui-connection-v3\n") and "private-bastion" in saved and secret not in saved
            assert snapshot("--profile", "ssh-fixture")["connection"]["db"] == 2
            print("PASS password-free SSH profile preserves the selected database and bastion settings", flush=True)
    finally:
        subprocess.run(["docker", "rm", "-f", name], capture_output=True, timeout=15)
        subprocess.run(["docker", "image", "rm", image], capture_output=True, check=True, timeout=20)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: python3 ssh_smoke.py /path/to/redis-tui-rust")
    main(Path(sys.argv[1]).resolve())
