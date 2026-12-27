use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    diagnostics::{CommandRow, CommandSort, CommandStats, HealthRow, Role, Slowlog},
    health_history::{History, NODE_LIMIT, ROUND_LIMIT},
    latency,
    redis_scan::{
        Baseline, Expiration, ExpirationGroup, KeyChange, MEMORY_USAGE_SAMPLES, Namespace,
        RankedKey, Remeasured, Report, SCAN_ROUNDS, SCAN_SECONDS, ScanStatus, TTL_DAY_MS,
        TTL_HOUR_MS, Topology,
    },
    report_link::{LinkScope, ReportLink},
};

const MAX_REPORT_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn local_path(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(relative) => Ok(std::env::home_dir()
            .context("无法解析用户主目录")?
            .join(relative)),
        Err(_) => Ok(path.to_path_buf()),
    }
}

pub(crate) fn save_local_report(
    path: &Path,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<PathBuf> {
    let target = std::path::absolute(local_path(path)?).context("报告路径无效")?;
    let parent = target.parent().context("报告路径需要包含文件名")?;
    let mut file = tempfile::NamedTempFile::new_in(parent).context("无法在目标目录创建报告")?;
    write(file.as_file_mut())?;
    file.as_file().sync_all().context("无法保存报告")?;
    file.persist_noclobber(&target)
        .context("无法保存报告。请检查目录权限，或换一个新文件名")?;
    Ok(target)
}

pub(crate) fn write_report_json(mut output: impl Write, report: &Value) -> Result<()> {
    serde_json::to_writer_pretty(&mut output, report).context("无法写入 JSON 报告")?;
    output.write_all(b"\n").context("无法完成 JSON 报告")?;
    Ok(())
}

pub(crate) fn read_report<T: DeserializeOwned>(path: &Path, label: &str) -> Result<T> {
    let metadata = path
        .metadata()
        .with_context(|| format!("无法访问{label}报告"))?;
    ensure!(metadata.is_file(), "{label}报告必须是本地文件");
    ensure!(metadata.len() <= MAX_REPORT_BYTES, "{label}报告超过 16 MiB");
    let mut data = Vec::new();
    File::open(path)
        .with_context(|| format!("无法打开{label}报告"))?
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("无法读取{label}报告"))?;
    ensure!(
        data.len() as u64 <= MAX_REPORT_BYTES,
        "{label}报告超过 16 MiB"
    );
    serde_json::from_slice(&data).map_err(|error| {
        anyhow!(
            "{label}报告格式无效（第 {} 行，第 {} 列）",
            error.line(),
            error.column()
        )
    })
}

