use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    io::Write,
    path::Path,
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    diagnostics::{Keyspace, Role, WriteStatus},
    incident::{local_path, read_report, valid_alias},
};

#[derive(Deserialize)]
pub struct Snapshot {
    schema: String,
    schema_version: u64,
    exported_at_unix_ms: u64,
    has_gaps: bool,
    connection: Connection,
    health: Vec<Health>,
    sampling: Option<Sampling>,
    linking: Option<Linking>,
}

#[derive(Deserialize, Serialize)]
struct Connection {
    mode: Mode,
    db: i64,
    routable_slots: Option<u64>,
    unmapped_nodes: u64,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Standalone,
    Cluster,
    Sentinel,
}

#[derive(Deserialize)]
struct Linking {
    version: u64,
    scope: String,
}

#[derive(Deserialize)]
struct Health {
    node: String,
    node_link: Option<String>,
    process_link: Option<String>,
    metrics: Option<Metrics>,
}

#[derive(Deserialize)]
struct Metrics {
    age_ms: u64,
    uptime_seconds: Option<u64>,
    used_memory_bytes: Option<u64>,
    operations_per_second: Option<u64>,
    blocked_clients: Option<u64>,
    evicted_keys: Option<u64>,
    rejected_connections: Option<u64>,
    role: Option<Role>,
    replica_link_up: Option<bool>,
    persistence: Option<Persistence>,
    keyspace: Option<Keyspace>,
}

#[derive(Deserialize)]
struct Persistence {
    rdb_background_status: Option<WriteStatus>,
    aof_write_status: Option<WriteStatus>,
}

#[derive(Deserialize)]
struct Sampling {
    prefix_filtered: bool,
    prefix_link: Option<String>,
    top_limit: u64,
    per_node_match_limit: u64,
    all_selected_cursors_exhausted: bool,
    redis_memory_usage_samples: u64,
    scope: Vec<Scope>,
    ranking: Vec<RankedKey>,
}

#[derive(Deserialize)]
struct Scope {
    matched: u64,
    measured: u64,
}

#[derive(Deserialize)]
struct RankedKey {
    key: String,
    node: String,
    key_link: Option<String>,
    estimated_bytes: u64,
}

#[derive(Serialize)]
struct Overview<'a> {
    exported_at_unix_ms: u64,
    has_gaps: bool,
    connection: &'a Connection,
    health_targets: usize,
    health_readings: usize,
    nodes_with_memory: usize,
    observed_node_memory_bytes: Option<u128>,
    sampling: Option<SampleOverview>,
}

#[derive(Serialize)]
struct SampleOverview {
    prefix_filtered: bool,
    top_limit: u64,
    per_node_match_limit: u64,
    all_selected_cursors_exhausted: bool,
    redis_memory_usage_samples: u64,
    nodes: usize,
    matched: u128,
    measured: u128,
    ranked_keys: usize,
}

#[derive(Serialize)]
struct BeforeAfter<T> {
    before: T,
    after: T,
}

#[derive(Serialize)]
struct Gauge {
    before: Option<u64>,
    after: Option<u64>,
    difference: Option<i128>,
}

