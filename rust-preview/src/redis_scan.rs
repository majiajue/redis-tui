use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fmt::Write as _,
    future::Future,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use redis::{
    AsyncConnectionConfig, ClientTlsConfig, ConnectionAddr, ConnectionInfo, IntoConnectionInfo,
    RedisFuture, RedisResult, TlsCertificates, io::AsyncDNSResolver,
};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    cluster_map::{ClusterMap, format_endpoint},
    connection_check::Stage,
    sentinel::Sentinel,
    ssh_transport::{RedisConnection, SshTransport},
};

pub const REQUEST_LIMIT: Duration = Duration::from_secs(3);
pub const SCAN_SECONDS: u64 = 15;
pub const SCAN_ROUNDS: usize = 50;
pub const MEMORY_USAGE_SAMPLES: u8 = 5;
const SCAN_COUNT: usize = 100;
const MEMORY_BATCH: usize = 32;
const TOPOLOGY_LIMIT: Duration = Duration::from_secs(8);
const TOPOLOGY_ATTEMPTS: usize = 8;

#[derive(Clone, Copy, Default)]
pub struct TlsFiles<'a> {
    pub ca: Option<&'a Path>,
    pub verify_name: Option<&'a str>,
    pub client_cert: Option<&'a Path>,
    pub client_key: Option<&'a Path>,
}

#[derive(Clone)]
pub struct Node {
    pub label: String,
    connection: Arc<ConnectionInfo>,
    ca: Option<Arc<[u8]>>,
    verify_name: Option<Arc<str>>,
    client_tls: Option<Arc<ClientTlsConfig>>,
    routes: Option<Arc<ClusterMap>>,
    ssh: Option<Arc<SshTransport>>,
}

#[derive(Clone)]
pub struct Topology {
    pub clustered: bool,
    pub nodes: Vec<Node>,
    slots: Vec<(u16, u16, usize)>,
    discovery: Option<Discovery>,
    sentinel: Option<Sentinel>,
}

#[derive(Clone)]
struct Discovery {
    source: Node,
    peers: Vec<ClusterPeer>,
    unmapped: Vec<String>,
}

#[derive(Clone)]
pub struct ClusterPeer {
    node: Node,
    id: Option<String>,
    pub primary: bool,
    pub slots: usize,
}

impl ClusterPeer {
    pub fn address(&self) -> &str {
        &self.node.label
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn dial_address(&self) -> String {
        self.node.dial_address()
    }
}

impl Topology {
    fn standalone(node: Node, sentinel: Option<Sentinel>) -> Self {
        Self {
            clustered: false,
            nodes: vec![node],
            slots: Vec::new(),
            discovery: None,
            sentinel,
        }
    }

    pub async fn from_sentinel(node: &Node, sentinel: &Sentinel) -> Result<Self> {
        let (primary, monitor) = sentinel.locate(node).await?;
        Ok(Self::standalone(primary, Some(monitor)))
    }

    pub fn sentinel_service(&self) -> Option<&str> {
        self.sentinel
            .as_ref()
            .map(|monitor| monitor.service.as_str())
    }

    pub async fn confirm_sentinel(&self) -> Result<Self> {
        let sentinel = self.sentinel.as_ref().context("当前连接未配置 Sentinel")?;
        let (primary, monitor) = sentinel.confirm_primary(&self.nodes[0]).await?;
        Ok(Self::standalone(primary, Some(monitor)))
    }

    pub fn uses_ssh(&self) -> bool {
        self.nodes.first().is_some_and(|node| node.ssh.is_some())
    }

    pub fn uses_client_certificate(&self) -> bool {
        self.nodes
            .first()
            .is_some_and(|node| node.client_tls.is_some())
    }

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
            .context("当前拓扑未覆盖此 Key 的槽位。按 F5 刷新拓扑")?;
        Ok(&self.nodes[*index])
    }

    pub fn ask_target(
        &self,
        error: &redis::RedisError,
        key: &[u8],
        source: &Node,
    ) -> Result<&Node> {
        let (address, slot) = error.redirect_node().context("Redis ASK 回复无效")?;
        ensure!(slot == key_slot(key), "Redis ASK 回复的槽位与 Key 不匹配");
        let target = if label_host(address).is_empty() {
            format!("{}{address}", label_host(&source.label))
        } else {
            address.to_owned()
        };
        let normalized = ClusterMap::normalized_label(&target).ok();
        self.peers()
            .iter()
            .find(|peer| {
                peer.primary
                    && (peer.address() == target
                        || normalized.as_ref().is_some_and(|label| {
                            ClusterMap::normalized_label(peer.address()).as_ref().ok()
                                == Some(label)
                        }))
            })
            .map(|peer| &peer.node)
            .context("迁移目标不在已发现的集群主节点中。按 F5 刷新拓扑后重试")
    }