pub(crate) fn valid_alias(alias: &str, prefix: &str) -> bool {
    alias.strip_prefix(prefix).is_some_and(|number| {
        (3..=20).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

pub struct Comparison<'a> {
    pub baseline: &'a Baseline,
    pub changes: &'a [KeyChange],
    pub checked_at: Instant,
}

pub struct Incident<'a> {
    pub topology: &'a Topology,
    pub health: &'a [HealthRow],
    pub health_history: Option<&'a History>,
    pub sample: Option<&'a Report>,
    pub comparison: Option<Comparison<'a>>,
    pub slowlog: Option<&'a Slowlog>,
    pub commands: Option<&'a CommandStats>,
    pub latency: Option<(&'a latency::Latest, Option<&'a latency::History>)>,
}

impl Incident<'_> {
    pub fn has_readings(&self) -> bool {
        !self.health.is_empty()
            || self
                .health_history
                .is_some_and(|history| !history.rounds().is_empty())
            || self.sample.is_some()
            || self.comparison.is_some()
            || self.slowlog.is_some()
            || self.commands.is_some()
            || self.latency.is_some()
    }

    pub fn has_gaps(&self) -> bool {
        (self.topology.clustered && self.topology.covered_slots() < 16_384)
            || !self.topology.unmapped().is_empty()
            || self.health.iter().any(|row| row.reading.is_err())
            || self.sample.is_some_and(|sample| {
                sample.scope.iter().any(|row| {
                    row.measured < row.sampled
                        || row.ttl_unknown != 0
                        || !matches!(
                            row.status,
                            ScanStatus::Complete | ScanStatus::SampleLimit | ScanStatus::RoundLimit
                        )
                })
            })
            || self.comparison.as_ref().is_some_and(|comparison| {
                comparison
                    .changes
                    .iter()
                    .any(|row| matches!(row.after, Remeasured::Failed(_)))
            })
    }

    pub fn write(&self, output: impl Write, link: Option<&ReportLink>) -> Result<()> {
        ensure!(self.has_readings(), "请先采样或读取节点状态，再导出报告");
        let scope = link.map(|link| link.scope(Self::mode(self.topology), self.topology.db()));
        write_report_json(output, &self.to_json(scope.as_ref()))
    }

    pub fn save(&self, path: &Path, link: Option<&ReportLink>) -> Result<PathBuf> {
        save_local_report(path, |file| self.write(file, link))
    }

    pub fn mode(topology: &Topology) -> &'static str {
        if topology.clustered {
            "cluster"
        } else if topology.sentinel_service().is_some() {
            "sentinel"
        } else {
            "standalone"
        }
    }

    pub(crate) fn to_json(&self, link: Option<&LinkScope<'_>>) -> Value {
        let mut labels: BTreeSet<_> = self
            .topology
            .nodes
            .iter()
            .map(|node| node.label.as_str())
            .collect();
        labels.extend(self.topology.peers().iter().map(|peer| peer.address()));
        labels.extend(self.health.iter().map(|row| row.node.label.as_str()));
        if let Some(history) = self.health_history {
            labels.extend(
                history
                    .rounds()
                    .iter()
                    .flat_map(|round| round.samples.iter().map(|sample| sample.label.as_str())),
            );
        }
        if let Some(sample) = self.sample {
            labels.extend(sample.scope.iter().map(|row| row.node.as_str()));
        }
        if let Some(comparison) = &self.comparison {
            labels.extend(comparison.changes.iter().map(|row| row.node.as_str()));
        }
        if let Some(log) = self.slowlog {
            labels.insert(log.node.label.as_str());
        }
        if let Some(stats) = self.commands {
            labels.insert(stats.node.label.as_str());
        }
        if let Some((latest, _)) = self.latency {
            labels.insert(latest.node.label.as_str());
        }
        let nodes: BTreeMap<_, _> = labels
            .into_iter()
            .enumerate()
            .map(|(index, label)| (label, format!("node-{:03}", index + 1)))
            .collect();

        let scan_targets: Vec<_> = self
            .topology
            .nodes
            .iter()
            .map(|node| &nodes[node.label.as_str()])
            .collect();
        let health: Vec<_> = self
            .health
            .iter()
            .map(|row| health_entry(row, &nodes[row.node.label.as_str()], link))
            .collect();
        let mut keys = BTreeMap::new();
        let sample = self
            .sample
            .map(|sample| sample_entry(sample, &nodes, &mut keys, link));
        let comparison = self
            .comparison
            .as_ref()
            .map(|comparison| comparison_entry(comparison, &nodes, &mut keys));
        let slowlog = self.slowlog.map(|log| {
            let entries: Vec<_> = log.entries.iter().map(|entry| json!({
                "id": entry.id,
                "unix_seconds": entry.epoch,
                "execution_us": entry.micros,
                "command": entry.command,
            })).collect();
            json!({"age_ms": millis(log.checked_at.elapsed()), "node": nodes[log.node.label.as_str()], "entries": entries})
        });

        let mut report = json!({
            "schema": "redis-tui-incident",
            "schema_version": 1,
            "app_version": env!("CARGO_PKG_VERSION"),
            "exported_at_unix_ms": now_millis(),
            "identifiers": "report_local_aliases",
            "has_gaps": self.has_gaps(),
            "connection": {
                "mode": Self::mode(self.topology),
                "db": self.topology.db(),
                "routable_slots": self.topology.clustered.then(|| self.topology.covered_slots()),
                "address_mapping": self.topology.uses_address_map(),
                "ssh_tunnel": self.topology.uses_ssh(),
                "client_certificate_configured": self.topology.uses_client_certificate(),
                "unmapped_nodes": self.topology.unmapped().len(),
                "scan_targets": scan_targets,
            },
            "health": health,
            "sampling": sample,
            "comparison": comparison,
            "slowlog": slowlog,
            "commands": self.commands.map(|stats| command_entry(stats, &nodes[stats.node.label.as_str()])),
        });
        if let Some(scope) = link {
            report["linking"] = json!({"version": 1, "scope": scope.id()});
        }
        if let Some((latest, history)) = self.latency {
            let events: Vec<_> = latest
                .events
                .iter()
                .map(|event| {
                    json!({
                        "event": latest.report_name(&event.name),
                        "latest": event.latest,
                        "peak_ms": event.peak_ms,
                    })
                })
                .collect();
            report["latency"] = json!({
                "node": nodes[latest.node.label.as_str()],
                "age_ms": millis(latest.checked_at.elapsed()),
                "threshold_ms": latest.threshold_ms,
                "total_events": latest.total_events,
                "events": events,
                "history": history.map(|history| json!({
                    "event": latest.report_name(&history.name),
                    "age_ms": millis(history.checked_at.elapsed()),
                    "points": history.points,
                })),
            });
        }
        if let Some(history) = self
            .health_history
            .filter(|history| !history.rounds().is_empty())
        {
            report["health_history"] = history_entry(history, &nodes);
        }
        report
    }
}