impl Gauge {
    fn new(before: Option<u64>, after: Option<u64>) -> Self {
        Self {
            before,
            after,
            difference: before
                .zip(after)
                .map(|(a, b)| i128::from(b) - i128::from(a)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Process {
    Same,
    Changed,
    Unknown,
}

impl Process {
    fn label(self) -> &'static str {
        match self {
            Self::Same => "同一进程",
            Self::Changed => "进程已变化",
            Self::Unknown => "进程未知",
        }
    }
}

#[derive(Serialize)]
struct NodeChange<'a> {
    node: BeforeAfter<&'a str>,
    process: Process,
    used_memory_bytes: Gauge,
    operations_per_second: Gauge,
    blocked_clients: Gauge,
    role: BeforeAfter<Option<Role>>,
    replica_link_up: BeforeAfter<Option<bool>>,
    rdb_background_status: BeforeAfter<Option<WriteStatus>>,
    aof_write_status: BeforeAfter<Option<WriteStatus>>,
    evicted_keys_delta: Option<u64>,
    rejected_connections_delta: Option<u64>,
    database_changes: Option<Vec<DatabaseChange>>,
}

#[derive(Serialize)]
struct DatabaseChange {
    db: u32,
    keys: Gauge,
    expiring_keys: Gauge,
}

impl DatabaseChange {
    fn compare(before: &Keyspace, after: &Keyspace) -> Option<Vec<Self>> {
        if !before.complete || !after.complete {
            return None;
        }
        let databases: BTreeSet<_> = before
            .databases
            .keys()
            .chain(after.databases.keys())
            .copied()
            .collect();
        Some(
            databases
                .into_iter()
                .filter_map(|db| {
                    let a = before.database(db)?;
                    let b = after.database(db)?;
                    (a.keys != b.keys || a.expiring_keys != b.expiring_keys).then(|| Self {
                        db,
                        keys: Gauge::new(Some(a.keys), Some(b.keys)),
                        expiring_keys: Gauge::new(Some(a.expiring_keys), Some(b.expiring_keys)),
                    })
                })
                .collect(),
        )
    }
}

#[derive(Serialize)]
struct KeyChange<'a> {
    key: BeforeAfter<&'a str>,
    node: BeforeAfter<&'a str>,
    estimated_bytes: Gauge,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SamplingAlignment {
    Unavailable,
    Unlinked,
    DifferentPrefix,
    DifferentMeasurement,
    Aligned,
}

impl SamplingAlignment {
    fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "缺少采样",
            Self::Unlinked => "缺少共同的采样关联标识",
            Self::DifferentPrefix => "采样前缀不同",
            Self::DifferentMeasurement => "内存测量参数不同",
            Self::Aligned => "采样前缀与内存测量参数相同",
        }
    }
}

#[derive(Serialize)]
struct Diff<'a> {
    schema: &'static str,
    schema_version: u64,
    linked_scope: bool,
    sampling_alignment: SamplingAlignment,
    incomplete: bool,
    snapshots: BeforeAfter<Overview<'a>>,
    nodes: Vec<NodeChange<'a>>,
    ranked_keys: Vec<KeyChange<'a>>,
}