    pub fn peers(&self) -> &[ClusterPeer] {
        self.discovery
            .as_ref()
            .map_or(&[], |discovery| discovery.peers.as_slice())
    }

    pub fn uses_address_map(&self) -> bool {
        self.discovery
            .as_ref()
            .is_some_and(|topology| topology.source.routes.is_some())
    }

    pub fn unmapped(&self) -> &[String] {
        self.discovery
            .as_ref()
            .map_or(&[], |topology| topology.unmapped.as_slice())
    }

    pub fn health_targets(&self) -> Vec<(Node, Option<bool>)> {
        if self.clustered {
            self.peers()
                .iter()
                .map(|peer| (peer.node.clone(), Some(peer.primary)))
                .collect()
        } else {
            self.nodes.iter().map(|node| (node.clone(), None)).collect()
        }
    }

    pub fn covered_slots(&self) -> usize {
        self.slots
            .iter()
            .map(|(start, end, _)| usize::from(end - start) + 1)
            .sum()
    }

    pub fn same_routing(&self, next: &Self) -> bool {
        self.slots == next.slots
            && self
                .nodes
                .iter()
                .map(|node| &node.label)
                .eq(next.nodes.iter().map(|node| &node.label))
            && self
                .peers()
                .iter()
                .filter(|peer| peer.primary)
                .map(|peer| &peer.id)
                .eq(next
                    .peers()
                    .iter()
                    .filter(|peer| peer.primary)
                    .map(|peer| &peer.id))
    }

    pub async fn refresh(
        &self,
        moved_key: Option<&[u8]>,
        old_address: Option<&str>,
    ) -> Result<Self> {
        if let Some(sentinel) = &self.sentinel {
            return Self::from_sentinel(&self.nodes[0], sentinel).await;
        }
        let discovery = self
            .discovery
            .as_ref()
            .context("仅 Redis Cluster 需要刷新拓扑")?;
        let deadline = Instant::now() + TOPOLOGY_LIMIT;
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        // Start with the remaining primaries, then try the last responding endpoint and replicas.
        for node in self
            .nodes
            .iter()
            .chain(std::iter::once(&discovery.source))
            .chain(discovery.peers.iter().map(|peer| &peer.node))
        {
            if seen.insert(node.label.as_str()) {
                candidates.push(node);
            }
        }
        if let Some(old) = old_address {
            candidates.sort_by_key(|candidate| candidate.label == old);
        }

        let known_ids: HashSet<_> = discovery.peers.iter().filter_map(ClusterPeer::id).collect();
        let mut failure = None;
        for candidate in candidates.into_iter().take(TOPOLOGY_ATTEMPTS) {
            if Instant::now() >= deadline {
                break;
            }
            let attempt = timeout_at(deadline.min(Instant::now() + REQUEST_LIMIT), async {
                let mut connection = connect(candidate).await?;
                let slots = cluster_slots(&mut connection).await?;
                topology_from_slots(candidate, slots)
            })
            .await;

            match attempt {
                Ok(Ok(topology)) => {
                    let matching_cluster = known_ids.is_empty()
                        || topology
                            .peers()
                            .iter()
                            .any(|peer| peer.id().is_some_and(|id| known_ids.contains(id)));
                    let moved_slot_resolved = moved_key.is_none_or(|key| {
                        topology
                            .owner(key)
                            .is_ok_and(|owner| Some(owner.label.as_str()) != old_address)
                    });
                    if matching_cluster && moved_slot_resolved {
                        return Ok(topology);
                    }
                    failure = Some(if matching_cluster {
                        anyhow::anyhow!("主节点尚未公布此槽位的新位置")
                    } else {
                        anyhow::anyhow!("返回的节点 ID 与当前集群不匹配")
                    });
                }
                Ok(Err(error)) => failure = Some(error),
                Err(_) => failure = Some(anyhow::anyhow!("访问 {} 超时", candidate.label)),
            }
        }
        Err(failure.unwrap_or_else(|| anyhow::anyhow!("没有可用的集群节点")))
            .context("刷新集群拓扑失败")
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
        Ok(Self::standalone(node, self.sentinel.clone()))
    }
}

