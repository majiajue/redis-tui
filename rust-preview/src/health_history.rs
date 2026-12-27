use std::{
    collections::{HashSet, VecDeque},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::{
    auto_capture,
    diagnostics::{HealthRow, Role, WriteStatus},
    incident::{local_path, millis, now_millis, read_report, valid_alias},
    redis_scan::ScanStatus,
};

pub const ROUND_LIMIT: usize = 120;
pub const NODE_LIMIT: usize = 64;
pub const SLOW_PROBE_MS: u64 = 500;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Manual,
    Automatic,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动",
            Self::Automatic => "自动",
        }
    }
}

#[derive(Default)]
pub struct History {
    rounds: VecDeque<Round>,
    pub discarded: u64,
    routing_changed: bool,
}

impl History {
    pub fn rounds(&self) -> &VecDeque<Round> {
        &self.rounds
    }

    pub fn visible(&self, anomalies_only: bool) -> impl Iterator<Item = &Round> {
        self.rounds
            .iter()
            .filter(move |round| !anomalies_only || round.anomalous())
    }

    pub fn index(&self, sequence: Option<u64>, anomalies_only: bool) -> usize {
        sequence.map_or(0, |sequence| {
            self.visible(anomalies_only)
                .position(|round| round.sequence == sequence)
                .unwrap_or_else(|| self.visible(anomalies_only).count().saturating_sub(1))
        })
    }

    pub fn mark_routing_change(&mut self) {
        self.routing_changed = !self.rounds.is_empty();
    }

    pub fn capture(&mut self, rows: &[HealthRow], source: Source) {
        if rows.is_empty() {
            return;
        }
        let sequence = self.rounds.front().map_or(1, |round| round.sequence + 1);
        if self.rounds.len() == ROUND_LIMIT {
            self.rounds.pop_back();
            self.discarded += 1;
        }
        // Prefer problem rows if a large deployment exceeds the per-round detail limit.
        let has_event = |row: &HealthRow| {
            row.reading.as_ref().map_or(true, |reading| {
                row.process_changed
                    || row.role_changed()
                    || reading.metrics.replica_link_up == Some(false)
                    || reading.metrics.persistence.write_failed()
                    || millis(reading.latency) >= SLOW_PROBE_MS
                    || row.interval.evictions.is_some_and(|count| count > 0)
            })
        };
        let mut samples: Vec<_> = rows
            .iter()
            .filter(|row| has_event(row))
            .chain(rows.iter().filter(|row| !has_event(row)))
            .take(NODE_LIMIT)
            .map(Sample::from_row)
            .collect();
        samples.sort_unstable_by(|a, b| a.label.cmp(&b.label));
        self.rounds.push_front(Round {
            sequence,
            source,
            completed_at_unix_ms: now_millis(),
            completed_at: Some(Instant::now()),
            target_nodes: rows.len(),
            read_nodes: rows.iter().filter(|row| row.reading.is_ok()).count(),
            omitted_nodes: rows.len() - samples.len(),
            changed_processes: rows.iter().filter(|row| row.process_changed).count(),
            changed_roles: rows.iter().filter(|row| row.role_changed()).count(),
            replication_failures: Some(
                rows.iter()
                    .filter(|row| {
                        row.reading
                            .as_ref()
                            .is_ok_and(|reading| reading.metrics.replica_link_up == Some(false))
                    })
                    .count(),
            ),
            persistence_failures: Some(
                rows.iter()
                    .filter(|row| {
                        row.reading
                            .as_ref()
                            .is_ok_and(|reading| reading.metrics.persistence.write_failed())
                    })
                    .count(),
            ),
            slow_probes: Some(
                rows.iter()
                    .filter(|row| {
                        row.reading
                            .as_ref()
                            .is_ok_and(|reading| millis(reading.latency) >= SLOW_PROBE_MS)
                    })
                    .count(),
            ),
            evicting_nodes: Some(
                rows.iter()
                    .filter(|row| row.interval.evictions.is_some_and(|count| count > 0))
                    .count(),
            ),
            routing_changed: std::mem::take(&mut self.routing_changed),
            samples,
        });
    }
}

#[derive(Deserialize)]
pub struct Round {
    pub sequence: u64,
    pub source: Source,
    pub completed_at_unix_ms: u64,
    #[serde(skip)]
    pub completed_at: Option<Instant>,
    pub target_nodes: usize,
    pub read_nodes: usize,
    pub omitted_nodes: usize,
    pub changed_processes: usize,
    pub changed_roles: usize,
    pub replication_failures: Option<usize>,
    pub persistence_failures: Option<usize>,
    pub slow_probes: Option<usize>,
    pub evicting_nodes: Option<usize>,
    pub routing_changed: bool,
    #[serde(rename = "nodes")]
    pub samples: Vec<Sample>,
}

impl Round {
    pub fn replication_count(&self) -> usize {
        self.replication_failures.unwrap_or_else(|| {
            self.samples
                .iter()
                .filter(|sample| {
                    sample
                        .metrics
                        .as_ref()
                        .is_some_and(Metrics::replication_failed)
                })
                .count()
        })
    }