type KeyAliases<'a> = BTreeMap<(&'a str, &'a [u8]), usize>;

fn key_alias<'a>(aliases: &mut KeyAliases<'a>, node: &'a str, key: &'a [u8]) -> String {
    let next = aliases.len() + 1;
    format!("key-{:03}", aliases.entry((node, key)).or_insert(next))
}

fn sample_entry<'a>(
    sample: &'a Report,
    nodes: &BTreeMap<&str, String>,
    aliases: &mut KeyAliases<'a>,
    link: Option<&LinkScope<'_>>,
) -> Value {
    let scope: Vec<_> = sample
        .scope
        .iter()
        .map(|row| {
            json!({
                "node": nodes[row.node.as_str()],
                "status": row.status.code(),
                "matched": row.sampled,
                "measured": row.measured,
                "measurement_errors": row.measurement_errors,
                "ttl_unknown": row.ttl_unknown,
                "ttl_permission_denied": row.ttl_denied,
                "scan_rounds": row.rounds,
            })
        })
        .collect();
    let mut ranked_rows = |entries: &'a [RankedKey]| {
        entries
            .iter()
            .map(|row| {
                let node = sample.scope[row.node].node.as_str();
                let state = match row.expiration {
                    Expiration::NotRequested => "not_requested",
                    Expiration::Persistent => "persistent",
                    Expiration::Remaining(_) => "expiring",
                    Expiration::Missing => "missing",
                    Expiration::Unavailable => "unavailable",
                    Expiration::Denied => "permission_denied",
                };
                let mut entry = json!({
                    "key": key_alias(aliases, node, &row.key),
                    "node": nodes[node],
                    "estimated_bytes": row.bytes,
                    "ttl_status": state,
                    "ttl_ms_at_measurement": match row.expiration {
                        Expiration::Remaining(ms) => Some(ms),
                        _ => None,
                    },
                });
                if let Some(scope) = link {
                    entry["key_link"] = json!(scope.identifier(b"key", &row.key));
                }
                entry
            })
            .collect::<Vec<_>>()
    };
    let ranking = ranked_rows(&sample.ranking);
    let expiration = sample.expiration_sampled.then(|| {
        ExpirationGroup::ALL
            .into_iter()
            .map(|group| {
                let bucket = sample.expiry_bucket(group);
                json!({
                    "group": group.code(),
                    "measured": bucket.count,
                    "estimated_bytes": bucket.bytes,
                    "ttl_permission_denied": bucket.denied,
                    "ranking": ranked_rows(&bucket.ranking),
                })
            })
            .collect::<Vec<_>>()
    });
    let namespaces: Vec<_> = sample.namespaces.iter().enumerate().map(|(index, row)| {
        let group = match &row.namespace {
            Namespace::Prefix(_) => format!("namespace-{:03}", index + 1),
            Namespace::Direct => "direct".to_owned(),
            Namespace::Other => "other".to_owned(),
        };
        json!({ "group": group, "measured": row.totals.measured, "estimated_bytes": row.totals.bytes })
    }).collect();

    let mut entry = json!({
        "age_ms": millis(sample.age()),
        "prefix_filtered": !sample.prefix.is_empty(),
        "top_limit": sample.top_limit,
        "per_node_match_limit": sample.sample_limit,
        "per_node_scan_round_limit": SCAN_ROUNDS,
        "all_selected_cursors_exhausted": sample.scope.iter().all(|row| matches!(row.status, ScanStatus::Complete)),
        "redis_memory_usage_samples": MEMORY_USAGE_SAMPLES,
        "time_budget_ms": SCAN_SECONDS * 1000,
        "scope": scope,
        "ranking": ranking,
        "expiration": expiration.map(|buckets| json!({
            "within_hour_max_ms": TTL_HOUR_MS,
            "within_day_max_ms": TTL_DAY_MS,
            "buckets": buckets,
        })),
        "namespaces": namespaces,
    });
    if let Some(scope) = link {
        entry["prefix_link"] = json!(scope.identifier(b"prefix", sample.prefix.as_bytes()));
    }
    entry
}

