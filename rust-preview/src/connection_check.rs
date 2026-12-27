use std::{error::Error, fmt, io::Write, process::ExitCode, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use redis::{ErrorKind, RedisError};
use serde::Serialize;
use serde_json::json;
use tokio::time::{Instant, error::Elapsed, timeout_at};

use crate::{
    incident::Incident,
    profiles::Login,
    redis_scan::{Node, REQUEST_LIMIT, Topology, connect},
};

const PROBE_BUDGET: Duration = Duration::from_secs(8);
const CONCURRENCY: usize = 4;
const NODE_LIMIT: usize = 64;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Configuration,
    RedisConnect,
    Topology,
    SentinelLookup,
    SentinelPrimary,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configuration => "连接配置",
            Self::RedisConnect => "连接 Redis",
            Self::Topology => "读取 Redis 拓扑",
            Self::SentinelLookup => "查询 Sentinel 服务",
            Self::SentinelPrimary => "确认 Sentinel 主节点",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    InvalidConfiguration,
    AuthenticationFailed,
    PermissionDenied,
    CertificateRejected,
    TlsFailed,
    ConnectionRefused,
    TransportFailed,
    Timeout,
    ServiceNotFound,
    PrimaryNotConfirmed,
    UnexpectedResponse,
}

impl Reason {
    fn from_error(error: &anyhow::Error, stage: Option<Stage>) -> Self {
        if let Some(reason) = error.downcast_ref::<Self>() {
            return *reason;
        }
        if error.is::<Elapsed>() {
            return Self::Timeout;
        }
        if let Some(redis) = error.downcast_ref::<RedisError>() {
            if redis.kind() == ErrorKind::AuthenticationFailed
                || matches!(redis.code(), Some("NOAUTH" | "WRONGPASS"))
            {
                return Self::AuthenticationFailed;
            }
            if redis.code() == Some("NOPERM") {
                return Self::PermissionDenied;
            }
            if redis.is_timeout() {
                return Self::Timeout;
            }
            if redis.is_connection_refusal() {
                return Self::ConnectionRefused;
            }
            if redis.kind() == ErrorKind::InvalidClientConfig {
                return Self::InvalidConfiguration;
            }
        }
        for cause in error.chain() {
            // redis exposes its shared I/O error through Error::source as an Arc.
            let cause = cause
                .downcast_ref::<Arc<dyn Error + Send + Sync>>()
                .map_or(cause, |source| source.as_ref());
            let tls = cause.downcast_ref::<rustls::Error>().or_else(|| {
                cause
                    .downcast_ref::<std::io::Error>()?
                    .get_ref()?
                    .downcast_ref()
            });
            if let Some(tls) = tls {
                return match tls {
                    rustls::Error::InvalidCertificate(_) => Self::CertificateRejected,
                    _ => Self::TlsFailed,
                };
            }
        }
        if matches!(stage, Some(Stage::Configuration)) {
            return Self::InvalidConfiguration;
        }
        if error
            .downcast_ref::<RedisError>()
            .is_some_and(RedisError::is_io_error)
        {
            return Self::TransportFailed;
        }
        Self::UnexpectedResponse
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::InvalidConfiguration => "连接配置无效",
            Self::AuthenticationFailed => "认证失败",
            Self::PermissionDenied => "ACL 权限不足",
            Self::CertificateRejected => "TLS 证书验证失败",
            Self::TlsFailed => "TLS 握手失败",
            Self::ConnectionRefused => "连接被拒绝",
            Self::TransportFailed => "连接中断或地址不可达",
            Self::Timeout => "请求超时",
            Self::ServiceNotFound => "服务名未找到",
            Self::PrimaryNotConfirmed => "节点未报告为主节点",
            Self::UnexpectedResponse => "服务返回错误或响应无法识别",
        }
    }

    pub fn hint(self, stage: Stage) -> &'static str {
        match (self, stage) {
            (Self::AuthenticationFailed, Stage::SentinelLookup) => {
                "检查 Sentinel 配置中的用户名和 Sentinel 密码。"
            }
            (Self::AuthenticationFailed, _) => "检查 Redis ACL 用户名和密码。",
            (Self::PermissionDenied, Stage::SentinelLookup) => {
                "检查 Sentinel 用户的 SENTINEL GET-MASTER-ADDR-BY-NAME 权限。"
            }
            (Self::PermissionDenied, Stage::SentinelPrimary) => {
                "检查 Redis 用户的 ROLE 权限和所选 DB 的 SELECT 权限。"
            }
            (Self::PermissionDenied, Stage::Topology) => {
                "集群检查 CLUSTER SLOTS 权限，单机检查 INFO server 权限。"
            }
            (Self::PermissionDenied, _) => "检查 ACL 权限。选择非零 DB 时需要 SELECT。",
            (Self::CertificateRejected | Self::TlsFailed, Stage::SentinelLookup) => {
                "检查 Sentinel 配置中的 CA、TLS 验证名和客户端证书。"
            }
            (Self::CertificateRejected | Self::TlsFailed, _) => {
                "检查 rediss://、CA、TLS 验证名和客户端证书。"
            }
            (Self::ServiceNotFound, _) => "检查 Sentinel 配置中的服务名。",
            (Self::PrimaryNotConfirmed, _) => "切换期间等待 Sentinel 公布新主节点后重试。",
            (
                Self::ConnectionRefused | Self::TransportFailed | Self::Timeout,
                Stage::SentinelLookup,
            ) => "检查 Sentinel 地址、网络和 SSH 转发。",
            (Self::ConnectionRefused | Self::TransportFailed | Self::Timeout, _) => {
                "检查目标端口、网络和 SSH 转发。集群可查看节点转发地址。"
            }
            (Self::InvalidConfiguration, _) => "检查连接字段、DB 编号与配置文件。",
            (_, Stage::Topology) => "检查 DB 编号、集群槽位覆盖和地址映射配置。",
            _ => "返回连接表单，核对地址、端口、协议和 DB 后重试。",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Serialize)]
