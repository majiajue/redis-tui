#!/usr/bin/env python3
"""Run full sync, concurrent writes, fence validation and deletion on disposable clusters."""

from contextlib import contextmanager
from pathlib import Path
from signal import SIGINT
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid

from terminal_fixture import read_screen, run, spawn, stop

PORTS = (17100, 17101, 17102)
ENGINE = "ghcr.io/tair-opensource/redisshake@sha256:72540833ee37c05c63d45f8ccb6122bc83f067442ea1e934d1793b6dedec4e2e"


def wait(check, describe, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.2)
    raise AssertionError(describe)


@contextmanager
def cluster(name, network):
    start = """
ip=$(hostname -i)
for port in "$@"; do
  mkdir -p "/tmp/redis-$port"
  redis-server --port "$port" --protected-mode no --cluster-enabled yes \
    --dir "/tmp/redis-$port" --cluster-config-file nodes.conf --cluster-announce-ip "$ip" \
    --cluster-announce-port "$port" --save '' --appendonly no --daemonize yes || exit 1
done
exec tail -f /dev/null
"""
    published = [arg for port in PORTS for arg in ("-p", f"127.0.0.1::{port}")]
    run("docker", "run", "-d", "--rm", "--name", name, "--network", network,
        *published, "redis:7.4-alpine", "sh", "-c", start, "redis", *map(str, PORTS))

    def redis(*args, port=PORTS[0]):
        return run("docker", "exec", name, "redis-cli", "--raw", "-c", "-e", "-p", str(port), *args)

    try:
        def online():
            try:
                return all(redis("PING", port=port) == "PONG" for port in PORTS)
            except subprocess.CalledProcessError:
                return False

        wait(online, "Redis did not start")
        ip = run("docker", "exec", name, "hostname", "-i")
        run("docker", "exec", name, "redis-cli", "--cluster", "create",
            *(f"{ip}:{port}" for port in PORTS), "--cluster-yes")
        wait(lambda: all("cluster_state:ok" in redis("CLUSTER", "INFO", port=port) for port in PORTS),
             "Redis Cluster failed to converge")
        hosts = {port: run("docker", "port", name, f"{port}/tcp").rsplit(":", 1)[-1]
                 for port in PORTS}
        yield redis, ip, hosts
    finally:
        run("docker", "rm", "-f", name)


def profile(root, name, mapping, user=""):
    _, ip, hosts = mapping
    routes = root / f"{name}.map"
    routes.write_text("".join(f"{ip}:{port} 127.0.0.1:{hosts[port]}\n" for port in PORTS))
    fields = ["redis-tui-connection-v1", name, "127.0.0.1", hosts[PORTS[0]], user, "0", "", ""]
    (root / f"p-{name.encode().hex()}.connection").write_text("\n".join(fields) + "\n")
    return routes


def only_clusters_running(network):
    names = run("docker", "ps", "--filter", f"network={network}", "--format", "{{.Names}}")
    return set(names.splitlines()) == {f"{network}-src", f"{network}-dst"}


