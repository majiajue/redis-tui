use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use redis::{
    AsyncConnectionConfig, ConnectionAddr, ConnectionInfo, IntoConnectionInfo, RedisFuture,
    RedisResult, TlsCertificates, aio::MultiplexedConnection, io::AsyncDNSResolver,
};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

pub const REQUEST_LIMIT: Duration = Duration::from_secs(3);
pub const SCAN_SECONDS: u64 = 15;
pub const SCAN_ROUNDS: usize = 50;
const SCAN_COUNT: usize = 100;
const MEMORY_BATCH: usize = 32;

#[derive(Clone)]
pub struct Node {
    pub label: String,
    connection: Arc<ConnectionInfo>,
    ca: Option<Arc<[u8]>>,
    verify_name: Option<Arc<str>>,
}

pub struct Topology {
    pub clustered: bool,
    pub nodes: Vec<Node>,
    slots: Vec<(u16, u16, usize)>,
}

impl Topology {
    pub fn db(&self) -> i64 {
        self.nodes[0].connection.redis_settings().db()
    }

    pub fn owner(&self, key: &[u8]) -> Result<&Node> {
        if !self.clustered {
            return Ok(&self.nodes[0]);
        }
        let slot = key_slot(key);
        let (_, _, index) = self
            .slots
            .iter()
            .find(|(start, end, _)| (*start..=*end).contains(&slot))
            .context("当前拓扑未覆盖此 Key 的槽位。按 c 重新连接以刷新拓扑")?;
        Ok(&self.nodes[*index])
    }

    pub async fn change_db(&self, db: u32) -> Result<Self> {
        ensure!(!self.clustered, "Redis Cluster 只支持 DB 0");
        let mut node = self.nodes[0].clone();
        let settings = node
            .connection
            .redis_settings()
            .clone()
            .set_db(i64::from(db));
        node.connection = node
            .connection
            .as_ref()
            .clone()
            .set_redis_settings(settings)
            .into();
        timeout(REQUEST_LIMIT, connect(&node))
            .await
            .context("切换 DB 超时")??;
        Ok(Self {
            clustered: false,
            nodes: vec![node],
            slots: Vec::new(),
        })
    }
}

fn key_slot(key: &[u8]) -> u16 {
    const XMODEM: crc::Crc<u16> = crc::Crc::<u16>::new(&crc::CRC_16_XMODEM);
    let tagged = key.iter().position(|byte| *byte == b'{').and_then(|start| {
        let rest = &key[start + 1..];
        let end = rest.iter().position(|byte| *byte == b'}')?;
        (end > 0).then(|| &rest[..end])
    });
    XMODEM.checksum(tagged.unwrap_or(key)) % 16384
}

pub fn connection_info(
    url: &str,
    user: Option<&str>,
    password: Option<&str>,
) -> Result<ConnectionInfo> {
    let url = redis::parse_redis_url(url).context("请使用 redis:// 或 rediss:// 地址")?;
    ensure!(
        matches!(url.scheme(), "redis" | "rediss") && url.fragment().is_none(),
        "请使用 redis:// 或 rediss:// 地址，且不要带 URL 片段"
    );
    ensure!(
        url.password().is_none(),
        "请在密码输入框或通过 --askpass 输入密码"
    );
    let info = url.into_connection_info().context("Redis 地址无效")?;
    let mut settings = info.redis_settings().clone().set_skip_set_lib_name();
    if let Some(user) = user {
        settings = settings.set_username(user);
    }
    if let Some(password) = password {
        settings = settings.set_password(password);
    }
    ensure!(settings.db() >= 0, "DB 编号须为非负整数");
    Ok(info.set_redis_settings(settings))
}