    pub fn persistence_count(&self) -> usize {
        self.persistence_failures.unwrap_or_else(|| {
            self.samples
                .iter()
                .filter(|sample| {
                    sample
                        .metrics
                        .as_ref()
                        .is_some_and(Metrics::persistence_failed)
                })
                .count()
        })
    }

    pub fn anomalous(&self) -> bool {
        self.read_nodes < self.target_nodes
            || self.routing_changed
            || self.changed_roles != 0
            || self.changed_processes != 0
            || self.replication_count() != 0
            || self.persistence_count() != 0
            || self.slow_probe_count() != 0
            || self.eviction_count() != 0
    }

    pub fn slow_probe_count(&self) -> usize {
        self.slow_probes.unwrap_or_else(|| {
            self.samples
                .iter()
                .filter(|sample| {
                    sample
                        .metrics
                        .as_ref()
                        .is_some_and(|metrics| metrics.probe_elapsed_ms >= SLOW_PROBE_MS)
                })
                .count()
        })
    }

    pub fn eviction_count(&self) -> usize {
        self.evicting_nodes.unwrap_or_else(|| {
            self.samples
                .iter()
                .filter(|sample| {
                    sample
                        .metrics
                        .as_ref()
                        .and_then(|metrics| metrics.interval_evicted_keys)
                        .is_some_and(|count| count > 0)
                })
                .count()
        })
    }
}

#[derive(Deserialize)]
pub struct Sample {
    #[serde(rename = "node")]
    pub label: String,
    pub status: Status,
    pub metrics: Option<Metrics>,
}

#[derive(Serialize, Deserialize)]
pub struct Metrics {
    pub role: Option<Role>,
    pub role_changed: bool,
    pub process_changed: bool,
    pub used_memory_bytes: Option<u64>,
    pub operations_per_second: Option<u64>,
    pub connected_clients: Option<u64>,
    pub blocked_clients: Option<u64>,
    pub replica_link_up: Option<bool>,
    pub rdb_background_status: Option<WriteStatus>,
    pub aof_write_status: Option<WriteStatus>,
    pub probe_elapsed_ms: u64,
    pub interval_ms: Option<u64>,
    pub interval_hit_rate_pct: Option<f64>,
    pub interval_evicted_keys: Option<u64>,
    pub interval_rejected_connections: Option<u64>,
}

impl Metrics {
    fn replication_failed(&self) -> bool {
        self.replica_link_up == Some(false)
    }

    fn persistence_failed(&self) -> bool {
        self.rdb_background_status == Some(WriteStatus::Error)
            || self.aof_write_status == Some(WriteStatus::Error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Read,
    PermissionDenied,
    Timeout,
    Deadline,
    Cancelled,
    RedisError,
}

impl Sample {
    fn from_row(row: &HealthRow) -> Self {
        let (status, metrics) = match &row.reading {
            Err(error) => (
                match error {
                    ScanStatus::Denied => Status::PermissionDenied,
                    ScanStatus::RequestTimeout => Status::Timeout,
                    ScanStatus::Deadline => Status::Deadline,
                    ScanStatus::Cancelled => Status::Cancelled,
                    _ => Status::RedisError,
                },
                None,
            ),
            Ok(reading) => {
                let data = &reading.metrics;
                (
                    Status::Read,
                    Some(Metrics {
                        role: data.role,
                        role_changed: row.role_changed(),
                        process_changed: row.process_changed,
                        used_memory_bytes: data.memory,
                        operations_per_second: data.ops,
                        connected_clients: data.clients,
                        blocked_clients: data.blocked,
                        replica_link_up: data.replica_link_up,
                        rdb_background_status: data.persistence.rdb_background_status,
                        aof_write_status: data.persistence.aof_write_status,
                        probe_elapsed_ms: millis(reading.latency),
                        interval_ms: row.interval.elapsed.map(millis),
                        interval_hit_rate_pct: row.interval.hit_rate,
                        interval_evicted_keys: row.interval.evictions,
                        interval_rejected_connections: row.interval.rejected,
                    }),
                )
            }
        };
        Self {
            label: row.node.label.clone(),
            status,
            metrics,
        }
    }

    pub fn state_label(&self) -> &'static str {
        match self.status {
            Status::Read => match &self.metrics {
                Some(data) if data.persistence_failed() => "落盘失败",
                Some(data) if data.replication_failed() => "复制断开",
                Some(data) if data.role_changed => "角色变化",
                Some(data) if data.process_changed => "实例变更",
                Some(data) if data.probe_elapsed_ms >= SLOW_PROBE_MS => "探测慢",
                Some(data) if data.interval_evicted_keys.is_some_and(|count| count > 0) => {
                    "发生驱逐"
                }
                _ => "已读取",
            },
            Status::PermissionDenied => "权限不足",
            Status::Timeout | Status::Deadline => "超时",
            Status::Cancelled => "已取消",
            Status::RedisError => "读取失败",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    Standalone,
    Cluster,
    Sentinel,
}

impl ConnectionMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Standalone => "单机",
            Self::Cluster => "集群",
            Self::Sentinel => "Sentinel",
        }
    }
}

