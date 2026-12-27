use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use tokio::time::{Instant, timeout_at};

use crate::{
    cluster_map::{Endpoint, format_endpoint},
    connection_check::{Reason, Stage},
    redis_scan::{Node, REQUEST_LIMIT, TlsFiles, connect},
    ssh_transport::SshTransport,
};

const LOOKUP_TIMEOUT: Duration = Duration::from_millis(1500);
const DISCOVERY_BUDGET: Duration = Duration::from_secs(10);
const MAX_ENDPOINTS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    service: String,
    endpoints: Vec<String>,
    username: Option<String>,
    ca_cert: Option<PathBuf>,
    tls_name: Option<String>,
    client_cert: Option<PathBuf>,
    client_key: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Sentinel {
    pub service: String,
    endpoints: Vec<Node>,
}

pub fn is_primary(response: &redis::Value) -> bool {
    response
        .as_sequence()
        .and_then(|fields| fields.first())
        .and_then(|value| redis::from_redis_value_ref::<String>(value).ok())
        .is_some_and(|role| role == "master")
}

impl Sentinel {
    pub fn read(
        path: &Path,
        password: Option<&str>,
        ssh: Option<Arc<SshTransport>>,
    ) -> Result<Self> {
        let input = std::fs::read_to_string(path).context("无法读取 Sentinel 配置文件")?;
        let settings: Settings = serde_json::from_str(input.trim_start_matches('\u{feff}'))
            .context("Sentinel 配置格式无效")?;
        ensure!(
            !settings.service.is_empty()
                && !settings
                    .service
                    .contains(|c: char| c.is_whitespace() || c.is_control()),
            "Sentinel 服务名不能为空或包含空白"
        );
        ensure!(
            (1..=MAX_ENDPOINTS).contains(&settings.endpoints.len()),
            "Sentinel 需要 1–{MAX_ENDPOINTS} 个地址"
        );
        let resolve = |file| path.parent().unwrap_or_else(|| Path::new(".")).join(file);
        let ca = settings.ca_cert.map(resolve);
        let client_cert = settings.client_cert.map(resolve);
        let client_key = settings.client_key.map(resolve);
        let tls_files = TlsFiles {
            ca: ca.as_deref(),
            verify_name: settings.tls_name.as_deref(),
            client_cert: client_cert.as_deref(),
            client_key: client_key.as_deref(),
        };
        let mut endpoints = Vec::new();
        let mut seen = HashSet::new();
        let mut transport_tls = None;
        for url in &settings.endpoints {
            let parsed =
                redis::parse_redis_url(url).context("Sentinel 地址须使用 redis:// 或 rediss://")?;
            ensure!(parsed.port().is_some(), "请为每个 Sentinel 地址指定端口");
            ensure!(
                parsed.username().is_empty() && parsed.password().is_none(),
                "Sentinel 地址不能包含凭据，请使用用户名字段和单独输入的密码"
            );
            let tls = parsed.scheme() == "rediss";
            ensure!(
                *transport_tls.get_or_insert(tls) == tls,
                "Sentinel 地址须使用相同的 TLS 设置"
            );
            let node = Node::configured(
                url,
                settings.username.as_deref(),
                password,
                tls_files,
                None,
                ssh.clone(),
            )
            .context("Sentinel 地址配置无效")?;
            ensure!(node.database() == 0, "Sentinel 地址不能包含非零 DB");
            ensure!(seen.insert(node.label.clone()), "Sentinel 地址不能重复");
            endpoints.push(node);
        }
        Ok(Self {
            service: settings.service,
            endpoints,
        })
    }

