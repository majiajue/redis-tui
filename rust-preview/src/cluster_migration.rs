use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::{Child, ChildStdin, Command},
    time::{Instant, sleep, timeout},
};

use crate::{
    cluster_copy::{MAX_BYTES, Side, cluster_ids, primary_socket},
    cluster_map::Endpoint,
    incident::write_report_json,
    profiles::Login,
    redis_scan::{REQUEST_LIMIT, Topology, connection_info},
    ssh_transport::RedisConnection,
};

const ENGINE: &str = "ghcr.io/tair-opensource/redisshake@sha256:72540833ee37c05c63d45f8ccb6122bc83f067442ea1e934d1793b6dedec4e2e";
const STATUS_PORT: u16 = 48173;
const POLL: Duration = Duration::from_secs(1);
const MAX_STATUS_BYTES: u64 = 512 * 1024;
const MAX_VERIFY_KEYS: u64 = 100_000;
const TTL_TOLERANCE_MS: u64 = 1_000;
const TARGET_QPS_PER_PRIMARY: usize = 2_000;

pub(crate) struct Options {
    pub apply: bool,
    pub network: Option<String>,
    pub cutover_signal: Option<PathBuf>,
    pub deadline: Duration,
}

// EOF or a missing heartbeat stops the writer even when the host process
// cannot run its cleanup. Passwords travel through stdin into tmpfs.
const SUPERVISOR: &str = r#"
set -eu
umask 077
while IFS= read -r -t 60 line; do
    if [ "$line" = END ]; then
        /app/redis-shake /control/migration.toml </dev/null &
        worker=$!
        while read -r -t 15 tick && kill -0 "$worker" 2>/dev/null; do :; done
        kill -KILL "$worker" 2>/dev/null || true
        wait "$worker"
        exit 1
    fi
    printf '%s\n' "$line" >> /control/migration.toml
done
exit 1
"#;

#[derive(Default)]
struct Engine {
    id: String,
    child: Option<Child>,
    port: u16,
}