pub(crate) fn key_slot(key: &[u8]) -> u16 {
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

impl Node {
    pub fn dial_address(&self) -> String {
        match self.connection.addr() {
            ConnectionAddr::Tcp(host, port) | ConnectionAddr::TcpTls { host, port, .. } => {
                format_endpoint(host, *port)
            }
            _ => self.label.clone(),
        }
    }

    pub fn same_connection_config(&self, other: &Self) -> bool {
        // Address and DB changes create a new connection configuration.
        self.label == other.label && Arc::ptr_eq(&self.connection, &other.connection)
    }

    pub fn configured(
        url: &str,
        user: Option<&str>,
        password: Option<&str>,
        tls_files: TlsFiles<'_>,
        routes: Option<Arc<ClusterMap>>,
        ssh: Option<Arc<SshTransport>>,
    ) -> Result<Self> {
        let info = connection_info(url, user, password)?;
        let (host, port, tls) = match info.addr() {
            ConnectionAddr::Tcp(host, port) => (host, *port, false),
            ConnectionAddr::TcpTls { host, port, .. } => (host, *port, true),
            _ => bail!("仅支持 TCP 和 TLS"),
        };
        ensure!(port != 0, "端口须为 1–65535");
        let TlsFiles {
            ca,
            verify_name,
            client_cert,
            client_key,
        } = tls_files;
        ensure!(
            client_cert.is_some() == client_key.is_some(),
            "请同时指定客户端证书 PEM 和私钥 PEM"
        );
        ensure!(
            tls || (ca.is_none() && verify_name.is_none() && client_cert.is_none()),
            "TLS 选项需要使用 rediss:// 地址"
        );
        if let Some(name) = verify_name {
            rustls::pki_types::ServerName::try_from(name).context("TLS 验证名无效")?;
        }
        let ca = ca
            .map(|path| std::fs::read(path).context("无法读取 CA PEM 文件"))
            .transpose()?
            .map(Arc::from);
        let client_tls = client_cert
            .zip(client_key)
            .map(|(cert, key)| -> Result<_> {
                Ok(Arc::new(ClientTlsConfig {
                    client_cert: std::fs::read(cert).context("无法读取客户端证书 PEM")?,
                    client_key: std::fs::read(key).context("无法读取客户端私钥 PEM")?,
                }))
            })
            .transpose()?;
        let label = format_endpoint(host, port);
        Ok(Self {
            label: routes
                .as_deref()
                .and_then(|routes| routes.announced_address(&label))
                .unwrap_or(&label)
                .to_owned(),
            connection: Arc::new(info),
            ca,
            verify_name: verify_name.map(Arc::from),
            client_tls,
            routes,
            ssh,
        })
    }

    pub fn database(&self) -> i64 {
        self.connection.redis_settings().db()
    }

    pub fn at_address(&self, label: String, host: &str, port: u16) -> Self {
        let host = host.trim_matches(['[', ']']).to_owned();
        let address = if matches!(self.connection.addr(), ConnectionAddr::TcpTls { .. }) {
            ConnectionAddr::TcpTls {
                host,
                port,
                insecure: false,
                tls_params: None,
            }
        } else {
            ConnectionAddr::Tcp(host, port)
        };
        Self {
            label,
            connection: Arc::new(self.connection.as_ref().clone().set_addr(address)),
            ..self.clone()
        }
    }
}

pub async fn discover(
    url: &str,
    user: Option<&str>,
    password: Option<&str>,
    tls_files: TlsFiles<'_>,
    map_path: Option<&Path>,
    ssh: Option<Arc<SshTransport>>,
) -> Result<Topology> {
    let routes = map_path.map(ClusterMap::read).transpose()?.map(Arc::new);
    let seed = Node::configured(url, user, password, tls_files, routes, ssh)?;
    let mut connection = timeout(REQUEST_LIMIT, connect(&seed))
        .await
        .context("连接 Redis 超时")
        .and_then(|connected| {
            connected.with_context(|| format!("连接 Redis 失败（{}）", seed.label))
        })
        .context(Stage::RedisConnect)?;

    let slots = timeout(REQUEST_LIMIT, cluster_slots(&mut connection))
        .await
        .context("读取 Redis 拓扑超时")
        .context(Stage::Topology)?;
    let slots = match slots {
        Ok(slots) => slots,
        Err(error)
            if error
                .detail()
                .is_some_and(|detail| detail.contains("cluster support disabled")) =>
        {
            return Ok(Topology::standalone(seed, None));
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
                return Ok(Topology::standalone(seed, None));
            }
            return Err(error)
                .context("读取 Redis 拓扑失败（单机需 INFO server，集群需 CLUSTER SLOTS）")
                .context(Stage::Topology);
        }
    };
    topology_from_slots(&seed, slots).context(Stage::Topology)
}

async fn cluster_slots(connection: &mut RedisConnection) -> RedisResult<redis::Value> {
    redis::cmd("CLUSTER")
        .arg("SLOTS")
        .query_async(connection)
        .await
}