pub struct Failure {
    pub stage: Stage,
    pub reason: Reason,
}

#[derive(Clone, Copy)]
pub enum NodeStatus {
    Ready,
    PingDenied,
    NotChecked,
    Failed(Reason),
}

impl NodeStatus {
    pub fn responded(&self) -> bool {
        matches!(self, Self::Ready | Self::PingDenied)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Ready => "PONG",
            Self::PingDenied => "已响应 · ACL 禁止 PING",
            Self::NotChecked => "未检查 · 达到时限",
            Self::Failed(reason) => reason.label(),
        }
    }
}

pub struct NodeCheck {
    pub address: String,
    pub target: String,
    pub status: NodeStatus,
    pub elapsed_ms: Option<u128>,
}

pub struct RouteCheck {
    pub mode: &'static str,
    pub db: i64,
    pub covered_slots: Option<usize>,
    pub unmapped_endpoints: usize,
    pub omitted_nodes: usize,
    pub nodes: Vec<NodeCheck>,
}

impl RouteCheck {
    pub fn complete(&self) -> bool {
        self.omitted_nodes == 0
            && self.covered_slots.is_none_or(|slots| slots == 16_384)
            && self.nodes.iter().all(|node| node.status.responded())
    }
}

pub struct Check {
    pub result: Result<RouteCheck, Failure>,
    pub elapsed_ms: u128,
}

impl Check {
    pub async fn run(login: &Login) -> Self {
        let start = Instant::now();
        let result = match login.connect().await {
            Ok(topology) => Ok(check_routes(topology).await),
            Err(error) => {
                let stage = error
                    .downcast_ref::<Stage>()
                    .copied()
                    .unwrap_or(Stage::Configuration);
                Err(Failure {
                    stage,
                    reason: Reason::from_error(&error, Some(stage)),
                })
            }
        };
        Self {
            result,
            elapsed_ms: start.elapsed().as_millis(),
        }
    }

    pub fn write(&self, mut output: impl Write) -> Result<ExitCode> {
        let mut report = json!({"schema_version": 1, "elapsed_ms": self.elapsed_ms});
        let exit = match &self.result {
            Ok(check) => {
                let complete = check.complete();
                report["status"] = json!(if complete { "ready" } else { "partial" });
                let nodes: Vec<_> = check
                    .nodes
                    .iter()
                    .enumerate()
                    .map(|(index, node)| {
                        let (status, reason) = match node.status {
                            NodeStatus::Ready => ("ready", None),
                            NodeStatus::PingDenied => ("ping_denied", None),
                            NodeStatus::NotChecked => ("not_checked", None),
                            NodeStatus::Failed(reason) => ("failed", Some(reason)),
                        };
                        json!({"node": format!("node-{:03}", index + 1), "status": status,
                           "reason": reason, "elapsed_ms": node.elapsed_ms})
                    })
                    .collect();
                report["connection"] = json!({"mode": check.mode, "db": check.db});
                report["routing"] = json!({"covered_slots": check.covered_slots,
                    "unmapped_endpoints": check.unmapped_endpoints, "omitted_nodes": check.omitted_nodes,
                    "nodes": nodes});
                if complete { 0 } else { 2 }
            }
            Err(failure) => {
                report["status"] = json!("failed");
                report["failure"] = json!(failure);
                1
            }
        };
        serde_json::to_writer_pretty(&mut output, &report).context("无法写入连接检查报告")?;
        writeln!(output).context("无法完成连接检查报告")?;
        Ok(ExitCode::from(exit))
    }
}

async fn check_routes(topology: Topology) -> RouteCheck {
    let deadline = Instant::now() + PROBE_BUDGET;
    let nodes = stream::iter(topology.nodes.iter().take(NODE_LIMIT))
        .map(|node| probe(node, deadline))
        .buffered(CONCURRENCY)
        .collect()
        .await;
    RouteCheck {
        mode: Incident::mode(&topology),
        db: topology.db(),
        covered_slots: topology.clustered.then(|| topology.covered_slots()),
        unmapped_endpoints: topology.unmapped().len(),
        omitted_nodes: topology.nodes.len().saturating_sub(NODE_LIMIT),
        nodes,
    }
}

async fn probe(node: &Node, deadline: Instant) -> NodeCheck {
    let start = Instant::now();
    let (status, elapsed_ms) = if start >= deadline {
        (NodeStatus::NotChecked, None)
    } else {
        let result = timeout_at(deadline.min(start + REQUEST_LIMIT), async {
            let mut connection = connect(node).await?;
            match redis::cmd("PING")
                .query_async::<String>(&mut connection)
                .await
            {
                Ok(reply) if reply == "PONG" => Ok(NodeStatus::Ready),
                Err(error) if error.code() == Some("NOPERM") => Ok(NodeStatus::PingDenied),
                Ok(_) => Ok(NodeStatus::Failed(Reason::UnexpectedResponse)),
                Err(error) => Err(error),
            }
        })
        .await;
        let status = match result {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => NodeStatus::Failed(Reason::from_error(&error.into(), None)),
            Err(_) => NodeStatus::Failed(Reason::Timeout),
        };
        (status, Some(start.elapsed().as_millis()))
    };
    NodeCheck {
        address: node.label.clone(),
        target: node.dial_address(),
        status,
        elapsed_ms,
    }
}