async fn docker(args: &[&str]) -> Result<String> {
    let output = timeout(
        Duration::from_secs(30),
        Command::new("docker")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Docker 命令超时")?
    .context("无法运行 Docker")?;
    ensure!(
        output.status.success(),
        "Docker 命令失败，请检查 Docker 和迁移镜像"
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn engine_connection(section: &str, login: &Login, address: &str) -> Result<String> {
    let user = (!login.user.is_empty()).then_some(login.user.as_str());
    let info = connection_info(&login.url, user, None)?;
    let quoted = |value: &str| {
        // RedisShake expands environment placeholders before parsing TOML.
        // Escape literal dollars so Redis passwords are passed through unchanged.
        serde_json::to_string(value)
            .map(|value| value.replace('$', r"\u0024").replace('\x7f', r"\u007f"))
    };
    Ok(format!(
        "[{section}]\ncluster = true\naddress = {}\nusername = {}\npassword = {}\ntls = false\n",
        quoted(address)?,
        quoted(info.redis_settings().username().unwrap_or_default())?,
        quoted(&login.password)?,
    ))
}

// Host-side address maps can point to different nodes than Docker DNS.
// Verify each primary from the writer's own network namespace.
async fn probe(
    id: &str,
    login: &Login,
    peer: &crate::redis_scan::ClusterPeer,
    target: bool,
) -> Result<()> {
    let endpoint = Endpoint::parse(peer.address())?;
    ensure!(!endpoint.host.starts_with('-'), "无效的迁移节点地址");
    let expected = peer.id().context("迁移节点缺少 ID")?;
    let mut commands = redis::pipe();
    let mut reply = String::new();
    if !login.password.is_empty() {
        let user = (!login.user.is_empty()).then_some(login.user.as_str());
        let info = connection_info(&login.url, user, None)?;
        commands.cmd("AUTH");
        if let Some(name) = info
            .redis_settings()
            .username()
            .filter(|name| !name.is_empty())
        {
            commands.arg(name);
        }
        commands.arg(&login.password);
        reply.push_str("+OK\r\n");
    }
    commands.cmd("CLUSTER").arg("MYID");
    reply.push('$');
    reply.push_str(&format!("{}\r\n{expected}\r\n", expected.len()));
    if target {
        commands.cmd("DBSIZE");
        reply.push_str(":0\r\n");
    }
    commands.cmd("QUIT");
    reply.push_str("+OK\r\n");
    let mut child = Command::new("docker")
        .args([
            "exec",
            "-i",
            id,
            "nc",
            "-w",
            "4",
            &endpoint.host,
            &endpoint.port.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .context("无法连接迁移探针")?
        .write_all(&commands.get_packed_pipeline())
        .await?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .context("无法读取迁移探针")?
        .take(1024)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        child.wait().await?.success() && bytes == reply.as_bytes(),
        "容器内 Redis 节点身份、权限或目标空库校验失败"
    );
    Ok(())
}

async fn keep_alive(mut input: ChildStdin) -> Result<()> {
    loop {
        sleep(Duration::from_secs(2)).await;
        input.write_all(b"live\n").await.context("迁移容器已断开")?;
    }
}

impl Engine {
    async fn start(
        &mut self,
        network: &str,
        plan: &Plan,
        source: &Login,
        target: &Login,
    ) -> Result<ChildStdin> {
        let work = tempfile::Builder::new()
            .prefix("redis-tui-live-")
            .tempdir()?;
        let cid = work.path().join("container.id");
        let publish = format!("127.0.0.1::{STATUS_PORT}");
        let port = format!("{STATUS_PORT}/tcp");
        let mut child = Command::new("docker")
            .args(["run", "--rm", "-i", "--pull=never", "--cidfile"])
            .arg(&cid)
            .args([
                "--network",
                network,
                "--log-driver",
                "none",
                "--publish",
                &publish,
                "--tmpfs",
                "/control:mode=0700",
                "--entrypoint",
                "/bin/sh",
                ENGINE,
                "-c",
                SUPERVISOR,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("无法运行 Docker")?;
        let mut input = child.stdin.take().context("无法连接迁移容器")?;
        loop {
            ensure!(
                child.try_wait()?.is_none(),
                "无法启动 RedisShake，请检查镜像与私有 Docker 网络"
            );
            if let Ok(id) = std::fs::read_to_string(&cid)
                && id.len() == 64
                && id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                self.id = id;
                if let Ok(address) = docker(&["port", &self.id, &port]).await
                    && let Some(value) = address.strip_prefix("127.0.0.1:")
                {
                    self.port = value.parse()?;
                    break;
                }
            }
            sleep(Duration::from_millis(200)).await;
        }
        self.child = Some(child);
        for (login, side, is_target) in
            [(source, &plan.source, false), (target, &plan.target, true)]
        {
            let checks = side
                .peers()
                .iter()
                .filter(|p| p.primary)
                .map(|peer| probe(&self.id, login, peer, is_target));
            stream::iter(checks)
                .buffer_unordered(6)
                .try_collect::<Vec<_>>()
                .await?;
        }
        let reader = engine_connection("sync_reader", source, &plan.source.nodes[0].label)?;
        let writer = engine_connection("redis_writer", target, &plan.target.nodes[0].label)?;
        let config = format!(
            "{reader}sync_rdb = true\nsync_aof = true\nprefer_replica = false\n\n{writer}off_reply = false\n\n\
             [advanced]\ndir = \"/tmp/redis-tui-sync\"\nstatus_port = {STATUS_PORT}\n\
             empty_db_before_sync = false\nrdb_restore_command_behavior = \"panic\"\n\
             target_redis_max_qps = {TARGET_QPS_PER_PRIMARY}\nEND\n"
        );
        input.write_all(config.as_bytes()).await?;
        Ok(input)
    }

    async fn state(&self) -> Result<EngineState> {
        let read = async {
            let mut socket = TcpStream::connect(("127.0.0.1", self.port)).await?;
            socket
                .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await?;
            let mut response = Vec::new();
            socket
                .take(MAX_STATUS_BYTES + 1)
                .read_to_end(&mut response)
                .await?;
            ensure!(
                response.len() as u64 <= MAX_STATUS_BYTES,
                "RedisShake 状态响应超限"
            );
            ensure!(
                response.starts_with(b"HTTP/1.0 200 ") || response.starts_with(b"HTTP/1.1 200 "),
                "RedisShake 状态请求失败"
            );
            let body = response
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .context("RedisShake 状态响应无效")?;
            serde_json::from_slice(&response[body + 4..]).context("无法解析 RedisShake 状态")
        };
        timeout(REQUEST_LIMIT, read)
            .await
            .context("读取 RedisShake 状态超时")?
    }

    async fn stop(&mut self) -> Result<()> {
        if !self.id.is_empty() {
            docker(&["rm", "-f", &self.id])
                .await
                .context("无法确认复制进程已停止，请检查 Docker 容器并禁止切流")?;
            self.id.clear();
        }
        self.child.take();
        Ok(())
    }
}

#[derive(Deserialize)]
struct EngineState {
    consistent: bool,
    reader: Vec<Reader>,
    writer: Vec<Writer>,
}

#[derive(Deserialize)]
struct Reader {
    address: String,
    status: String,
    aof_sent_offset: i64,
}

#[derive(Deserialize)]
struct Writer {
    unanswered_entries: u64,
    unanswered_bytes: u64,
}

#[derive(Serialize)]
struct Offset {
    shard: String,
    required: i64,
    forwarded: i64,
}

struct Validated {
    scan_entries: u64,
    offsets: Vec<Offset>,
}

#[derive(PartialEq, Eq)]
struct Primary {
    process: String,
    history: String,
    offset: i64,
    keys: u64,
}

type Primaries = BTreeMap<String, Primary>;

impl EngineState {
    fn report_lag(&self, marks: &Primaries) {
        let lag = self
            .reader
            .iter()
            .filter_map(|reader| {
                marks
                    .get(&reader.address)
                    .map(|primary| primary.offset.saturating_sub(reader.aof_sent_offset).max(0))
            })
            .fold(0, i64::saturating_add);
        let pending = self
            .writer
            .iter()
            .map(|writer| writer.unanswered_entries)
            .fold(0, u64::saturating_add);
        eprintln!("migration_lag_bytes={lag} pending_target_entries={pending}");
    }

    fn full_sync_complete(&self, marks: &Primaries, writers: usize) -> bool {
        self.reader.len() == marks.len()
            && self.writer.len() == writers
            && marks.keys().all(|address| {
                self.reader
                    .iter()
                    .any(|reader| reader.address == *address && reader.status == "syncing aof")
            })
    }

    fn caught_up(&self, marks: &Primaries, writers: usize) -> bool {
        self.full_sync_complete(marks, writers)
            && self.consistent
            && self
                .writer
                .iter()
                .all(|writer| writer.unanswered_entries == 0 && writer.unanswered_bytes == 0)
            && self.reader.iter().all(|reader| {
                marks
                    .get(&reader.address)
                    .is_some_and(|node| reader.aof_sent_offset >= node.offset)
            })
    }
}

fn progress(phase: &str) {
    eprintln!("migration_phase={phase}");
}

async fn query<T: redis::FromRedisValue>(
    command: &redis::Cmd,
    socket: &mut RedisConnection,
) -> Result<T> {
    timeout(REQUEST_LIMIT, command.query_async(socket))
        .await
        .context("迁移校验 Redis 请求超时")?
        .map_err(|error| {
            anyhow::anyhow!(
                "迁移校验 Redis 请求失败 ({})",
                error.code().unwrap_or("connection")
            )
        })
}

async fn fingerprints(topology: &Topology) -> Result<Primaries> {
    let mut marks = BTreeMap::new();
    for node in &topology.nodes {
        let mut socket = primary_socket(topology, node)
            .await
            .map_err(anyhow::Error::msg)
            .context("无法确认迁移主节点身份")?;
        let replication: String = query(
            redis::cmd("INFO").arg("server").arg("replication"),
            &mut socket,
        )
        .await?;
        let fields: BTreeMap<_, _> = replication
            .lines()
            .filter_map(|line| line.split_once(':'))
            .collect();
        ensure!(
            fields.get("role") == Some(&"master"),
            "迁移节点已不是主节点"
        );
        let process = fields
            .get("run_id")
            .context("主节点缺少运行 ID")?
            .to_string();
        let history = fields
            .get("master_replid")
            .context("主节点缺少复制 ID")?
            .to_string();
        let offset = fields
            .get("master_repl_offset")
            .context("主节点缺少复制偏移")?
            .parse::<i64>()?;
        let keys = query(&redis::cmd("DBSIZE"), &mut socket).await?;
        marks.insert(
            node.label.clone(),
            Primary {
                process,
                history,
                offset,
                keys,
            },
        );
    }
    Ok(marks)
}

fn key_count(marks: &Primaries) -> u64 {
    marks
        .values()
        .map(|node| node.keys)
        .fold(0, u64::saturating_add)
}

fn same_history(old: &Primaries, new: &Primaries) -> bool {
    old.len() == new.len()
        && old.iter().all(|(address, node)| {
            new.get(address)
                .is_some_and(|next| next.history == node.history && next.offset >= node.offset)
        })
}

fn same_processes(old: &Primaries, new: &Primaries) -> bool {
    old.len() == new.len()
        && old.iter().all(|(address, node)| {
            new.get(address)
                .is_some_and(|next| node.process == next.process)
        })
}

struct Plan {
    source: Topology,
    target: Topology,
    source_start: Primaries,
    target_start: Primaries,
}

impl Plan {
    async fn preflight(source: &Login, target: &Login) -> Result<Self> {
        for login in [source, target] {
            ensure!(
                login.url.starts_with("redis://")
                    && login.sentinel_config.is_empty()
                    && login.ssh_host.is_empty(),
                "在线迁移首版使用 Docker 私有网络中的 redis:// 集群直连"
            );
        }
        let (source, target) = tokio::try_join!(source.connect(), target.connect())?;
        ensure!(
            cluster_ids(&source)?.is_disjoint(&cluster_ids(&target)?),
            "源与目标属于同一集群或共享节点"
        );
        ensure!(
            source
                .nodes
                .iter()
                .all(|node| target.nodes.iter().all(|other| node.label != other.label)),
            "迁移容器内的源与目标主节点地址不能重叠"
        );
        let (source_start, target_start) =
            tokio::try_join!(fingerprints(&source), fingerprints(&target))?;
        ensure!(
            key_count(&target_start) == 0,
            "目标集群必须为空且专用于本次迁移"
        );
        ensure!(
            key_count(&source_start) <= MAX_VERIFY_KEYS,
            "源库超过首版的 10 万 Key 校验上限"
        );
        Ok(Self {
            source,
            target,
            source_start,
            target_start,
        })
    }

    async fn marks(&self) -> Result<(Primaries, Primaries)> {
        let (source, target) = tokio::try_join!(
            self.source.refresh(None, None),
            self.target.refresh(None, None)
        )?;
        ensure!(
            self.source.same_routing(&source) && self.target.same_routing(&target),
            "迁移期间集群路由发生变化，请阻止切流并重新评估"
        );
        let (source, target) = tokio::try_join!(fingerprints(&source), fingerprints(&target))?;
        ensure!(
            same_processes(&self.source_start, &source)
                && same_processes(&self.target_start, &target),
            "迁移期间 Redis 进程发生变化，请阻止切流并重新评估"
        );
        Ok((source, target))
    }
}

fn fenced(signal: &Path) -> Result<bool> {
    let metadata = match std::fs::symlink_metadata(signal) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("无法读取切流信号"),
    };
    ensure!(metadata.is_file(), "切流信号必须是普通文件");
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(signal)?
        .take(64)
        .read_to_string(&mut text)?;
    ensure!(
        text.trim() == "WRITES FENCED",
        "切流信号内容必须为 WRITES FENCED"
    );
    Ok(true)
}

async fn replication_state(engine: &Engine, startup: Instant) -> Result<Option<EngineState>> {
    match engine.state().await {
        Ok(state) => Ok(Some(state)),
        Err(_) if startup.elapsed() < Duration::from_secs(10) => Ok(None),
        Err(error) => Err(error).context("复制进程停止或状态不可用，禁止切流"),
    }
}

async fn key_image(socket: &mut RedisConnection, key: &[u8]) -> Result<(Option<Vec<u8>>, i64)> {
    let size: Option<u64> = query(
        redis::cmd("MEMORY")
            .arg("USAGE")
            .arg(key)
            .arg("SAMPLES")
            .arg(5),
        socket,
    )
    .await?;
    ensure!(
        size.is_none_or(|size| size <= MAX_BYTES as u64),
        "存在超过 4 MiB 校验上限的 Key"
    );
    let mut pipe = redis::pipe();
    pipe.atomic()
        .cmd("DUMP")
        .arg(key)
        .cmd("PEXPIRETIME")
        .arg(key);
    let image: (Option<Vec<u8>>, i64) = timeout(REQUEST_LIMIT, pipe.query_async(socket))
        .await
        .context("读取 Key 校验快照超时")?
        .map_err(|error| {
            anyhow::anyhow!(
                "读取 Key 校验快照失败 ({})",
                error.code().unwrap_or("connection")
            )
        })?;
    ensure!(
        image
            .0
            .as_ref()
            .is_none_or(|bytes| bytes.len() <= MAX_BYTES),
        "存在超过 4 MiB 校验上限的序列化 Key"
    );
    Ok(image)
}

async fn verify(plan: &Plan, source_at_fence: &Primaries, keys: u64) -> Result<u64> {
    ensure!(keys <= MAX_VERIFY_KEYS, "源库超过首版的 10 万 Key 校验上限");
    let mut checked = 0u64;
    let mut target = Side::new(plan.target.clone());
    for node in &plan.source.nodes {
        ensure!(
            source_at_fence.contains_key(&node.label),
            "校验时源节点发生变化"
        );
        let mut source = primary_socket(&plan.source, node)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut cursor = 0u64;
        loop {
            let (next, batch): (u64, Vec<Vec<u8>>) = query(
                redis::cmd("SCAN").arg(cursor).arg("COUNT").arg(256),
                &mut source,
            )
            .await?;
            for key in batch {
                checked += 1;
                ensure!(checked <= 2 * MAX_VERIFY_KEYS, "校验扫描超过上限");
                let expected = key_image(&mut source, &key).await?;
                let socket = target.socket(&key).await.map_err(anyhow::Error::msg)?;
                let actual = key_image(socket, &key).await?;
                ensure!(
                    expected.0 == actual.0 && equal_expiry(expected.1, actual.1),
                    "源与目标存在值或 TTL 差异，禁止切流"
                );
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }
    }
    ensure!(checked >= keys, "校验扫描未覆盖源集群，禁止切流");
    Ok(checked)
}

fn equal_expiry(source: i64, target: i64) -> bool {
    source == target || source >= 0 && target >= 0 && source.abs_diff(target) <= TTL_TOLERANCE_MS
}

async fn migrate(engine: &mut Engine, plan: &Plan, signal: &Path) -> Result<Validated> {
    let startup = Instant::now();
    progress("full_sync");
    let mut replication_history = None;
    let mut reported_live = false;
    let mut fence = None;
    let mut caught_count = 0;
    let mut next_progress = startup;
    loop {
        let (source, target) = plan.marks().await?;
        if let Some(state) = replication_state(engine, startup).await? {
            if let Some(history) = &replication_history {
                ensure!(
                    same_history(history, &source),
                    "源集群复制历史变化，禁止切流"
                );
            } else if state.full_sync_complete(&source, target.len()) {
                // The first replica may cause Redis to create a new replication history.
                replication_history = Some(source);
                progress("incremental_sync");
                continue;
            }
            if replication_history.is_some() && Instant::now() >= next_progress {
                state.report_lag(&source);
                next_progress = Instant::now() + Duration::from_secs(5);
            }
            if fence.is_none() && fenced(signal)? {
                ensure!(
                    replication_history.is_some(),
                    "请等待全量同步结束后再提交切流信号"
                );
                // Sample only after the application has drained outstanding writes.
                fence = Some(plan.marks().await?.0);
                caught_count = 0;
                progress("draining");
                continue;
            }
            let marks = fence.as_ref().unwrap_or(&source);
            if state.caught_up(marks, target.len()) {
                caught_count += 1;
            } else {
                caught_count = 0;
            }
            if caught_count >= 2
                && let Some(marks) = &fence
            {
                ensure!(fenced(signal)?, "切流信号已撤回");
                // Stop the writer before comparing. A pending command cannot change
                // the target after its value was verified.
                engine.stop().await?;
                progress("validating");
                let (source, target) = plan.marks().await?;
                ensure!(
                    key_count(&source) == key_count(&target),
                    "源库和目标库的 Key 数量不同，禁止切流"
                );
                let checked = verify(plan, marks, key_count(&source)).await?;
                let (final_source, final_target) = plan.marks().await?;
                ensure!(
                    source == final_source
                        && same_history(marks, &final_source)
                        && target == final_target
                        && fenced(signal)?,
                    "校验期间状态发生变化，禁止切流"
                );
                let offsets = marks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (address, mark))| {
                        state
                            .reader
                            .iter()
                            .find(|reader| reader.address == *address)
                            .map(|reader| Offset {
                                shard: format!("source-{:03}", i + 1),
                                required: mark.offset,
                                forwarded: reader.aof_sent_offset,
                            })
                    })
                    .collect();
                return Ok(Validated {
                    scan_entries: checked,
                    offsets,
                });
            }
            if caught_count >= 2 && !reported_live {
                progress("awaiting_write_fence");
                reported_live = true;
            }
        }
        sleep(POLL).await;
    }
}

pub(crate) async fn run(
    source: &Login,
    target: &Login,
    options: Options,
    output: impl Write,
) -> Result<ExitCode> {
    let plan = Plan::preflight(source, target).await?;
    let mut report = json!({
        "schema": "redis-tui-cluster-migration",
        "schema_version": 1,
        "status": "preflight",
        "source_primaries": plan.source.nodes.len(),
        "target_primaries": plan.target.nodes.len(),
        "source_keys_at_preflight": key_count(&plan.source_start),
        "max_verify_keys": MAX_VERIFY_KEYS,
        "target_qps_per_primary": TARGET_QPS_PER_PRIMARY,
        "ready_to_cut_over": false,
    });
    if !options.apply {
        write_report_json(output, &report)?;
        return Ok(ExitCode::SUCCESS);
    }
    let network = options
        .network
        .as_deref()
        .context("请指定迁移容器的私有 Docker 网络")?;
    ensure!(
        !matches!(network, "host" | "none" | "default" | "bridge"),
        "请选择用户创建的私有 Docker 网络"
    );
    let signal = options
        .cutover_signal
        .as_deref()
        .context("请指定切流信号文件")?;
    match std::fs::symlink_metadata(signal) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => anyhow::bail!("切流信号文件必须在迁移启动后创建"),
        Err(error) => return Err(error).context("无法检查切流信号路径"),
    }
    let mut engine = Engine::default();
    let sync = async {
        let input = timeout(
            Duration::from_secs(45),
            engine.start(network, &plan, source, target),
        )
        .await
        .context("迁移容器启动或节点校验超时")??;
        let _heartbeat = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(keep_alive(input)));
        migrate(&mut engine, &plan, signal).await
    };
    let result = tokio::select! {
        result = timeout(options.deadline, sync) => {
            result.context("迁移超出等待时限").and_then(|result| result)
        }
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("迁移被中断")),
    };
    let result = engine.stop().await.and(result);
    match result {
        Ok(verified) => {
            report["status"] = json!("validated");
            report["verified_scan_entries"] = json!(verified.scan_entries);
            report["source_offsets"] = json!(verified.offsets);
            report["ready_to_cut_over"] = json!(true);
            write_report_json(output, &report)?;
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => {
            report["status"] = json!("blocked");
            report["reason"] = json!(error.to_string());
            write_report_json(output, &report)?;
            Ok(ExitCode::from(2))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_comparison_preserves_persistent_and_missing_states() {
        assert!(equal_expiry(10_000, 10_999));
        assert!(!equal_expiry(10_000, 11_001));
        assert!(equal_expiry(-1, -1));
        assert!(!equal_expiry(-1, -2));
        assert!(!equal_expiry(-1, 1));
    }
}