fn topology_from_slots(source: &Node, slots: redis::Value) -> Result<Topology> {
    ensure!(
        source.connection.redis_settings().db() == 0,
        "Redis Cluster 只支持 DB 0"
    );
    let mut peers = BTreeMap::new();
    let mut unmapped = BTreeSet::new();
    let mut ranges = Vec::new();
    let mut last_end = None;
    let mut ordered = Vec::new();
    for range in slots.as_sequence().context("Redis 返回的槽位格式无效")? {
        let range = range
            .as_sequence()
            .filter(|range| range.len() >= 3)
            .context("Redis 槽位格式无效")?;
        let start: u16 = redis::from_redis_value_ref(&range[0]).context("Redis 起始槽位无效")?;
        let end: u16 = redis::from_redis_value_ref(&range[1]).context("Redis 结束槽位无效")?;
        ensure!(start <= end && end < 16384, "Redis 槽位范围无效");
        ordered.push((start, end, &range[2..]));
    }
    ordered.sort_unstable_by_key(|(start, _, _)| *start);
    for (start, end, members) in ordered {
        ensure!(
            last_end.is_none_or(|prior| prior < start),
            "Redis 槽位范围重叠"
        );
        last_end = Some(end);
        if let Some(primary) = cluster_peer(source, &members[0], &mut unmapped)? {
            let label = primary.node.label.clone();
            ranges.push((start, end, label.clone()));
            let entry = peers.entry(label).or_insert(primary);
            entry.primary = true;
            entry.slots += usize::from(end - start) + 1;
        }
        for replica in &members[1..] {
            if let Ok(Some(replica)) = cluster_peer(source, replica, &mut unmapped) {
                peers.entry(replica.node.label.clone()).or_insert(replica);
            }
        }
    }
    let peers: Vec<_> = peers.into_values().collect();
    let nodes: Vec<_> = peers
        .iter()
        .filter(|peer| peer.primary)
        .map(|peer| peer.node.clone())
        .collect();
    if nodes.is_empty()
        && let Some(missing) = unmapped.first()
    {
        bail!("没有匹配的主节点映射，请检查 {missing} 等声明地址");
    }
    ensure!(!nodes.is_empty(), "Redis Cluster 未返回任何可路由的主节点");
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
        discovery: Some(Discovery {
            source: source.clone(),
            peers,
            unmapped: unmapped.into_iter().collect(),
        }),
        sentinel: None,
    })
}

fn cluster_peer(
    source: &Node,
    member: &redis::Value,
    unmapped: &mut BTreeSet<String>,
) -> Result<Option<ClusterPeer>> {
    let fields = member
        .as_sequence()
        .filter(|items| items.len() >= 2)
        .context("Redis 槽位节点格式无效")?;
    let announced_host = if matches!(fields[0], redis::Value::Nil) {
        label_host(&source.label).to_owned()
    } else {
        let host: String = redis::from_redis_value_ref(&fields[0]).context("Redis 槽位地址无效")?;
        if host.is_empty() {
            label_host(&source.label).to_owned()
        } else {
            host
        }
    };
    let port: u16 = redis::from_redis_value_ref(&fields[1]).context("Redis 槽位端口无效")?;
    let announced = format_endpoint(&announced_host, port);
    if announced_host == "?" {
        if source.routes.is_some() {
            unmapped.insert(announced);
        }
        return Ok(None);
    }
    ensure!(port != 0, "Redis 槽位端口无效");
    let id = fields
        .get(2)
        .and_then(|value| redis::from_redis_value_ref::<String>(value).ok())
        .filter(|value| !value.is_empty());
    let (node_label, host, port) = if let Some(routes) = &source.routes {
        let normalized = ClusterMap::normalized_label(&announced)?;
        let Some(target) = routes.destination(&normalized) else {
            unmapped.insert(normalized);
            return Ok(None);
        };
        (normalized, target.host.clone(), target.port)
    } else {
        (announced, announced_host, port)
    };
    Ok(Some(ClusterPeer {
        node: source.at_address(node_label, &host, port),
        id,
        primary: false,
        slots: 0,
    }))
}

fn label_host(label: &str) -> &str {
    label.rsplit_once(':').map_or(label, |(host, _)| host)
}