fn comparison_entry<'a>(
    comparison: &Comparison<'a>,
    nodes: &BTreeMap<&str, String>,
    aliases: &mut KeyAliases<'a>,
) -> Value {
    let entries: Vec<_> = comparison
        .changes
        .iter()
        .map(|row| {
            let (state, bytes) = match &row.after {
                Remeasured::Bytes(bytes) => ("measured", Some(*bytes)),
                Remeasured::Missing => ("missing", None),
                Remeasured::Failed(status) => (status.code(), None),
            };
            json!({
                "key": key_alias(aliases, &row.node, &row.key),
                "node": nodes[row.node.as_str()],
                "status": state,
                "baseline_estimated_bytes": row.before,
                "current_estimated_bytes": bytes,
                "difference_bytes": row.delta(),
            })
        })
        .collect();
    json!({
        "baseline_age_ms": millis(comparison.baseline.sampled_at.elapsed()),
        "baseline_prefix_filtered": !comparison.baseline.prefix.is_empty(),
        "recheck_age_ms": millis(comparison.checked_at.elapsed()),
        "keys": entries,
    })
}

fn command_entry(stats: &CommandStats, alias: &str) -> Value {
    const MAX_ROWS: usize = 50;
    let rows = |entries: &[CommandRow]| {
        CommandSort::Time
            .rows(entries)
            .into_iter()
            .take(MAX_ROWS)
            .map(|row| {
                json!({
                    "command": row.name,
                    "calls": row.counts.calls,
                    "execution_us": row.counts.time_us,
                    "failed_calls": row.counts.failed,
                    "rejected_calls": row.counts.rejected,
                    "cumulative_p99_us": row.p99_us,
                })
            })
            .collect::<Vec<_>>()
    };
    json!({
        "node": alias,
        "age_ms": millis(stats.observed_at.elapsed()),
        "row_limit": MAX_ROWS,
        "observed_commands": stats.rows.len(),
        "cumulative": rows(&stats.rows),
        "interval": stats.window.as_ref().map(|window| json!({
            "elapsed_ms": millis(window.elapsed),
            "observed_commands": window.rows.len(),
            "rows": rows(&window.rows),
        })),
    })
}