pub async fn discover(
    url: &str,
    user: Option<&str>,
    password: Option<&str>,
    ca: Option<&str>,
    verify_name: Option<&str>,
) -> Result<Topology> {
    let info = connection_info(url, user, password)?;
    let (seed_host, seed_port, tls) = match info.addr() {
        ConnectionAddr::Tcp(host, port) => (host.clone(), *port, false),
        ConnectionAddr::TcpTls { host, port, .. } => (host.clone(), *port, true),
        _ => bail!("预览版仅支持 TCP 和 TLS"),
    };
    ensure!(
        tls || (ca.is_none() && verify_name.is_none()),
        "TLS 选项需要使用 rediss:// 地址"
    );
    if let Some(name) = verify_name {
        rustls::pki_types::ServerName::try_from(name).context("TLS 验证名无效")?;
    }
    let verify_name = verify_name.map(Arc::from);
    let ca = ca
        .map(|path| std::fs::read(path).context("无法读取 CA PEM 文件"))
        .transpose()?
        .map(Arc::from);
    let seed = Node {
        label: format_endpoint(&seed_host, seed_port),
        connection: Arc::new(info.clone()),
        ca: ca.clone(),
        verify_name: verify_name.clone(),
    };
    let mut connection = timeout(REQUEST_LIMIT, connect(&seed))
        .await
        .context("连接 Redis 超时")?
        .with_context(|| format!("连接 Redis 失败（{}）", seed.label))?;

    let slots = timeout(
        REQUEST_LIMIT,
        redis::cmd("CLUSTER")
            .arg("SLOTS")
            .query_async::<redis::Value>(&mut connection),
    )
    .await
    .context("读取 Redis 拓扑超时")?;
    let slots = match slots {
        Ok(slots) => slots,
        Err(error)
            if error
                .detail()
                .is_some_and(|detail| detail.contains("cluster support disabled")) =>
        {
            return Ok(Topology {
                clustered: false,
                nodes: vec![seed],
                slots: Vec::new(),
            });
        }
        Err(error) => {
            let server = timeout(
                REQUEST_LIMIT,
                redis::cmd("INFO")
                    .arg("server")
                    .query_async::<String>(&mut connection),
            )
            .await;
            if matches!(server, Ok(Ok(info)) if info.lines().any(|line| line == "redis_mode:standalone"))
            {
                return Ok(Topology {
                    clustered: false,
                    nodes: vec![seed],
                    slots: Vec::new(),
                });
            }
            return Err(error)
                .context("读取 Redis 拓扑失败（单机需 INFO server，集群需 CLUSTER SLOTS）");
        }
    };
    ensure!(info.redis_settings().db() == 0, "Redis Cluster 只支持 DB 0");
    let mut nodes = BTreeMap::new();
    let mut ranges = Vec::new();
    for range in slots.as_sequence().context("Redis 返回的槽位格式无效")? {
        let range = range
            .as_sequence()
            .filter(|range| range.len() >= 3)
            .context("Redis 槽位格式无效")?;
        let start: u16 = redis::from_redis_value_ref(&range[0]).context("Redis 起始槽位无效")?;
        let end: u16 = redis::from_redis_value_ref(&range[1]).context("Redis 结束槽位无效")?;
        ensure!(start <= end && end < 16384, "Redis 槽位范围无效");
        let primary = range[2].as_sequence().context("Redis 槽位缺少主节点")?;
        let host = match primary.first() {
            Some(redis::Value::Nil) => seed_host.clone(),
            Some(value) => {
                let host: String =
                    redis::from_redis_value(value.clone()).context("主节点地址无效")?;
                if host.is_empty() {
                    seed_host.clone()
                } else {
                    host
                }
            }
            None => bail!("主节点地址缺失"),
        };
        let port: u16 = redis::from_redis_value(primary.get(1).context("主节点端口缺失")?.clone())
            .context("主节点端口无效")?;
        let label = format_endpoint(&host, port);
        ranges.push((start, end, label.clone()));
        if nodes.contains_key(&label) {
            continue;
        }
        let addr = if tls {
            ConnectionAddr::TcpTls {
                host,
                port,
                insecure: false,
                tls_params: None,
            }
        } else {
            ConnectionAddr::Tcp(host, port)
        };
        nodes.insert(
            label.clone(),
            Node {
                label,
                connection: Arc::new(info.clone().set_addr(addr)),
                ca: ca.clone(),
                verify_name: verify_name.clone(),
            },
        );
    }
    ensure!(!nodes.is_empty(), "Redis Cluster 未返回任何主节点");
    let nodes: Vec<_> = nodes.into_values().collect();
    let slots = ranges
        .into_iter()
        .map(|(start, end, label)| {
            let index = nodes
                .binary_search_by(|node| node.label.cmp(&label))
                .expect("primary in topology");
            (start, end, index)
        })
        .collect();
    Ok(Topology {
        clustered: true,
        nodes,
        slots,
    })
}