pub async fn connect(node: &Node) -> RedisResult<RedisConnection> {
    let verify_name = node.verify_name.as_deref().or_else(|| {
        node.routes
            .as_ref()
            .map(|_| label_host(&node.label).trim_matches(['[', ']']))
    });
    if let Some(ssh) = &node.ssh {
        return ssh
            .connect(
                &node.connection,
                node.ca.as_deref(),
                verify_name,
                node.client_tls.as_deref(),
            )
            .await;
    }
    let mut info = node.connection.as_ref().clone();
    let mut config = AsyncConnectionConfig::new();
    if let (Some(name), ConnectionAddr::TcpTls { host, port, .. }) = (verify_name, info.addr()) {
        config = config.set_dns_resolver(EndpointResolver(host.clone()));
        let address = ConnectionAddr::TcpTls {
            host: name.to_string(),
            port: *port,
            insecure: false,
            tls_params: None,
        };
        info = info.set_addr(address);
    }
    let client = if node.ca.is_some() || node.client_tls.is_some() {
        redis::Client::build_with_tls(
            info,
            TlsCertificates {
                root_cert: node.ca.as_deref().map(<[u8]>::to_vec),
                client_tls: node.client_tls.as_deref().cloned(),
            },
        )?
    } else {
        redis::Client::open(info)?
    };
    client
        .get_multiplexed_async_connection_with_config(&config)
        .await
        .map(RedisConnection::from)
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
    pub top_limit: usize,
    pub sample_limit: usize,
    pub prefix: String,
    pub expiration_sampled: bool,
    sampled_at: Instant,
    expiration: Box<[ExpirationBucket; ExpirationGroup::ALL.len()]>,
}

impl Report {
    pub fn age(&self) -> Duration {
        self.sampled_at.elapsed()
    }

    pub fn expiry_bucket(&self, group: ExpirationGroup) -> &ExpirationBucket {
        &self.expiration[group as usize]
    }
}

#[derive(Clone)]
pub struct RankedKey {
    pub key: Arc<[u8]>,
    pub bytes: u64,
    pub node: usize,
    pub expiration: Expiration,
}

pub const TTL_HOUR_MS: u64 = 3_600_000;
pub const TTL_DAY_MS: u64 = 86_400_000;

#[derive(Clone, Copy)]
pub enum Expiration {
    NotRequested,
    Persistent,
    Remaining(u64),
    Missing,
    Unavailable,
    Denied,
}

impl Expiration {
    fn read(reply: &RedisResult<redis::Value>) -> Self {
        match reply {
            Ok(value) => match redis::from_redis_value_ref::<i64>(value) {
                Ok(-1) => Self::Persistent,
                Ok(-2) => Self::Missing,
                Ok(milliseconds) if milliseconds >= 0 => Self::Remaining(milliseconds as u64),
                _ => Self::Unavailable,
            },
            Err(error) if error.code() == Some("NOPERM") => Self::Denied,
            Err(_) => Self::Unavailable,
        }
    }