def check_migration(binary, root, network, source, target, env):
    signal = root / "write-fence"
    password = "${NOT_AN_ENV_VAR}" + uuid.uuid4().hex
    env = {**env, "MIGRATION_SOURCE_SECRET": password}
    for port in PORTS:
        assert source("ACL", "SETUSER", "migrate-reader", "on", ">" + password, "~*",
                      "+ping", "+info", "+cluster|slots", "+cluster|nodes", "+cluster|myid",
                      "+dbsize", "+memory|usage", "+dump", "+pexpiretime", "+multi",
                      "+exec", "+scan", "+psync", "+replconf", "+type", "+ttl",
                      "+strlen", "+getrange", port=port) == "OK"
    original = [binary, "--profile", "source", "--cluster-map", root / "source.map"]
    args = [*original, "--user", "migrate-reader", "--password-env", "MIGRATION_SOURCE_SECRET",
            "--target-cluster-map", root / "target.map", "--migrate-cluster"]
    source("SET", "unchanged", "only-source-before-sync")
    source("SET", "incremented", "1")
    source("SET", "obsolete", "to-delete")
    source("HSET", "hash:payload", "field", "initial")
    source("SET", "retimed", "ttl", "PX", "120000")

    def preview(target_name="target"):
        return subprocess.run([*args, "--target-profile", target_name],
                              env=env, text=True, capture_output=True, timeout=20)

    trial = preview()
    assert trial.returncode == 0, trial.stderr
    assert json.loads(trial.stdout)["status"] == "preflight"
    assert target("DBSIZE") == "0"
    same = subprocess.run(
        [*original, "--target-profile", "source", "--target-cluster-map", root / "source.map",
         "--migrate-cluster"], env=env, text=True, capture_output=True, timeout=20,
    )
    assert same.returncode != 0 and "同一集群" in same.stderr
    target("SET", "outside-migration", "must-not-touch")
    assert preview().returncode != 0
    assert target("GET", "outside-migration") == "must-not-touch"
    target("DEL", "outside-migration")

    migration = [*args, "--target-profile", "target", "--apply-migration", "--migration-network", network,
                 "--cutover-signal", signal, "--migration-seconds", "100"]

    def run_migration(mismatch, *, interrupt=False):
        for port in PORTS:
            assert target("FLUSHDB", port=port) == "OK"
        with (root / "migration.log").open("w+") as log:
            with subprocess.Popen(migration, env=env, stdout=subprocess.PIPE, stderr=log, text=True) as job:
                try:
                    def live():
                        transcript = (root / "migration.log").read_text()
                        if job.poll() is not None:
                            raise AssertionError((job.returncode, transcript, job.stdout.read()))
                        return "migration_phase=awaiting_write_fence" in transcript

                    wait(live, "RedisShake did not complete the full sync", 50)
                    assert target("GET", "unchanged") == "only-source-before-sync"
                    if interrupt:
                        job.kill()
                        job.communicate(timeout=5)

                        wait(lambda: only_clusters_running(network), "Writer remained after client termination")
                        return
                    assert source("INCR", "incremented") == ("3" if mismatch else "2")
                    assert source("HSET", "hash:payload", "field", "changed") == "0"
                    assert source("DEL", "obsolete") == ("0" if mismatch else "1")
                    assert source("SET", "new-during-sync", "replicated") == "OK"
                    assert source("PEXPIRE", "retimed", "90000") == "1"
                    wait(lambda: target("GET", "incremented") == ("3" if mismatch else "2")
                         and target("GET", "new-during-sync") == "replicated", "Incremental writes did not arrive")
                    if mismatch:
                        target("SET", "unchanged", "tampered-in-target")
                    signal.write_text("WRITES FENCED\n")
                    report, _ = job.communicate(timeout=40)
                    assert job.returncode == (2 if mismatch else 0), (
                        report, (root / "migration.log").read_text()
                    )
                    assert "only-source-before-sync" not in report
                    assert password not in report
                    result = json.loads(report)
                    assert result["ready_to_cut_over"] is not mismatch, result
                    if mismatch:
                        assert result["status"] == "blocked" and "差异" in result["reason"], result
                    else:
                        assert result["verified_scan_entries"] >= 5, result
                        assert len(result["source_offsets"]) == 3, result
                        assert all(row["forwarded"] >= row["required"] for row in result["source_offsets"]), result
                    assert source("GET", "unchanged") == "only-source-before-sync"
                finally:
                    signal.unlink(missing_ok=True)
                    if job.poll() is None:
                        job.send_signal(SIGINT)
                        job.communicate(timeout=20)

    run_migration(False)
    assert target("EXISTS", "obsolete") == "0"
    assert target("HGET", "hash:payload", "field") == "changed"
    assert abs(int(target("PEXPIRETIME", "retimed")) - int(source("PEXPIRETIME", "retimed"))) <= 1000
    run_migration(True)
    run_migration(False, interrupt=True)
    print("PASS terminating the migration client also stops its writer", flush=True)
    print("PASS full and incremental sync between two Redis Clusters, source retained, and divergent target blocks cutover", flush=True)
    return password


def migration_screen(child, *phrases):
    # Full sync and draining can outlast the normal eight-second keyboard timeout.
    deadline = time.monotonic() + 50
    while True:
        try:
            return read_screen(child, *phrases)
        except AssertionError:
            if time.monotonic() >= deadline:
                raise


def check_tui_migration(binary, root, network, mapping, target, env, password):
    source = mapping[0]
    routes = profile(root, "source", mapping, user="migrate-reader")

    def paste(value):
        return f"\x1b[200~{value}\x1b[201~"

    for case in ("cancel", "pass", "mismatch"):
        for port in PORTS:
            assert target("FLUSHDB", port=port) == "OK"
        with spawn(binary, ["--connection-form"], env, dimensions=(25, 80)) as child:
            read_screen(child, "命名连接", "F10")
            child.send("\x1b[21~")
            read_screen(child, "跨集群在线迁移", "源集群", "source")
            child.send("\r")
            read_screen(child, "目标集群", "target")
            child.send("\r")
            read_screen(child, "Docker")
            child.send("\t".join([paste(network), paste(password), "", paste(routes),
                                  paste(root / "target.map")]) + "\r")
            read_screen(child, "预检通过", "MIGRATE")
            child.send("NO\r")
            read_screen(child, "MIGRATE")
            assert only_clusters_running(network)
            assert all(target("DBSIZE", port=port) == "0" for port in PORTS)
            child.send("\x15MIGRATE\r")
            migration_screen(child, "全量进度", "3/3 主分片完成", "当前状态 等待停写", "增量积压")
            assert target("GET", "unchanged") == "only-source-before-sync"
            if case == "cancel":
                child.send("\x1b")
                read_screen(child, "STOP")
                child.send("STOP\r")
                migration_screen(child, "已停止")
            else:
                child.send("v")
                read_screen(child, "WRITES FENCED")
                child.send("NO\r")
                read_screen(child, "WRITES FENCED")
                assert source("SET", "during-tui", case) == "OK"
                wait(lambda: target("GET", "during-tui") == case,
                     "Incorrect fence confirmation stopped incremental sync")
                if case == "mismatch":
                    target("SET", "during-tui", "unexpected-target-change")
                child.send("\x15WRITES FENCED\r")
                if case == "mismatch":
                    view = migration_screen(child, "禁止切流", "值差异")
                    assert "校验通过" not in view and "手动切流" not in view
                    assert "unexpected-target-change" not in child.received
                else:
                    migration_screen(child, "校验通过", "数量一致", "手动切流")
                    assert target("GET", "during-tui") == case
                assert source("GET", "during-tui") == case
            assert only_clusters_running(network)
            assert password not in child.received and "only-source-before-sync" not in child.received
            child.send("\x1b")
            read_screen(child, "命名连接", "F10")
            stop(child)
    assert all(password not in file.read_text() for file in root.glob("*.connection"))
    print("PASS 80x25 TUI profile selection, cancellation, live writes, validation and blocked cutover", flush=True)