pub fn format_endpoint(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub async fn connect(node: &Node) -> RedisResult<MultiplexedConnection> {
    let mut info = node.connection.as_ref().clone();
    let mut config = AsyncConnectionConfig::new();
    if let (Some(name), ConnectionAddr::TcpTls { host, port, .. }) =
        (&node.verify_name, info.addr())
    {
        config = config.set_dns_resolver(EndpointResolver(host.clone()));
        let address = ConnectionAddr::TcpTls {
            host: name.to_string(),
            port: *port,
            insecure: false,
            tls_params: None,
        };
        info = info.set_addr(address);
    }
    let client = if let Some(ca) = &node.ca {
        redis::Client::build_with_tls(
            info,
            TlsCertificates {
                root_cert: Some(ca.to_vec()),
                client_tls: None,
            },
        )?
    } else {
        redis::Client::open(info)?
    };
    client
        .get_multiplexed_async_connection_with_config(&config)
        .await
}

// Keep the configured TCP endpoint when the certificate uses a different name.
struct EndpointResolver(String);

impl AsyncDNSResolver for EndpointResolver {
    fn resolve<'a, 'b: 'a>(
        &'a self,
        _host: &'b str,
        port: u16,
    ) -> RedisFuture<'a, Box<dyn Iterator<Item = SocketAddr> + Send + 'a>> {
        Box::pin(async move {
            let addresses =
                tokio::net::lookup_host((self.0.trim_matches(['[', ']']), port)).await?;
            Ok(Box::new(addresses) as Box<dyn Iterator<Item = SocketAddr> + Send>)
        })
    }
}

pub struct Report {
    pub ranking: Vec<RankedKey>,
    pub scope: Vec<NodeScope>,
    pub namespaces: Vec<NamespaceUsage>,
    sampled_at: Instant,
}

pub struct RankedKey {
    pub key: Vec<u8>,
    pub bytes: u64,
    pub node: usize,
}

pub struct NodeScope {
    pub node: String,
    pub sampled: usize,
    pub measured: usize,
    pub measurement_errors: usize,
    pub rounds: usize,
    pub status: ScanStatus,
}

#[derive(Clone)]
pub enum ScanStatus {
    Complete,
    SampleLimit,
    RoundLimit,
    Cancelled,
    Deadline,
    RequestTimeout,
    Error(String),
}

const NAMESPACE_LIMIT: usize = 128;
const NAMESPACE_PREFIX_LIMIT: usize = 256;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Namespace {
    Prefix(Vec<u8>),
    Direct,
    Other,
}

#[derive(Default)]
pub struct Totals {
    pub measured: usize,
    pub bytes: u128,
}

pub struct NamespaceUsage {
    pub namespace: Namespace,
    pub totals: Totals,
}

#[derive(Default)]
struct Namespaces {
    groups: BTreeMap<Namespace, Totals>,
    named: usize,
}