    pub fn group(self) -> ExpirationGroup {
        match self {
            Self::Persistent => ExpirationGroup::Persistent,
            Self::Remaining(ms) if ms <= TTL_HOUR_MS => ExpirationGroup::WithinHour,
            Self::Remaining(ms) if ms <= TTL_DAY_MS => ExpirationGroup::WithinDay,
            Self::Remaining(_) => ExpirationGroup::Later,
            Self::Missing => ExpirationGroup::Missing,
            Self::NotRequested | Self::Unavailable | Self::Denied => ExpirationGroup::Unknown,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub enum ExpirationGroup {
    #[default]
    Persistent,
    WithinHour,
    WithinDay,
    Later,
    Missing,
    Unknown,
}

impl ExpirationGroup {
    pub const ALL: [Self; 6] = [
        Self::Persistent,
        Self::WithinHour,
        Self::WithinDay,
        Self::Later,
        Self::Missing,
        Self::Unknown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Persistent => "无过期时间",
            Self::WithinHour => "1 小时内",
            Self::WithinDay => "1–24 小时",
            Self::Later => "超过 24 小时",
            Self::Missing => "读取时已消失",
            Self::Unknown => "TTL 未知",
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::WithinHour => "within_hour",
            Self::WithinDay => "within_day",
            Self::Later => "later",
            Self::Missing => "missing",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Default)]
pub struct ExpirationBucket {
    pub count: usize,
    pub bytes: u128,
    pub denied: usize,
    pub ranking: Vec<RankedKey>,
}

pub struct NodeScope {
    pub node: String,
    pub sampled: usize,
    pub measured: usize,
    pub measurement_errors: usize,
    pub ttl_unknown: usize,
    pub ttl_denied: usize,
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
    Denied,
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
                    key: ranked.key.to_vec(),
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

pub struct BrowseReport {
    pub keys: Vec<LocatedKey>,
    pub nodes: Vec<(String, Option<ScanStatus>)>,
    pub more: bool,
}

#[derive(Clone)]
pub struct BrowseScan {
    nodes: Arc<[Node]>,
    pattern: String,
    kind: Option<&'static str>,
    finished: Vec<ScanStatus>,
    connection: Option<RedisConnection>,
    cursor: Option<u64>,
    pending: VecDeque<Vec<u8>>,
}

impl BrowseScan {
    pub fn new(nodes: Vec<Node>, prefix: &str, kind: Option<&'static str>) -> Self {
        Self {
            nodes: nodes.into(),
            pattern: match_pattern(prefix),
            kind,
            finished: Vec::new(),
            connection: None,
            cursor: Some(0),
            pending: VecDeque::new(),
        }
    }

    pub async fn next(
        mut self,
        recent: HashSet<&[u8]>,
        cancel: CancellationToken,
    ) -> (Self, BrowseReport) {
        let deadline = Instant::now() + Duration::from_secs(SCAN_SECONDS);
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        let mut paused = None;
        while let Some(node) = self.nodes.get(self.finished.len()).cloned() {
            let status = self
                .scan_node(&node, deadline, &cancel, &recent, &mut seen, &mut keys)
                .await;
            match status {
                ScanStatus::SampleLimit
                | ScanStatus::RoundLimit
                | ScanStatus::Cancelled
                | ScanStatus::Deadline => {
                    paused = Some(status);
                    break;
                }
                _ => {
                    self.finished.push(status);
                    self.connection = None;
                    self.cursor = Some(0);
                    self.pending.clear();
                }
            }
            if keys.len() == BROWSE_KEY_LIMIT {
                break;
            }
        }
        keys.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        let nodes = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let status = if index == self.finished.len() {
                    paused.clone()
                } else {
                    self.finished.get(index).cloned()
                };
                (node.label.clone(), status)
            })
            .collect();
        let more = self.finished.len() < self.nodes.len();
        (self, BrowseReport { keys, nodes, more })
    }

    async fn scan_node(
        &mut self,
        node: &Node,
        deadline: Instant,
        cancel: &CancellationToken,
        recent: &HashSet<&[u8]>,
        seen: &mut HashSet<Vec<u8>>,
        output: &mut Vec<LocatedKey>,
    ) -> ScanStatus {
        let mut rounds = 0;
        loop {
            while output.len() < BROWSE_KEY_LIMIT {
                let Some(key) = self.pending.pop_front() else {
                    break;
                };
                if !recent.contains(key.as_slice()) && seen.insert(key.clone()) {
                    output.push(LocatedKey {
                        key,
                        node: node.clone(),
                    });
                }
            }
            if self.pending.is_empty() && self.cursor.is_none() {
                return ScanStatus::Complete;
            }
            if output.len() == BROWSE_KEY_LIMIT {
                return ScanStatus::SampleLimit;
            }
            if rounds == SCAN_ROUNDS {
                return ScanStatus::RoundLimit;
            }
            if self.connection.is_none() {
                match request(deadline, cancel, connect(node)).await {
                    Ok(connection) => self.connection = Some(connection),
                    Err(status) => return status,
                }
            }
            let connection = self.connection.as_mut().expect("connected for SCAN");
            let cursor = self.cursor.expect("cursor remains to be scanned");
            match request(
                deadline,
                cancel,
                scan_batch(connection, cursor, &self.pattern, self.kind),
            )
            .await
            {
                Ok((next, keys)) => {
                    self.cursor = (next != 0).then_some(next);
                    self.pending = keys.into();
                    rounds += 1;
                }
                Err(status) => return status,
            }
        }
    }
}

impl ScanStatus {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::SampleLimit => "sample_limit",
            Self::RoundLimit => "round_limit",
            Self::Cancelled => "cancelled",
            Self::Deadline => "deadline",
            Self::RequestTimeout => "timeout",
            Self::Denied => "permission_denied",
            Self::Error(_) => "redis_error",
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Complete => "游标已结束",
            Self::SampleLimit => "达到样本上限",
            Self::RoundLimit => "达到轮次上限",
            Self::Cancelled => "已取消",
            Self::Deadline => "总时限已到",
            Self::RequestTimeout => "节点请求超时",
            Self::Denied => "权限不足",
            Self::Error(message) => message,
        }
    }
}