fn health_entry(row: &HealthRow, alias: &str, link: Option<&LinkScope<'_>>) -> Value {
    let expected = row
        .topology_primary
        .map(|is_primary| if is_primary { "primary" } else { "replica" });
    let (status, metrics) = match &row.reading {
        Err(error) => (error.code(), Value::Null),
        Ok(reading) => {
            let data = &reading.metrics;
            let replication = &data.replication;
            let persistence = &data.persistence;
            let role = data.role.map(|role| match role {
                Role::Primary => "primary",
                Role::Replica => "replica",
            });
            let metrics = json!({
                "age_ms": millis(reading.age()),
                "role": role,
                "role_changed": row.role_changed(),
                "replica_link_up": data.replica_link_up,
                "keyspace": data.keyspace,
                "replication": {
                    "connected_replicas": replication.connected_replicas,
                    "online_replicas": replication.online_replicas,
                    "offset_samples": replication.offset_samples,
                    "max_unacknowledged_bytes": replication.max_unacked_bytes,
                    "max_ack_age_seconds": replication.max_ack_age_seconds,
                    "upstream_idle_seconds": replication.upstream_idle_seconds,
                    "upstream_down_seconds": replication.upstream_down_seconds,
                    "full_sync_in_progress": replication.sync_in_progress,
                    "full_sync_bytes_read": replication.sync_read_bytes,
                    "full_sync_total_bytes": replication.sync_total_bytes,
                    "backlog_history_bytes": replication.backlog_history_bytes,
                    "backlog_capacity_bytes": replication.backlog_capacity_bytes,
                },
                "persistence": {
                    "rdb_saves_since_start": persistence.rdb_saves,
                    "rdb_changes_since_save": persistence.rdb_changes_since_save,
                    "rdb_save_in_progress": persistence.rdb_save_in_progress,
                    "rdb_background_status": persistence.rdb_background_status.map(|status| status.code()),
                    "aof_enabled": persistence.aof_enabled,
                    "aof_write_status": persistence.aof_write_status.map(|status| status.code()),
                    "aof_rewrite_in_progress": persistence.aof_rewrite_in_progress,
                    "aof_pending_fsync": persistence.aof_pending_fsync,
                    "aof_delayed_fsync": persistence.aof_delayed_fsync,
                },
                "probe_elapsed_ms": millis(reading.latency),
                "uptime_seconds": data.uptime,
                "used_memory_bytes": data.memory,
                "maxmemory_bytes": data.maxmemory,
                "operations_per_second": data.ops,
                "connected_clients": data.clients,
                "blocked_clients": data.blocked,
                "hit_rate_pct": data.lifetime_hit_rate(),
                "evicted_keys": data.evictions,
                "rejected_connections": data.rejected,
                "interval": row.interval.elapsed.map(|elapsed| json!({
                    "elapsed_ms": millis(elapsed),
                    "hit_rate_pct": row.interval.hit_rate,
                    "evicted_keys": row.interval.evictions,
                    "rejected_connections": row.interval.rejected,
                })),
            });
            ("read", metrics)
        }
    };
    let mut entry =
        json!({ "node": alias, "status": status, "topology_role": expected, "metrics": metrics });
    if let Some(scope) = link {
        let label = &row.node.label;
        entry["node_link"] = json!(scope.identifier(b"node", label.as_bytes()));
        if let Some(id) = row
            .reading
            .as_ref()
            .ok()
            .and_then(|reading| reading.metrics.process_id())
        {
            entry["process_link"] = json!(scope.process(label, id));
        }
    }
    entry
}

fn history_entry(history: &History, nodes: &BTreeMap<&str, String>) -> Value {
    let rounds: Vec<_> = history
        .rounds()
        .iter()
        .rev()
        .map(|round| {
            let samples: Vec<_> = round
                .samples
                .iter()
                .map(|sample| {
                    json!({
                        "node": nodes[sample.label.as_str()],
                        "status": sample.status,
                        "metrics": sample.metrics,
                    })
                })
                .collect();
            json!({
                "sequence": round.sequence,
                "source": round.source,
                "completed_at_unix_ms": round.completed_at_unix_ms,
                "target_nodes": round.target_nodes,
                "read_nodes": round.read_nodes,
                "omitted_nodes": round.omitted_nodes,
                "changed_processes": round.changed_processes,
                "changed_roles": round.changed_roles,
                "replication_failures": round.replication_failures,
                "persistence_failures": round.persistence_failures,
                "slow_probes": round.slow_probes,
                "evicting_nodes": round.evicting_nodes,
                "routing_changed": round.routing_changed,
                "nodes": samples,
            })
        })
        .collect();
    json!({"round_limit": ROUND_LIMIT, "per_round_node_limit": NODE_LIMIT,
        "discarded_rounds": history.discarded, "rounds": rounds})
}

pub fn now_millis() -> u64 {
    millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