impl Namespaces {
    fn record(&mut self, key: &[u8], prefix_len: usize, bytes: u64) {
        let next = key
            .get(prefix_len..)
            .and_then(|suffix| suffix.iter().position(|byte| *byte == b':'));
        let group = match next {
            Some(position) if prefix_len + position < NAMESPACE_PREFIX_LIMIT => {
                let candidate = Namespace::Prefix(key[..=prefix_len + position].to_vec());
                if self.groups.contains_key(&candidate) {
                    candidate
                } else if self.named < NAMESPACE_LIMIT {
                    self.named += 1;
                    candidate
                } else {
                    Namespace::Other
                }
            }
            Some(_) => Namespace::Other,
            None => Namespace::Direct,
        };
        let totals = self.groups.entry(group).or_default();
        totals.measured += 1;
        totals.bytes += u128::from(bytes);
    }

    fn ranked(self) -> Vec<NamespaceUsage> {
        let mut entries: Vec<_> = self
            .groups
            .into_iter()
            .map(|(namespace, totals)| NamespaceUsage { namespace, totals })
            .collect();
        entries.sort_unstable_by(|a, b| {
            b.totals
                .bytes
                .cmp(&a.totals.bytes)
                .then(a.namespace.cmp(&b.namespace))
        });
        entries
    }
}

pub struct Baseline {
    pub prefix: String,
    pub sampled_at: Instant,
    entries: Vec<BaselineKey>,
}

struct BaselineKey {
    key: Vec<u8>,
    bytes: u64,
    node: Node,
}