pub async fn sample(
    nodes: Vec<Node>,
    prefix: String,
    top: usize,
    limit: usize,
    expiration: bool,
    cancel: CancellationToken,
) -> Report {
    let settings = ScanSettings {
        pattern: match_pattern(&prefix),
        prefix_len: prefix.len(),
        limit,
        expiration,
        deadline: Instant::now() + Duration::from_secs(SCAN_SECONDS),
        cancel,
    };
    let mut report = Report {
        ranking: Vec::new(),
        scope: Vec::new(),
        namespaces: Vec::new(),
        top_limit: top,
        sample_limit: limit,
        prefix,
        expiration_sampled: expiration,
        sampled_at: Instant::now(),
        expiration: Default::default(),
    };
    let mut namespaces = Namespaces::default();
    for node in nodes {
        let node_index = report.scope.len();
        let mut scope = NodeScope {
            node: node.label.clone(),
            sampled: 0,
            measured: 0,
            measurement_errors: 0,
            ttl_unknown: 0,
            ttl_denied: 0,
            rounds: 0,
            status: ScanStatus::Complete,
        };
        scope.status = scan_node(
            &node,
            &settings,
            &mut scope,
            &mut report.expiration,
            &mut namespaces,
            node_index,
        )
        .await
        .unwrap_or_else(|status| status);
        report.scope.push(scope);
        for bucket in report.expiration.iter_mut() {
            rank(&mut bucket.ranking, top);
        }
    }
    // Each group's Top N covers every candidate for the overall Top N.
    report.ranking = report
        .expiration
        .iter()
        .flat_map(|bucket| bucket.ranking.iter().cloned())
        .collect();
    rank(&mut report.ranking, top);
    report.namespaces = namespaces.ranked();
    report
}

fn rank(keys: &mut Vec<RankedKey>, limit: usize) {
    keys.sort_unstable_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.node.cmp(&b.node))
    });
    keys.truncate(limit);
}

struct ScanSettings {
    pattern: String,
    prefix_len: usize,
    limit: usize,
    expiration: bool,
    deadline: Instant,
    cancel: CancellationToken,
}