#[derive(Deserialize)]
pub struct ReplayScope {
    pub mode: ConnectionMode,
    pub db: i64,
    #[serde(skip)]
    pub automatic_capture: Option<auto_capture::Record>,
}

#[derive(Deserialize)]
struct Envelope {
    schema: String,
    schema_version: u64,
    connection: ReplayScope,
    health_history: Option<SavedHistory>,
    automatic_capture: Option<auto_capture::Record>,
}

#[derive(Deserialize)]
struct SavedHistory {
    discarded_rounds: u64,
    rounds: Vec<Round>,
}

pub fn replay(path: &Path) -> Result<(ReplayScope, History)> {
    let envelope: Envelope = read_report(&local_path(path)?, "回放")?;
    ensure!(
        envelope.schema == "redis-tui-incident" && envelope.schema_version == 1,
        "报告的类型或版本不受支持"
    );
    ensure!(envelope.connection.db >= 0, "回放报告的 DB 编号无效");
    let history = envelope.health_history.context("这份报告没有监控时间线")?;
    ensure!(!history.rounds.is_empty(), "这份报告没有监控轮次");
    ensure!(
        history.rounds.len() <= ROUND_LIMIT,
        "回放报告超过监控轮次上限"
    );
    let mut sequence = history.discarded_rounds;
    let mut rounds = VecDeque::new();
    for round in history.rounds {
        ensure!(
            sequence.checked_add(1) == Some(round.sequence),
            "回放报告的轮次顺序无效"
        );
        sequence = round.sequence;
        let mut labels = HashSet::new();
        let read = round
            .samples
            .iter()
            .filter(|sample| sample.status == Status::Read)
            .count();
        ensure!(
            round.target_nodes > 0
                && round.read_nodes <= round.target_nodes
                && round.samples.len() <= NODE_LIMIT
                && round.samples.len() <= round.target_nodes
                && round.omitted_nodes == round.target_nodes - round.samples.len()
                && read <= round.read_nodes
                && round.read_nodes - read <= round.omitted_nodes
                && round.changed_roles <= round.read_nodes
                && round.changed_processes <= round.read_nodes
                && round
                    .replication_failures
                    .is_none_or(|count| count <= round.read_nodes)
                && round
                    .persistence_failures
                    .is_none_or(|count| count <= round.read_nodes)
                && round
                    .slow_probes
                    .is_none_or(|count| count <= round.read_nodes)
                && round
                    .evicting_nodes
                    .is_none_or(|count| count <= round.read_nodes),
            "回放报告的第 {} 轮统计无效",
            round.sequence
        );
        ensure!(
            round
                .samples
                .iter()
                .all(|sample| valid_alias(&sample.label, "node-")
                    && labels.insert(sample.label.as_str())
                    && sample.metrics.is_some() == (sample.status == Status::Read)),
            "回放报告的第 {} 轮节点无效",
            round.sequence
        );
        rounds.push_front(round);
    }
    let mut scope = envelope.connection;
    if let Some(record) = envelope.automatic_capture {
        ensure!(
            rounds
                .front()
                .is_some_and(|round| matches!(round.source, Source::Automatic)
                    && round.sequence == record.sequence
                    && !record.triggers.is_empty()
                    && record
                        .triggers
                        .values()
                        .all(|count| (1..=round.target_nodes).contains(count))),
            "自动留证的触发记录无效"
        );
        scope.automatic_capture = Some(record);
    }
    Ok((
        scope,
        History {
            rounds,
            discarded: history.discarded_rounds,
            routing_changed: false,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_scan::{Node, ScanStatus, TlsFiles};

    #[test]
    fn history_keeps_the_complete_scope_with_bounded_detail_and_retention() {
        let rows: Vec<_> = (0..NODE_LIMIT + 3)
            .map(|index| {
                let node = Node::configured(
                    &format!("redis://127.0.0.1:{}", 6_000 + index),
                    None,
                    None,
                    TlsFiles::default(),
                    None,
                    None,
                )
                .unwrap();
                HealthRow::new(node, None, Err(ScanStatus::RequestTimeout))
            })
            .collect();
        let mut history = History::default();
        history.capture(&rows, Source::Manual);
        history.mark_routing_change();
        history.capture(&rows, Source::Automatic);
        assert!(history.rounds()[0].routing_changed);
        for _ in 0..ROUND_LIMIT {
            history.capture(&rows, Source::Automatic);
        }
        let round = &history.rounds()[0];
        assert_eq!(round.sequence, ROUND_LIMIT as u64 + 2);
        assert_eq!(history.rounds().len(), ROUND_LIMIT);
        assert_eq!(history.discarded, 2);
        assert_eq!(history.index(Some(1), false), ROUND_LIMIT - 1);
        assert_eq!(round.target_nodes, NODE_LIMIT + 3);
        assert_eq!(round.read_nodes, 0);
        assert_eq!(round.samples.len(), NODE_LIMIT);
        assert_eq!(round.omitted_nodes, 3);
        assert!(!round.routing_changed);
        assert!(
            round
                .samples
                .iter()
                .all(|sample| sample.status == Status::Timeout && sample.metrics.is_none())
        );
    }
}