pub fn compare(before: &Path, after: &Path, json: bool) -> Result<ExitCode> {
    let before = Snapshot::read(before, "处理前")?;
    let after = Snapshot::read(after, "处理后")?;
    let diff = Diff::new(&before, &after)?;
    let mut output = std::io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut output, &diff).context("无法写入 JSON 对比结果")?;
        writeln!(output)?;
    } else {
        diff.write_summary(&mut output)?;
    }
    output.flush()?;
    Ok(if diff.incomplete {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

pub struct Summary {
    pub text: String,
    pub incomplete: bool,
}

pub fn summarize(before: &Snapshot, after: &Snapshot) -> Result<Summary> {
    let diff = Diff::new(before, after)?;
    let mut text = Vec::new();
    diff.write_summary(&mut text)?;
    Ok(Summary {
        text: String::from_utf8(text)?,
        incomplete: diff.incomplete,
    })
}

impl Snapshot {
    pub fn read(path: &Path, label: &str) -> Result<Self> {
        let snapshot: Self = read_report(&local_path(path)?, label)?;
        ensure!(
            snapshot.schema == "redis-tui-incident" && snapshot.schema_version == 1,
            "{label}报告的类型或版本不受支持"
        );
        ensure!(
            snapshot.identifiers_valid(),
            "{label}报告含有无效的关联标识或别名"
        );
        Ok(snapshot)
    }

    fn identifiers_valid(&self) -> bool {
        let valid_tag = |tag: Option<&str>| {
            tag.is_none_or(|value| {
                value.len() == 64
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        };
        self.linking
            .as_ref()
            .is_none_or(|link| valid_tag(Some(&link.scope)))
            && self.health.iter().all(|row| {
                valid_alias(&row.node, "node-")
                    && valid_tag(row.node_link.as_deref())
                    && valid_tag(row.process_link.as_deref())
            })
            && self.sampling.as_ref().is_none_or(|sample| {
                valid_tag(sample.prefix_link.as_deref())
                    && sample.ranking.iter().all(|row| {
                        valid_alias(&row.node, "node-")
                            && valid_alias(&row.key, "key-")
                            && valid_tag(row.key_link.as_deref())
                    })
            })
    }

    fn overview(&self) -> Overview<'_> {
        let readings = self.health.iter().filter_map(|row| row.metrics.as_ref());
        let memories = readings
            .clone()
            .filter_map(|fields| fields.used_memory_bytes);
        let nodes_with_memory = memories.clone().count();
        Overview {
            exported_at_unix_ms: self.exported_at_unix_ms,
            has_gaps: self.has_gaps,
            connection: &self.connection,
            health_targets: self.health.len(),
            health_readings: readings.count(),
            nodes_with_memory,
            observed_node_memory_bytes: (nodes_with_memory > 0)
                .then(|| memories.map(u128::from).sum()),
            sampling: self.sampling.as_ref().map(|sample| SampleOverview {
                prefix_filtered: sample.prefix_filtered,
                top_limit: sample.top_limit,
                per_node_match_limit: sample.per_node_match_limit,
                all_selected_cursors_exhausted: sample.all_selected_cursors_exhausted,
                redis_memory_usage_samples: sample.redis_memory_usage_samples,
                nodes: sample.scope.len(),
                matched: sample
                    .scope
                    .iter()
                    .map(|scope| u128::from(scope.matched))
                    .sum(),
                measured: sample
                    .scope
                    .iter()
                    .map(|scope| u128::from(scope.measured))
                    .sum(),
                ranked_keys: sample.ranking.len(),
            }),
        }
    }
}

fn unique_by_link<T>(rows: &[T], link: impl Fn(&T) -> Option<&str>) -> BTreeMap<&str, Option<&T>> {
    let mut index = BTreeMap::new();
    for row in rows {
        if let Some(key) = link(row) {
            index
                .entry(key)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(row));
        }
    }
    index
}

fn matched<'a, T>(
    before: &'a [T],
    after: &'a [T],
    link: impl Fn(&T) -> Option<&str>,
) -> impl Iterator<Item = (&'a T, &'a T)> {
    let after_index = unique_by_link(after, &link);
    unique_by_link(before, &link)
        .into_iter()
        .filter_map(move |(tag, row)| row.zip(after_index.get(tag).copied().flatten()))
}

impl<'a> Diff<'a> {
    fn new(before: &'a Snapshot, after: &'a Snapshot) -> Result<Self> {
        ensure!(
            before.exported_at_unix_ms <= after.exported_at_unix_ms,
            "报告时间顺序有误，请先传入较早的报告"
        );
        let linked_scope = before.connection.mode == after.connection.mode
            && before.connection.db == after.connection.db
            && before
                .linking
                .as_ref()
                .zip(after.linking.as_ref())
                .is_some_and(|(a, b)| a.version == 1 && b.version == 1 && a.scope == b.scope);

        let mut nodes: Vec<_> = if linked_scope {
            matched(&before.health, &after.health, |row| {
                row.node_link.as_deref()
            })
            .map(|(a, b)| NodeChange::new(before, a, after, b))
            .collect()
        } else {
            Vec::new()
        };
        nodes.sort_by_key(|row| row.node.after);

        let sampling_alignment = match (&before.sampling, &after.sampling) {
            (Some(a), Some(b))
                if !linked_scope || a.prefix_link.is_none() || b.prefix_link.is_none() =>
            {
                SamplingAlignment::Unlinked
            }
            (Some(a), Some(b)) if a.prefix_link != b.prefix_link => {
                SamplingAlignment::DifferentPrefix
            }
            (Some(a), Some(b)) if a.redis_memory_usage_samples != b.redis_memory_usage_samples => {
                SamplingAlignment::DifferentMeasurement
            }
            (Some(_), Some(_)) => SamplingAlignment::Aligned,
            _ => SamplingAlignment::Unavailable,
        };
        let mut ranked_keys = Vec::new();
        if let (Some(a), Some(b), SamplingAlignment::Aligned) =
            (&before.sampling, &after.sampling, sampling_alignment)
        {
            ranked_keys.extend(
                matched(&a.ranking, &b.ranking, |row| row.key_link.as_deref()).map(|(a, b)| {
                    KeyChange {
                        key: BeforeAfter {
                            before: &a.key,
                            after: &b.key,
                        },
                        node: BeforeAfter {
                            before: &a.node,
                            after: &b.node,
                        },
                        estimated_bytes: Gauge::new(
                            Some(a.estimated_bytes),
                            Some(b.estimated_bytes),
                        ),
                    }
                }),
            );
        }
        ranked_keys.sort_by(|a, b| {
            b.estimated_bytes
                .difference
                .cmp(&a.estimated_bytes.difference)
                .then_with(|| a.key.after.cmp(b.key.after))
        });

        let incomplete = before.has_gaps
            || after.has_gaps
            || !linked_scope
            || before.health.len() != nodes.len()
            || after.health.len() != nodes.len()
            || ((before.sampling.is_some() || after.sampling.is_some())
                && sampling_alignment != SamplingAlignment::Aligned);
        Ok(Self {
            schema: "redis-tui-incident-diff",
            schema_version: 1,
            linked_scope,
            sampling_alignment,
            incomplete,
            snapshots: BeforeAfter {
                before: before.overview(),
                after: after.overview(),
            },
            nodes,
            ranked_keys,
        })
    }

    fn write_summary(&self, output: &mut impl Write) -> Result<()> {
        writeln!(output, "Redis TUI 事故报告对比")?;
        for (label, report) in [
            ("处理前", &self.snapshots.before),
            ("处理后", &self.snapshots.after),
        ] {
            let gaps = if report.has_gaps {
                " · 有读取缺口"
            } else {
                ""
            };
            writeln!(
                output,
                "{} · Unix ms {} · {} DB {} · 节点读取 {}/{} · 已观测节点内存 {} B（{} 个节点）{}",
                label,
                report.exported_at_unix_ms,
                match report.connection.mode {
                    Mode::Standalone => "standalone",
                    Mode::Cluster => "cluster",
                    Mode::Sentinel => "sentinel",
                },
                report.connection.db,
                report.health_readings,
                report.health_targets,
                shown(report.observed_node_memory_bytes),
                report.nodes_with_memory,
                gaps,
            )?;
            if let Some(slots) = report.connection.routable_slots {
                writeln!(
                    output,
                    "  可路由槽位 {slots}/16384 · 未映射节点 {}",
                    report.connection.unmapped_nodes
                )?;
            }
            if let Some(sample) = &report.sampling {
                writeln!(
                    output,
                    "  采样 {} 个节点 · 测量 {}/{} · 每节点上限 {} · Top {} 中有 {} 个 · {}",
                    sample.nodes,
                    sample.measured,
                    sample.matched,
                    sample.per_node_match_limit,
                    sample.top_limit,
                    sample.ranked_keys,
                    if sample.all_selected_cursors_exhausted {
                        "游标已遍历"
                    } else {
                        "游标未遍历完"
                    },
                )?;
            }
        }
        if !self.linked_scope {
            writeln!(output, "两份报告没有共同的关联范围，结果仅显示各自概况。")?;
            return Ok(());
        }
        writeln!(
            output,
            "\n匹配节点 {} 个（处理前 {} 个，处理后 {} 个）",
            self.nodes.len(),
            self.snapshots.before.health_targets,
            self.snapshots.after.health_targets,
        )?;
        for row in &self.nodes {
            writeln!(
                output,
                "  {} → {} · {} · 内存 {} B · Ops/s {} · 阻塞客户端 {} · 驱逐 {} · 拒绝连接 {}",
                row.node.before,
                row.node.after,
                row.process.label(),
                signed(row.used_memory_bytes.difference),
                signed(row.operations_per_second.difference),
                signed(row.blocked_clients.difference),
                signed(row.evicted_keys_delta.map(i128::from)),
                signed(row.rejected_connections_delta.map(i128::from)),
            )?;
            writeln!(
                output,
                "    角色 {} → {} · 复制链路 {} → {} · RDB {} → {} · AOF {} → {}",
                role_label(row.role.before),
                role_label(row.role.after),
                link_label(row.replica_link_up.before),
                link_label(row.replica_link_up.after),
                write_label(row.rdb_background_status.before),
                write_label(row.rdb_background_status.after),
                write_label(row.aof_write_status.before),
                write_label(row.aof_write_status.after),
            )?;
            if let Some(databases) = &row.database_changes {
                for db in databases {
                    writeln!(
                        output,
                        "    DB {} · Key {} → {} ({}) · 带过期 {} → {} ({})",
                        db.db,
                        shown(db.keys.before),
                        shown(db.keys.after),
                        signed(db.keys.difference),
                        shown(db.expiring_keys.before),
                        shown(db.expiring_keys.after),
                        signed(db.expiring_keys.difference)
                    )?;
                }
            }
        }
        writeln!(
            output,
            "\n{} · 两次 Top N 中匹配 {} 个 Key",
            self.sampling_alignment.label(),
            self.ranked_keys.len()
        )?;
        for row in &self.ranked_keys {
            writeln!(
                output,
                "  {} ({}) → {} ({}) · {} → {} B ({})",
                row.key.before,
                row.node.before,
                row.key.after,
                row.node.after,
                shown(row.estimated_bytes.before),
                shown(row.estimated_bytes.after),
                signed(row.estimated_bytes.difference),
            )?;
        }
        Ok(())
    }
}

impl<'a> NodeChange<'a> {
    fn new(before: &Snapshot, a: &'a Health, after: &Snapshot, b: &'a Health) -> Self {
        let previous = a.metrics.as_ref();
        let current = b.metrics.as_ref();
        let pair = previous.zip(current);
        let process = match a.process_link.as_ref().zip(b.process_link.as_ref()) {
            Some((a, b)) if a != b => Process::Changed,
            Some(_) => Process::Same,
            None => Process::Unknown,
        };
        let comparable = process == Process::Same
            && pair.is_some_and(|(a, b)| {
                a.uptime_seconds
                    .zip(b.uptime_seconds)
                    .is_some_and(|(a, b)| b >= a)
                    && before
                        .exported_at_unix_ms
                        .checked_sub(a.age_ms)
                        .zip(after.exported_at_unix_ms.checked_sub(b.age_ms))
                        .is_some_and(|(a, b)| b >= a)
            });
        let counter = |field: fn(&Metrics) -> Option<u64>| {
            let (a, b) = pair.filter(|_| comparable)?;
            field(b)?.checked_sub(field(a)?)
        };
        let gauge = |field: fn(&Metrics) -> Option<u64>| {
            Gauge::new(previous.and_then(field), current.and_then(field))
        };
        let prior_persistence = previous.and_then(|data| data.persistence.as_ref());
        let next_persistence = current.and_then(|data| data.persistence.as_ref());
        Self {
            node: BeforeAfter {
                before: &a.node,
                after: &b.node,
            },
            process,
            used_memory_bytes: gauge(|data| data.used_memory_bytes),
            operations_per_second: gauge(|data| data.operations_per_second),
            blocked_clients: gauge(|data| data.blocked_clients),
            role: BeforeAfter {
                before: previous.and_then(|data| data.role),
                after: current.and_then(|data| data.role),
            },
            replica_link_up: BeforeAfter {
                before: previous.and_then(|data| data.replica_link_up),
                after: current.and_then(|data| data.replica_link_up),
            },
            rdb_background_status: BeforeAfter {
                before: prior_persistence.and_then(|data| data.rdb_background_status),
                after: next_persistence.and_then(|data| data.rdb_background_status),
            },
            aof_write_status: BeforeAfter {
                before: prior_persistence.and_then(|data| data.aof_write_status),
                after: next_persistence.and_then(|data| data.aof_write_status),
            },
            evicted_keys_delta: counter(|data| data.evicted_keys),
            rejected_connections_delta: counter(|data| data.rejected_connections),
            database_changes: pair.and_then(|(a, b)| {
                DatabaseChange::compare(a.keyspace.as_ref()?, b.keyspace.as_ref()?)
            }),
        }
    }
}

fn shown(value: Option<impl Display>) -> String {
    value.map_or_else(|| "—".into(), |number| number.to_string())
}

fn signed(value: Option<i128>) -> String {
    value.map_or_else(|| "—".into(), |number| format!("{number:+}"))
}

fn role_label(value: Option<Role>) -> &'static str {
    match value {
        Some(Role::Primary) => "主节点",
        Some(Role::Replica) => "副本",
        None => "—",
    }
}

fn link_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "已连接",
        Some(false) => "断开",
        None => "—",
    }
}

fn write_label(value: Option<WriteStatus>) -> &'static str {
    match value {
        Some(WriteStatus::Ok) => "正常",
        Some(WriteStatus::Error) => "错误",
        None => "—",
    }
}