impl Baseline {
    pub fn capture(report: &Report, topology: &Topology, prefix: &str) -> Option<Self> {
        let nodes: BTreeMap<_, _> = topology
            .nodes
            .iter()
            .map(|node| (node.label.as_str(), node))
            .collect();
        let entries = report
            .ranking
            .iter()
            .map(|ranked| {
                let label = &report.scope[ranked.node].node;
                Some(BaselineKey {
                    key: ranked.key.clone(),
                    bytes: ranked.bytes,
                    node: (*nodes.get(label.as_str())?).clone(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        (!entries.is_empty()).then_some(Self {
            prefix: prefix.to_owned(),
            sampled_at: report.sampled_at,
            entries,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

pub enum Remeasured {
    Bytes(u64),
    Missing,
    Failed(ScanStatus),
}

pub struct KeyChange {
    pub key: Vec<u8>,
    pub node: String,
    pub before: u64,
    pub after: Remeasured,
}

impl KeyChange {
    pub fn delta(&self) -> Option<i128> {
        match self.after {
            Remeasured::Bytes(after) => Some(i128::from(after) - i128::from(self.before)),
            _ => None,
        }
    }
}

pub async fn compare(baseline: &Baseline, cancel: CancellationToken) -> Vec<KeyChange> {
    let deadline = Instant::now() + Duration::from_secs(SCAN_SECONDS);
    let mut groups: BTreeMap<&str, Vec<&BaselineKey>> = BTreeMap::new();
    for entry in &baseline.entries {
        groups.entry(&entry.node.label).or_default().push(entry);
    }
    let mut changes = Vec::with_capacity(baseline.len());
    for entries in groups.into_values() {
        match request(deadline, &cancel, connect(&entries[0].node)).await {
            Ok(mut connection) => {
                for batch in entries.chunks(MEMORY_BATCH) {
                    let measurements = request(
                        deadline,
                        &cancel,
                        measure_memory(
                            &mut connection,
                            batch.iter().map(|entry| entry.key.as_slice()),
                        ),
                    )
                    .await;
                    match measurements {
                        Ok(values) => {
                            for (entry, value) in batch.iter().zip(values) {
                                let after = match value {
                                    Ok(Some(bytes)) => Remeasured::Bytes(bytes),
                                    Ok(None) => Remeasured::Missing,
                                    Err(error) => {
                                        Remeasured::Failed(ScanStatus::Error(error.to_string()))
                                    }
                                };
                                changes.push(key_change(entry, after));
                            }
                        }
                        Err(status) => changes.extend(
                            batch
                                .iter()
                                .map(|entry| key_change(entry, Remeasured::Failed(status.clone()))),
                        ),
                    }
                }
            }
            Err(status) => changes.extend(
                entries
                    .into_iter()
                    .map(|entry| key_change(entry, Remeasured::Failed(status.clone()))),
            ),
        }
    }
    changes.sort_unstable_by(|a, b| {
        b.delta()
            .cmp(&a.delta())
            .then(a.key.cmp(&b.key))
            .then(a.node.cmp(&b.node))
    });
    changes
}

fn key_change(entry: &BaselineKey, after: Remeasured) -> KeyChange {
    KeyChange {
        key: entry.key.clone(),
        node: entry.node.label.clone(),
        before: entry.bytes,
        after,
    }
}

pub struct LocatedKey {
    pub key: Vec<u8>,
    pub node: Node,
}

pub const BROWSE_KEY_LIMIT: usize = 1_000;

#[derive(Default)]
pub struct BrowseReport {
    pub keys: Vec<LocatedKey>,
    pub nodes: Vec<(String, ScanStatus)>,
}

pub async fn browse(
    nodes: Vec<Node>,
    prefix: String,
    kind: Option<&str>,
    cancel: CancellationToken,
) -> BrowseReport {
    let deadline = Instant::now() + Duration::from_secs(SCAN_SECONDS);
    let pattern = match_pattern(&prefix);
    let mut report = BrowseReport::default();
    let mut seen = HashSet::new();
    for node in nodes {
        let status = match browse_node(
            &node,
            &pattern,
            kind,
            deadline,
            &cancel,
            &mut seen,
            &mut report.keys,
        )
        .await
        {
            Ok(status) | Err(status) => status,
        };
        report.nodes.push((node.label, status));
    }
    report
        .keys
        .sort_unstable_by(|left, right| left.key.cmp(&right.key));
    report
}

async fn browse_node(
    node: &Node,
    pattern: &str,
    kind: Option<&str>,
    deadline: Instant,
    cancel: &CancellationToken,
    seen: &mut HashSet<Vec<u8>>,
    output: &mut Vec<LocatedKey>,
) -> Result<ScanStatus, ScanStatus> {
    if output.len() == BROWSE_KEY_LIMIT {
        return Ok(ScanStatus::SampleLimit);
    }
    let mut connection = request(deadline, cancel, connect(node)).await?;
    let mut cursor = 0;
    for _ in 0..SCAN_ROUNDS {
        let (next, keys) = request(
            deadline,
            cancel,
            scan_batch(&mut connection, cursor, pattern, kind),
        )
        .await?;
        for key in keys {
            if seen.insert(key.clone()) {
                output.push(LocatedKey {
                    key,
                    node: node.clone(),
                });
            }
            if output.len() == BROWSE_KEY_LIMIT {
                return Ok(ScanStatus::SampleLimit);
            }
        }
        if next == 0 {
            return Ok(ScanStatus::Complete);
        }
        cursor = next;
    }
    Ok(ScanStatus::RoundLimit)
}

impl ScanStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::Complete => "游标已结束",
            Self::SampleLimit => "达到样本上限",
            Self::RoundLimit => "达到轮次上限",
            Self::Cancelled => "已取消",
            Self::Deadline => "总时限已到",
            Self::RequestTimeout => "节点请求超时",
            Self::Error(message) => message,
        }
    }
}

pub async fn sample(
    nodes: Vec<Node>,
    prefix: String,
    top: usize,
    limit: usize,
    cancel: CancellationToken,
) -> Report {
    let settings = ScanSettings {
        pattern: match_pattern(&prefix),
        prefix_len: prefix.len(),
        limit,
        deadline: Instant::now() + Duration::from_secs(SCAN_SECONDS),
        cancel,
    };
    let mut report = Report {
        ranking: Vec::new(),
        scope: Vec::new(),
        namespaces: Vec::new(),
        sampled_at: Instant::now(),
    };
    let mut namespaces = Namespaces::default();
    for node in nodes {
        let node_index = report.scope.len();
        let mut scope = NodeScope {
            node: node.label.clone(),
            sampled: 0,
            measured: 0,
            measurement_errors: 0,
            rounds: 0,
            status: ScanStatus::Complete,
        };
        scope.status = scan_node(
            &node,
            &settings,
            &mut scope,
            &mut report.ranking,
            &mut namespaces,
            node_index,
        )
        .await
        .unwrap_or_else(|status| status);
        report.scope.push(scope);
        report.ranking.sort_unstable_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| a.key.cmp(&b.key))
                .then_with(|| a.node.cmp(&b.node))
        });
        report.ranking.truncate(top);
    }
    report.namespaces = namespaces.ranked();
    report
}

struct ScanSettings {
    pattern: String,
    prefix_len: usize,
    limit: usize,
    deadline: Instant,
    cancel: CancellationToken,
}

async fn scan_node(
    node: &Node,
    settings: &ScanSettings,
    scope: &mut NodeScope,
    ranking: &mut Vec<RankedKey>,
    namespaces: &mut Namespaces,
    node_index: usize,
) -> Result<ScanStatus, ScanStatus> {
    let ScanSettings {
        pattern,
        prefix_len,
        deadline,
        limit,
        cancel,
    } = settings;
    let (deadline, limit) = (*deadline, *limit);
    let mut connection = request(deadline, cancel, connect(node)).await?;
    let mut cursor = 0u64;
    let mut seen = HashSet::new();
    for _ in 0..SCAN_ROUNDS {
        let (next_cursor, keys) = request(
            deadline,
            cancel,
            scan_batch(&mut connection, cursor, pattern, None),
        )
        .await?;
        scope.rounds += 1;
        let mut pending = Vec::new();
        for key in keys {
            if seen.len() == limit {
                break;
            }
            if seen.insert(key.clone()) {
                pending.push(key);
            }
        }
        scope.sampled = seen.len();
        for batch in pending.chunks(MEMORY_BATCH) {
            let sizes = request(
                deadline,
                cancel,
                measure_memory(&mut connection, batch.iter().map(Vec::as_slice)),
            )
            .await?;
            for (key, size) in batch.iter().zip(sizes) {
                match size {
                    Ok(Some(bytes)) => {
                        scope.measured += 1;
                        namespaces.record(key, *prefix_len, bytes);
                        ranking.push(RankedKey {
                            key: key.clone(),
                            bytes,
                            node: node_index,
                        });
                    }
                    Ok(None) => {} // A key can expire or be removed between SCAN and MEMORY USAGE.
                    Err(_) => scope.measurement_errors += 1,
                }
            }
        }
        if scope.sampled == limit {
            return Ok(ScanStatus::SampleLimit);
        }
        if next_cursor == 0 {
            return Ok(ScanStatus::Complete);
        }
        cursor = next_cursor;
    }
    Ok(ScanStatus::RoundLimit)
}

async fn measure_memory<'a>(
    connection: &mut MultiplexedConnection,
    keys: impl IntoIterator<Item = &'a [u8]>,
) -> RedisResult<Vec<RedisResult<Option<u64>>>> {
    let mut pipeline = redis::pipe();
    pipeline.ignore_errors();
    for key in keys {
        pipeline
            .cmd("MEMORY")
            .arg("USAGE")
            .arg(key)
            .arg("SAMPLES")
            .arg(5);
    }
    pipeline.query_async(connection).await
}

async fn request<T>(
    deadline: Instant,
    cancel: &CancellationToken,
    future: impl Future<Output = RedisResult<T>>,
) -> Result<T, ScanStatus> {
    let now = Instant::now();
    if now >= deadline {
        return Err(ScanStatus::Deadline);
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ScanStatus::Cancelled),
        result = timeout_at(deadline.min(now + REQUEST_LIMIT), future) => match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(ScanStatus::Error(error.to_string())),
            Err(_) if Instant::now() >= deadline => Err(ScanStatus::Deadline),
            Err(_) => Err(ScanStatus::RequestTimeout),
        }
    }
}

