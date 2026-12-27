#!/usr/bin/env python3
"""Exercise named TLS verification and an ACL connection against disposable Redis."""

import argparse
import os
import subprocess
import tempfile
import time
import uuid
from pathlib import Path

from terminal_fixture import read_screen, run, spawn, stop


def make_certificates(work):
    run(
        "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-days", "1", "-subj", "/CN=Redis TUI Test CA",
        "-keyout", "ca.key", "-out", "ca.crt", cwd=work,
    )
    run(
        "openssl", "req", "-newkey", "rsa:2048", "-nodes",
        "-subj", "/CN=redis.tui-test.invalid", "-keyout", "server.key",
        "-out", "server.csr", cwd=work,
    )
    (work / "server.ext").write_text(
        "subjectAltName=DNS:redis.tui-test.invalid\nextendedKeyUsage=serverAuth\n"
    )
    run(
        "openssl", "x509", "-req", "-in", "server.csr", "-CA", "ca.crt",
        "-CAkey", "ca.key", "-CAcreateserial", "-days", "1",
        "-extfile", "server.ext", "-out", "server.crt", cwd=work,
    )


def make_client_certificate(work, name, authority=None):
    authority = authority or Path(".")
    run(
        "openssl", "req", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={name}",
        "-keyout", f"{name}.key", "-out", f"{name}.csr", cwd=work,
    )
    (work / f"{name}.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=clientAuth\n"
    )
    run(
        "openssl", "x509", "-req", "-in", f"{name}.csr", "-CA", str(authority / "ca.crt"),
        "-CAkey", str(authority / "ca.key"), "-CAcreateserial", "-days", "1",
        "-extfile", f"{name}.ext", "-out", f"{name}.crt", cwd=work,
    )


def main(binary, arch, mapped_cluster):
    name = "redis-tui-tls-" + uuid.uuid4().hex[:8]
    with tempfile.TemporaryDirectory(prefix="redis-tui-tls-") as directory:
        work = Path(directory)
        cluster_args = [
            "--cluster-enabled", "yes", "--cluster-config-file", "tls-nodes.conf",
            "--tls-cluster", "yes", "--cluster-announce-tls-port", "6380",
            "--cluster-announce-hostname", "redis.tui-test.invalid",
            "--cluster-preferred-endpoint-type", "hostname",
        ] if mapped_cluster else []
        make_certificates(work)

        run(
            "docker", "run", "-d", "--rm", "--name", name,
            "-p", "127.0.0.1::6380", "-v", f"{work}:/tls:ro", "--user", "0",
            # Read the host's private fixture directory without the image entrypoint changing UID.
            "--entrypoint", "redis-server", "redis:7.4-alpine", "--port", "0", "--tls-port", "6380",
            "--tls-cert-file", "/tls/server.crt", "--tls-key-file", "/tls/server.key",
            "--tls-ca-cert-file", "/tls/ca.crt", "--tls-auth-clients", "no",
            "--save", "", "--appendonly", "no", *cluster_args,
        )
        try:
            def redis(*arguments):
                return run(
                    "docker", "exec", name, "redis-cli", "--tls", "--cacert", "/tls/ca.crt",
                    "-p", "6380", "--raw", "-e", *arguments,
                )

            for _ in range(30):
                try:
                    if redis("PING") == "PONG":
                        break
                except subprocess.CalledProcessError:
                    pass
                time.sleep(0.2)
            else:
                raise AssertionError("TLS Redis failed to start")

            if mapped_cluster:
                assert redis("CLUSTER", "ADDSLOTSRANGE", "0", "16383") == "OK"
                for _ in range(30):
                    if "cluster_state:ok" in redis("CLUSTER", "INFO"):
                        break
                    time.sleep(0.2)
                else:
                    raise AssertionError("TLS cluster failed to assign its slots")
                assert "redis.tui-test.invalid" in redis("CLUSTER", "SLOTS")

            secret = uuid.uuid4().hex
            key = "tls:example"
            assert redis("SET", key, "fixture") == "OK"
            assert redis(
                "ACL", "SETUSER", "tls-reader", "on", ">" + secret, "~*",
                "+cluster|slots", "+scan", "+memory|usage",
            ) == "OK"
            port = run("docker", "port", name, "6380/tcp").rsplit(":", 1)[-1]
            env = {**os.environ, "TERM": "xterm-256color", "REDIS_TUI_CONFIG_DIR": str(work / "profiles")}
            args = [
                "--url", f"rediss://127.0.0.1:{port}", "--ca-cert", str(work / "ca.crt"),
                "--user", "tls-reader", "--askpass", "--prefix", "tls:",
            ]
            launcher, prefix = ("/usr/bin/arch", ["-" + arch, str(binary)]) if arch else (binary, [])
            if mapped_cluster:
                mapping = work / "mapping.txt"
                mapping.write_text(f"redis.tui-test.invalid:6380 127.0.0.1:{port}\n")
                correct = ["--cluster-map", str(mapping)]
                wrong = work / "wrong.txt"
                wrong.write_text(f"wrong.tui-test.invalid:6380 127.0.0.1:{port}\n")
                incorrect = ["--cluster-map", str(wrong)]
            else:
                correct = ["--tls-name", "redis.tui-test.invalid"]
                incorrect = ["--tls-name", "wrong.tui-test.invalid"]

            with spawn(launcher, [*prefix, *args, *correct], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "集群" if mapped_cluster else "单机", "按 Enter 开始采样")
                child.send("\r")
                read_screen(child, "大 Key 排行", key)
                stop(child)
            with spawn(launcher, [*prefix, *args, *incorrect], env) as child:
                child.expect_exact("Redis 密码")
                child.send(secret + "\r")
                read_screen(child, "连接 Redis 失败", "not valid for name")
                stop(child, "\x1b")
            mode = "mapped cluster" if mapped_cluster else "standalone"
            print(f"PASS TLS {arch or 'native'} {mode}: custom CA, ACL login, prefix sampling and certificate name rejection", flush=True)
        finally:
            run("docker", "rm", "-f", name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--macos-arch", choices=("arm64", "x86_64"))
    parser.add_argument("--mapped-cluster", action="store_true")
    options = parser.parse_args()
    main(options.binary.resolve(), options.macos_arch, options.mapped_cluster)