async fn scan_node(
    node: &Node,
    settings: &ScanSettings,
    scope: &mut NodeScope,
    expiration_buckets: &mut [ExpirationBucket; ExpirationGroup::ALL.len()],
    namespaces: &mut Namespaces,
    node_index: usize,
) -> Result<ScanStatus, ScanStatus> {
    let ScanSettings {
        pattern,
        prefix_len,
        deadline,
        limit,
        expiration,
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
            let measurements = request(
                deadline,
                cancel,
                measure_sample(&mut connection, batch, *expiration),
            )
            .await?;
            let replies_per_key = 1 + usize::from(*expiration);
            for (key, pair) in batch.iter().zip(measurements.chunks_exact(replies_per_key)) {
                let size = pair[0]
                    .as_ref()
                    .ok()
                    .and_then(|value| redis::from_redis_value_ref::<Option<u64>>(value).ok());
                match size {
                    Some(Some(bytes)) => {
                        let expiration = pair
                            .get(1)
                            .map_or(Expiration::NotRequested, Expiration::read);
                        scope.measured += 1;
                        scope.ttl_denied += usize::from(matches!(expiration, Expiration::Denied));
                        scope.ttl_unknown += usize::from(matches!(
                            expiration,
                            Expiration::Unavailable | Expiration::Denied
                        ));
                        namespaces.record(key, *prefix_len, bytes);
                        let bucket = &mut expiration_buckets[expiration.group() as usize];
                        bucket.count += 1;
                        bucket.bytes += u128::from(bytes);
                        bucket.denied += usize::from(matches!(expiration, Expiration::Denied));
                        bucket.ranking.push(RankedKey {
                            key: Arc::from(key.as_slice()),
                            bytes,
                            node: node_index,
                            expiration,
                        });
                    }
                    Some(None) => {} // A key can expire or be removed between SCAN and MEMORY USAGE.
                    None => scope.measurement_errors += 1,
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

async fn measure_sample(
    connection: &mut RedisConnection,
    batch: &[Vec<u8>],
    expiration: bool,
) -> RedisResult<Vec<RedisResult<redis::Value>>> {
    let mut pipeline = redis::pipe();
    pipeline.ignore_errors();
    for key in batch {
        queue_memory(&mut pipeline, key);
        if expiration {
            pipeline.cmd("PTTL").arg(key);
        }
    }
    pipeline.query_async(connection).await
}

async fn measure_memory<'a>(
    connection: &mut RedisConnection,
    keys: impl IntoIterator<Item = &'a [u8]>,
) -> RedisResult<Vec<RedisResult<Option<u64>>>> {
    let mut pipeline = redis::pipe();
    pipeline.ignore_errors();
    for key in keys {
        queue_memory(&mut pipeline, key);
    }
    pipeline.query_async(connection).await
}

fn queue_memory(pipeline: &mut redis::Pipeline, key: &[u8]) {
    pipeline
        .cmd("MEMORY")
        .arg("USAGE")
        .arg(key)
        .arg("SAMPLES")
        .arg(MEMORY_USAGE_SAMPLES);
}

pub(crate) async fn request<T>(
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
            Ok(Err(error)) if error.code() == Some("NOPERM") => Err(ScanStatus::Denied),
            Ok(Err(error)) if error.is_timeout() => Err(ScanStatus::RequestTimeout),
            Ok(Err(error)) => Err(ScanStatus::Error(error.to_string())),
            Err(_) if Instant::now() >= deadline => Err(ScanStatus::Deadline),
            Err(_) => Err(ScanStatus::RequestTimeout),
        }
    }
}

async fn scan_batch(
    connection: &mut RedisConnection,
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
    use redis::Value;

    #[test]
    fn expiration_group_boundaries_follow_pttl() {
        for (value, group) in [
            (-3, "unknown"),
            (-2, "missing"),
            (-1, "persistent"),
            (0, "within_hour"),
            (TTL_HOUR_MS as i64, "within_hour"),
            (TTL_HOUR_MS as i64 + 1, "within_day"),
            (TTL_DAY_MS as i64, "within_day"),
            (TTL_DAY_MS as i64 + 1, "later"),
        ] {
            assert_eq!(
                Expiration::read(&Ok(Value::Int(value))).group().code(),
                group
            );
        }
    }

    fn source() -> Node {
        Node {
            label: "127.0.0.1:6379".into(),
            connection: Arc::new(connection_info("redis://127.0.0.1:6379", None, None).unwrap()),
            ca: None,
            verify_name: None,
            client_tls: None,
            routes: None,
            ssh: None,
        }
    }

    fn member(address: Value, port: i64, id: &str) -> Value {
        Value::Array(vec![
            address,
            Value::Int(port),
            Value::BulkString(id.as_bytes().to_vec()),
        ])
    }

    fn range(start: i64, end: i64, members: Vec<Value>) -> Value {
        let mut fields = vec![Value::Int(start), Value::Int(end)];
        fields.extend(members);
        Value::Array(fields)
    }

    #[test]
    fn topology_keeps_replicas_and_reports_unroutable_slots() {
        let primary = member(Value::Nil, 6379, "primary");
        let replica = member(
            Value::BulkString(b"replica.internal".to_vec()),
            6380,
            "replica",
        );
        let unknown = member(Value::BulkString(b"?".to_vec()), 6381, "unknown");
        let slots = Value::Array(vec![
            range(100, 16383, vec![unknown]),
            range(0, 99, vec![primary, replica]),
        ]);
        let topology = topology_from_slots(&source(), slots).unwrap();
        assert_eq!(topology.covered_slots(), 100);
        assert_eq!(topology.nodes.len(), 1);
        assert_eq!(topology.nodes[0].label, "127.0.0.1:6379");
        assert_eq!(topology.peers()[0].slots, 100);
        assert_eq!(topology.peers()[1].id(), Some("replica"));
        assert!(!topology.peers()[1].primary);
    }

    #[test]
    fn topology_rejects_slot_overlap_and_detects_reused_address() {
        let primary = member(Value::Nil, 6379, "first");
        let duplicate = Value::Array(vec![
            range(0, 10, vec![primary.clone()]),
            range(10, 20, vec![primary.clone()]),
        ]);
        assert!(topology_from_slots(&source(), duplicate).is_err());
        let first = topology_from_slots(
            &source(),
            Value::Array(vec![range(0, 16383, vec![primary])]),
        )
        .unwrap();
        let replaced = member(Value::Nil, 6379, "second");
        let second = topology_from_slots(
            &source(),
            Value::Array(vec![range(0, 16383, vec![replaced])]),
        )
        .unwrap();
        assert!(!first.same_routing(&second));
    }

    #[test]
    fn ask_accepts_unbracketed_ipv6_and_an_omitted_host() {
        let mut current = source();
        current.label = "[::1]:6380".into();
        let topology = topology_from_slots(
            &current,
            Value::Array(vec![range(
                0,
                16_383,
                vec![member(Value::BulkString(b"::1".to_vec()), 6381, "ipv6")],
            )]),
        )
        .unwrap();
        let key = b"example";
        for address in ["::1:6381", ":6381", "[::1]:6381"] {
            let reply = format!("-ASK {} {address}\r\n", key_slot(key));
            let error = redis::parse_redis_value(reply.as_bytes())
                .unwrap()
                .extract_error()
                .unwrap_err();
            assert_eq!(
                topology.ask_target(&error, key, &current).unwrap().label,
                "[::1]:6381"
            );
        }
    }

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