async fn scan_batch(
    connection: &mut MultiplexedConnection,
    cursor: u64,
    pattern: &str,
    kind: Option<&str>,
) -> RedisResult<(u64, Vec<Vec<u8>>)> {
    let mut command = redis::cmd("SCAN");
    command
        .arg(cursor)
        .arg("MATCH")
        .arg(pattern)
        .arg("COUNT")
        .arg(SCAN_COUNT);
    if let Some(kind) = kind {
        command.arg("TYPE").arg(kind);
    }
    command.query_async(connection).await
}

fn match_pattern(prefix: &str) -> String {
    format!("{}*", escape_glob(prefix))
}

pub fn escape_glob(text: &str) -> String {
    let mut pattern = String::new();
    for character in text.chars() {
        if matches!(character, '*' | '?' | '[' | ']' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern
}

pub fn display_bytes(bytes: &[u8]) -> String {
    let mut label = String::new();
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '\\' => label.push_str("\\\\"),
                character if character.is_control() => label.extend(character.escape_default()),
                character => label.push(character),
            }
        }
        for byte in chunk.invalid() {
            let _ = write!(label, "\\x{byte:02x}");
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_escapes_redis_glob_syntax() {
        assert_eq!(match_pattern(r"demo:[*?]\\"), r"demo:\[\*\?\]\\\\*");
        assert_eq!(match_pattern(""), "*");
    }

    #[test]
    fn namespace_totals_use_the_next_segment_and_include_every_measured_key() {
        let mut namespaces = Namespaces::default();
        for (key, bytes) in [
            (b"orders:cart:1".as_slice(), 12),
            (b"orders:cart:2", 8),
            (b"orders:flat", 30),
            (b"orders:\xff:1", 5),
        ] {
            namespaces.record(key, b"orders:".len(), bytes);
        }
        let groups = namespaces.ranked();
        assert!(matches!(groups[0].namespace, Namespace::Direct));
        assert!(matches!(&groups[1].namespace, Namespace::Prefix(name) if name == b"orders:cart:"));
        assert_eq!(groups[1].totals.measured, 2);
        assert_eq!(groups[1].totals.bytes, 20);
        assert!(matches!(&groups[2].namespace, Namespace::Prefix(name) if name == b"orders:\xff:"));
        assert_eq!(
            groups.iter().map(|entry| entry.totals.bytes).sum::<u128>(),
            55
        );
    }

    #[test]
    fn namespace_capacity_coalesces_overflow_without_changing_prior_groups() {
        let mut namespaces = Namespaces::default();
        for i in 0..NAMESPACE_LIMIT + 2 {
            namespaces.record(format!("group{i}:item").as_bytes(), 0, 1);
        }
        namespaces.record(b"group0:another", 0, 12);
        let long_prefix = format!("{}:item", "a".repeat(NAMESPACE_PREFIX_LIMIT));
        namespaces.record(long_prefix.as_bytes(), 0, 11);
        let groups = namespaces.ranked();
        assert_eq!(groups.len(), NAMESPACE_LIMIT + 1);
        let other = groups
            .iter()
            .find(|entry| entry.namespace == Namespace::Other)
            .unwrap();
        assert_eq!((other.totals.measured, other.totals.bytes), (3, 13));
        let first = groups
            .iter()
            .find(|entry| matches!(&entry.namespace, Namespace::Prefix(name) if name == b"group0:"))
            .unwrap();
        assert_eq!((first.totals.measured, first.totals.bytes), (2, 13));
    }

    #[test]
    fn slots_follow_redis_hash_tags_and_binary_keys() {
        assert_eq!(key_slot(b"123456789"), 12739);
        assert_eq!(key_slot(b"prefix:{123456789}:suffix"), 12739);
        assert_ne!(key_slot(b"{}:{123456789}"), 12739);
    }

    #[test]
    fn renders_binary_keys_without_terminal_controls() {
        assert_eq!(display_bytes(b"a\n\x1b\xff\\z"), r"a\n\u{1b}\xff\\z");
        assert_eq!(display_bytes("指标:一".as_bytes()), "指标:一");
    }
}