def check_delete(binary, root, mapping, env, read_only_password):
    redis, _, _ = mapping
    redis("SET", "delete-only-this-key", "value")
    redis("SET", "keep-neighbor", "safe")
    args = ["--profile", "source", "--cluster-map", str(root / "source.map")]
    with spawn(binary, [*args, "--user", "migrate-reader", "--askpass"], env) as child:
        child.expect_exact("Redis 密码")
        child.send(read_only_password + "\r")
        read_screen(child, "大 Key 排行")
        child.send("gdelete-only-this-key\r")
        read_screen(child, "Key 详情", "delete-only-this-key")
        child.send("xDELETE\r")
        read_screen(child, "Redis 拒绝删除")
        stop(child)
    assert redis("EXISTS", "delete-only-this-key") == "1"
    with spawn(binary, args, env) as child:
        read_screen(child, "大 Key 排行")
        child.send("gdelete-only-this-key\r")
        read_screen(child, "Key 详情", "delete-only-this-key")
        child.send("x")
        read_screen(child, "输入 DELETE 确认")
        child.send("\x1b")
        read_screen(child, "Key 详情")
        assert redis("EXISTS", "delete-only-this-key") == "1"
        child.send("xNO\r")
        read_screen(child, "未删除 Key")
        assert redis("EXISTS", "delete-only-this-key") == "1"
        child.send("xDELETE\r")
        read_screen(child, "已删除 Key")
        stop(child)
    assert redis("EXISTS", "delete-only-this-key") == "0"
    assert redis("GET", "keep-neighbor") == "safe"
    print("PASS Key deletion honors ACLs and confirmation, cancels safely, and preserves adjacent Keys", flush=True)


def check_standalone_delete(binary, network, env):
    name = f"{network}-standalone"
    run("docker", "run", "-d", "--rm", "--name", name, "--network", network,
        "-p", "127.0.0.1::6379", "redis:7.4-alpine")
    try:
        def redis(db, *args):
            return run("docker", "exec", name, "redis-cli", "--raw", "-e", "-n", str(db), *args)

        def online():
            try:
                return redis(0, "PING") == "PONG"
            except subprocess.CalledProcessError:
                return False

        wait(online, "Standalone Redis did not start")
        address = run("docker", "port", name, "6379/tcp")
        redis(0, "SET", "same-key", "keep-db-zero")
        redis(1, "SET", "same-key", "remove-db-one")
        with spawn(binary, ["--url", f"redis://{address}/1"], env) as child:
            read_screen(child, "大 Key 排行")
            child.send("gsame-key\r")
            read_screen(child, "Key 详情", "remove-db-one")
            child.send("xDELETE\r")
            read_screen(child, "已删除 Key")
            stop(child)
        assert redis(0, "GET", "same-key") == "keep-db-zero"
        assert redis(1, "EXISTS", "same-key") == "0"
        print("PASS standalone deletion only affects the selected logical DB", flush=True)
    finally:
        run("docker", "rm", "-f", name)


def main(binary):
    run("docker", "image", "inspect", ENGINE)
    network = "redis-tui-migration-" + uuid.uuid4().hex[:8]
    run("docker", "network", "create", network)
    try:
        with (cluster(f"{network}-src", network) as source,
              cluster(f"{network}-dst", network) as target,
              tempfile.TemporaryDirectory(prefix="redis-tui-migration-test-") as directory):
            root = Path(directory)
            profile(root, "source", source)
            profile(root, "target", target)
            env = {**os.environ, "TERM": "xterm-256color", "REDIS_TUI_CONFIG_DIR": directory}
            read_only_password = check_migration(binary, root, network, source[0], target[0], env)
            check_delete(binary, root, source, env, read_only_password)
            check_tui_migration(binary, root, network, source, target[0], env, read_only_password)
            check_standalone_delete(binary, network, env)
    finally:
        run("docker", "network", "rm", network)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