    pub async fn locate(&self, redis: &Node) -> Result<(Node, Self)> {
        let deadline = Instant::now() + DISCOVERY_BUDGET;
        let mut lookup_failure = None;
        let mut primary_failure = None;
        let mut unknown = 0;
        for (index, sentinel) in self.endpoints.iter().enumerate() {
            if Instant::now() >= deadline {
                break;
            }
            let endpoint = match self.lookup(sentinel, deadline).await {
                Ok(Some(endpoint)) => endpoint,
                Ok(None) => {
                    unknown += 1;
                    continue;
                }
                Err(error) => {
                    lookup_failure = Some(error.context(Stage::SentinelLookup));
                    continue;
                }
            };
            let primary = redis.at_address(endpoint.label(), &endpoint.host, endpoint.port);
            match check_primary(&primary, deadline).await {
                Ok(true) => return Ok((primary, self.with_preferred(index))),
                Ok(false) => {
                    primary_failure = Some(
                        anyhow!("返回的 Redis 节点当前不是主节点")
                            .context(Reason::PrimaryNotConfirmed)
                            .context(Stage::SentinelPrimary),
                    )
                }
                Err(error) => primary_failure = Some(error.context(Stage::SentinelPrimary)),
            }
        }
        if unknown == self.endpoints.len() {
            return Err(anyhow!("Sentinel 未找到配置的服务名"))
                .context(Reason::ServiceNotFound)
                .context(Stage::SentinelLookup);
        }
        Err(primary_failure.or(lookup_failure).unwrap_or_else(|| {
            anyhow!("Sentinel 发现主节点超时")
                .context(Reason::Timeout)
                .context(Stage::SentinelLookup)
        }))
        .context("未能通过 Sentinel 找到可用的 Redis 主节点")
    }

    pub async fn confirm_primary(&self, redis: &Node) -> Result<(Node, Self)> {
        let deadline = Instant::now() + DISCOVERY_BUDGET;
        let mut announced = stream::iter(self.endpoints.iter().enumerate())
            .map(|(index, monitor)| async move { (index, self.lookup(monitor, deadline).await) })
            .buffer_unordered(MAX_ENDPOINTS);
        let mut candidates = BTreeMap::new();
        while let Some((index, lookup)) = announced.next().await {
            if let Ok(Some(endpoint)) = lookup {
                candidates
                    .entry(endpoint.label())
                    .and_modify(|(first, _): &mut (usize, Endpoint)| *first = (*first).min(index))
                    .or_insert((index, endpoint));
            }
        }
        let mut checks = stream::iter(candidates.into_values())
            .map(|(index, endpoint)| async move {
                let node = redis.at_address(endpoint.label(), &endpoint.host, endpoint.port);
                let result = check_primary(&node, deadline).await;
                (node, index, result)
            })
            .buffer_unordered(MAX_ENDPOINTS);
        let mut confirmed = None;
        while let Some((node, index, role)) = checks.next().await {
            if role? {
                ensure!(
                    confirmed.is_none(),
                    "Sentinel 返回了多个仍为主节点的候选地址"
                );
                confirmed = Some((node, self.with_preferred(index)));
            }
        }
        confirmed.context("未能通过 Sentinel 确认唯一 Redis 主节点")
    }

    async fn lookup(&self, monitor: &Node, deadline: Instant) -> Result<Option<Endpoint>> {
        let address = timeout_at(deadline.min(Instant::now() + LOOKUP_TIMEOUT), async {
            let mut connection = connect(monitor).await?;
            redis::cmd("SENTINEL")
                .arg("GET-MASTER-ADDR-BY-NAME")
                .arg(&self.service)
                .query_async::<Option<(String, u16)>>(&mut connection)
                .await
        })
        .await
        .context("Sentinel 查询超时")?
        .context("Sentinel 查询主节点失败")?;
        address
            .map(|(host, port)| Endpoint::parse(&format_endpoint(&host, port)))
            .transpose()
            .context("Sentinel 返回了无效的主节点地址")
    }

    fn with_preferred(&self, index: usize) -> Self {
        let mut monitor = self.clone();
        monitor.endpoints[..=index].rotate_right(1);
        monitor
    }
}

async fn check_primary(node: &Node, deadline: Instant) -> Result<bool> {
    timeout_at(deadline.min(Instant::now() + REQUEST_LIMIT), async {
        let mut connection = connect(node).await?;
        let response: redis::Value = redis::cmd("ROLE").query_async(&mut connection).await?;
        Ok::<_, redis::RedisError>(is_primary(&response))
    })
    .await
    .context("连接返回的 Redis 主节点超时")?
    .context("无法确认 Redis 主节点（需要 ROLE 权限）")
}
