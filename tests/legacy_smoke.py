#!/usr/bin/env python3
"""Check the Windows ZIP and exercise the Bash and PowerShell entry points."""

import os
import re
import socketserver
import subprocess
import tempfile
import threading
import uuid
from contextlib import contextmanager
from pathlib import Path
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
USAGE = "1\ndemo:order:1001\n\n6\n1\n1\ndemo:order:1001\n\n"
RANKING = "3\n4\n1\ndemo:order:\n10\n2\ns\nq\n0\n0\n"


def check_windows_zip():
    with ZipFile(ROOT / "redis-tui-powershell.zip") as archive:
        assert sorted(archive.namelist()) == ["redis-tui.cmd", "redis-tui.ps1"]
        assert archive.testzip() is None
        for name in archive.namelist():
            packed = archive.read(name)
            assert packed == (ROOT / "powershell" / name).read_bytes(), f"Stale ZIP entry: {name}"
            if name.endswith(".ps1"):
                assert packed.startswith(b"\xef\xbb\xbf"), "PowerShell 5.1 needs the UTF-8 BOM"
                assert b"\n" not in packed.replace(b"\r\n", b""), "PowerShell source must use CRLF"


def run_client(args, *, cwd, env, inputs, timeout=60):
    result = subprocess.run(
        args, cwd=cwd, env=env, input=inputs.encode("ascii"),
        capture_output=True, timeout=timeout,
    )
    transcript = result.stdout.decode("utf-8", errors="replace")
    assert result.returncode == 0, transcript + result.stderr.decode("utf-8", errors="replace")
    for status in ("ready", "archived"):
        assert re.search(r'"status"\s*:\s*"' + status + r'"', transcript), transcript
    return transcript


def exercise_docker():
    project = "redis-tui-legacy-" + uuid.uuid4().hex[:12]
    compose = ["docker", "compose", "--project-name", project, "-f", "compose.demo.yml", "--profile", "powershell"]
    env = {**os.environ, "REDIS_TUI_DEMO_PORT": "0", "NO_COLOR": "1"}
    try:
        subprocess.run([*compose, "build", "tui", "powershell"], cwd=ROOT, env=env, check=True, timeout=300)
        for service in ("tui", "powershell"):
            transcript = run_client(
                [*compose, "run", "--rm", "-T", "-e", "TERM=dumb", "-e", "NO_COLOR=1", service],
                cwd=ROOT, env=env, inputs=USAGE + RANKING,
            )
            for expected in ("大 Key 排行 · Top 2", "采样范围 · 各主节点", "采样 1 · 已测量 1"):
                assert expected in transcript, transcript
            print(f"PASS {service} against Redis: JSON on DB 0 and DB 1, prefix ranking and sampling scope", flush=True)
    finally:
        subprocess.run([*compose, "down", "--rmi", "local", "--volumes"], cwd=ROOT, env=env, check=True, timeout=60)


class ReadOnlyRedisFixture(socketserver.StreamRequestHandler):
    """Minimal RESP2 responses for exercising the native Windows launcher."""

    def handle(self):
        database = 0
        self.request.settimeout(20)
        while header := self.rfile.readline():
            assert header.startswith(b"*"), header
            parts = []
            for _ in range(int(header[1:])):
                length = self.rfile.readline()
                assert length.startswith(b"$"), length
                parts.append(self.rfile.read(int(length[1:])))
                assert self.rfile.read(2) == b"\r\n"
            command, *arguments = parts
            self.server.observed.append((database, command, arguments))
            if command == b"SELECT" and arguments == [b"1"]:
                database = 1
                self.wfile.write(b"+OK\r\n")
                continue
            value = b'{"status":"archived"}' if database else b'{"status":"ready"}'
            stream = b"demo:stream:alerts"
            if stream in arguments:
                group = b"package-workers"
                stream_reply = {
                    (b"TYPE", stream): b"stream",
                    (b"XRANGE", stream): [[b"1-0", [b"status", b"queued"]]],
                    (b"XPENDING", stream): [[b"1-0", b"consumer", 7, 1]],
                    (b"XINFO", b"STREAM"): [b"groups", 1],
                    (b"XINFO", b"GROUPS"): [[b"name", group, b"consumers", 1, b"pending", 1, b"lag", 0]],
                }.get((command, arguments[0]))
                if stream_reply is not None:
                    self.wfile.write(self.resp(stream_reply))
                    continue
            replies = {
                b"PING": b"+PONG\r\n",
                b"INFO": self.bulk(b"redis_mode:standalone\r\n"),
                b"CLUSTER": b"-ERR This instance has cluster support disabled\r\n",
                b"SCAN": b"*2\r\n$1\r\n0\r\n*1\r\n" + self.bulk(b"demo:order:1001"),
                b"TYPE": b"+string\r\n",
                b"TTL": b":-1\r\n",
                b"PTTL": b":-1\r\n",
                b"MEMORY": b":80\r\n",
                b"STRLEN": f":{len(value)}\r\n".encode("ascii"),
                b"GETRANGE": self.bulk(value),
            }
            self.wfile.write(replies.get(command, b"-ERR unsupported fixture command\r\n"))

    @staticmethod
    def bulk(value):
        return f"${len(value)}\r\n".encode("ascii") + value + b"\r\n"

    @classmethod
    def resp(cls, value):
        if isinstance(value, int):
            return f":{value}\r\n".encode("ascii")
        if isinstance(value, list):
            return f"*{len(value)}\r\n".encode("ascii") + b"".join(cls.resp(item) for item in value)
        return cls.bulk(value)


class RedisFixtureServer(socketserver.ThreadingTCPServer):
    def __init__(self, tls_context=None):
        self.observed = []
        self.client_certificates = []
        self.tls_context = tls_context
        super().__init__(("127.0.0.1", 0), ReadOnlyRedisFixture)

    def get_request(self):
        connection, address = super().get_request()
        if self.tls_context is None:
            return connection, address
        try:
            connection.settimeout(5)
            connection = self.tls_context.wrap_socket(connection, server_side=True)
            self.client_certificates.append(connection.getpeercert(binary_form=True))
            return connection, address
        except OSError:
            connection.close()
            raise


@contextmanager
def redis_fixture(tls_context=None):
    with RedisFixtureServer(tls_context) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()


def exercise_windows():
    with (
        tempfile.TemporaryDirectory(prefix="redis-tui-windows-") as directory,
        ZipFile(ROOT / "redis-tui-powershell.zip") as archive,
        redis_fixture() as server,
    ):
        archive.extractall(directory)
        environment = {**os.environ, "NO_COLOR": "1", "REDIS_TUI_CONFIG_DIR": str(Path(directory) / "profiles")}
        run_client(
            ["cmd.exe", "/d", "/c", "redis-tui.cmd", "127.0.0.1", str(server.server_address[1])],
            cwd=directory, env=environment, inputs=USAGE + "0\n",
        )
        reads = [(db, args) for db, command, args in server.observed if command == b"GETRANGE"]
        assert reads == [(db, [b"demo:order:1001", b"0", b"65535"]) for db in (0, 1)], reads
        assert {command for _, command, _ in server.observed} <= {
            b"PING", b"INFO", b"TYPE", b"TTL", b"MEMORY", b"STRLEN", b"GETRANGE", b"SELECT",
        }
        print("PASS extracted Windows PowerShell launcher: RESP handshake, DB selection, and bounded JSON preview")


if __name__ == "__main__":
    check_windows_zip()
    print("PASS Windows ZIP matches the two source files, including the script's BOM and CRLF", flush=True)
    if os.name == "nt":
        exercise_windows()
    else:
        exercise_docker()
