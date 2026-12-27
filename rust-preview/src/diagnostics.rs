use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use redis::Value;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::redis_scan::{Node, ScanStatus, connect, request};

const PROBE_BUDGET: Duration = Duration::from_secs(15);
const PROBE_CONCURRENCY: usize = 4;
pub const SLOWLOG_LIMIT: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Primary,
    Replica,
}

#[derive(Default)]
pub struct Replication {
    pub connected_replicas: Option<u64>,
    pub online_replicas: Option<u64>,
    pub offset_samples: u64,
    pub max_unacked_bytes: Option<u64>,
    pub max_ack_age_seconds: Option<u64>,
    pub upstream_idle_seconds: Option<u64>,
    pub upstream_down_seconds: Option<u64>,
    pub sync_in_progress: Option<bool>,
    pub sync_read_bytes: Option<u64>,
    pub sync_total_bytes: Option<u64>,
    pub backlog_history_bytes: Option<u64>,
    pub backlog_capacity_bytes: Option<u64>,
}

impl Replication {
    fn parse(fields: &HashMap<&str, &str>, role: Option<Role>) -> Self {
        let integer = |key| fields.get(key).and_then(|value| value.parse::<u64>().ok());
        let connected = integer("connected_slaves");
        let mut data = Self {
            connected_replicas: connected,
            ..Self::default()
        };
        if role == Some(Role::Primary) {
            let offset = integer("master_repl_offset");
            let mut reported = 0;
            let mut online = 0;
            for (key, row) in fields {
                if key
                    .strip_prefix("slave")
                    .is_none_or(|suffix| suffix.parse::<u64>().is_err())
                {
                    continue;
                }
                let mut state = None;
                let mut acknowledged = None;
                let mut age = None;
                for (name, value) in row.split(',').filter_map(|field| field.split_once('=')) {
                    match name {
                        "state" => state = Some(value),
                        "offset" => acknowledged = value.parse::<u64>().ok(),
                        "lag" => age = value.parse::<u64>().ok(),
                        _ => {}
                    }
                }
                reported += u64::from(state.is_some());
                if state == Some("online") {
                    online += 1;
                    if let Some(bytes) = offset
                        .zip(acknowledged)
                        .and_then(|(head, ack)| head.checked_sub(ack))
                    {
                        data.offset_samples += 1;
                        data.max_unacked_bytes = data.max_unacked_bytes.max(Some(bytes));
                    }
                    data.max_ack_age_seconds = data.max_ack_age_seconds.max(age);
                }
            }
            data.online_replicas = (connected == Some(reported)).then_some(online);
            if flag(fields.get("repl_backlog_active").copied()) == Some(true) {
                data.backlog_history_bytes = integer("repl_backlog_histlen");
                data.backlog_capacity_bytes = integer("repl_backlog_size");
            }
        }
        if role == Some(Role::Replica) {
            data.upstream_idle_seconds = integer("master_last_io_seconds_ago");
            data.upstream_down_seconds = integer("master_link_down_since_seconds");
            data.sync_in_progress = flag(fields.get("master_sync_in_progress").copied());
            if data.sync_in_progress == Some(true) {
                data.sync_read_bytes = integer("master_sync_read_bytes");
                data.sync_total_bytes =
                    integer("master_sync_total_bytes").filter(|bytes| *bytes > 0);
            }
        }
        data
    }
}

fn flag(value: Option<&str>) -> Option<bool> {
    match value {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteStatus {
    Ok,
    Error,
}

impl WriteStatus {
    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("ok") => Some(Self::Ok),
            Some("err") => Some(Self::Error),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

#[derive(Default)]
pub struct Persistence {
    pub rdb_saves: Option<u64>,
    pub rdb_changes_since_save: Option<u64>,
    pub rdb_save_in_progress: Option<bool>,
    pub rdb_background_status: Option<WriteStatus>,
    pub aof_enabled: Option<bool>,
    pub aof_write_status: Option<WriteStatus>,
    pub aof_rewrite_in_progress: Option<bool>,
    pub aof_pending_fsync: Option<u64>,
    pub aof_delayed_fsync: Option<u64>,
}

impl Persistence {
    pub fn write_failed(&self) -> bool {
        self.rdb_background_status == Some(WriteStatus::Error)
            || self.aof_write_status == Some(WriteStatus::Error)
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub struct DatabaseStats {
    pub keys: u64,
    pub expiring_keys: u64,
    pub average_ttl_ms: Option<u64>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Keyspace {
    pub complete: bool,
    pub databases: BTreeMap<u32, DatabaseStats>,
}

impl Keyspace {
    fn parse(info: &str) -> Option<Self> {
        // Redis returns the section heading even if no DB contains any keys.
        let mut lines = info.lines().map(str::trim);
        lines.find(|line| line.eq_ignore_ascii_case("# Keyspace"))?;
        let mut keyspace = Self {
            complete: true,
            ..Self::default()
        };
        for line in lines
            .take_while(|line| !line.starts_with('#'))
            .filter(|line| !line.is_empty())
        {
            if let Some((db, stats)) = Self::parse_db(line) {
                if keyspace.databases.insert(db, stats).is_some() {
                    keyspace.complete = false;
                }
            } else {
                keyspace.complete = false;
            }
        }
        Some(keyspace)
    }

    fn parse_db(line: &str) -> Option<(u32, DatabaseStats)> {
        let (name, values) = line.split_once(':')?;
        let db = name.strip_prefix("db")?.parse().ok()?;
        let mut keys = None;
        let mut expiring = None;
        let mut average = None;
        for (field, value) in values.split(',').filter_map(|pair| pair.split_once('=')) {
            match field {
                "keys" => keys = value.parse::<u64>().ok(),
                "expires" => expiring = value.parse::<u64>().ok(),
                "avg_ttl" => average = value.parse::<u64>().ok(),
                _ => {}
            }
        }
        let (keys, expiring_keys) = keys
            .zip(expiring)
            .filter(|(keys, expires)| expires <= keys)?;
        Some((
            db,
            DatabaseStats {
                keys,
                expiring_keys,
                average_ttl_ms: average.filter(|ttl| expiring_keys > 0 && *ttl > 0),
            },
        ))
    }

    pub fn database(&self, db: u32) -> Option<DatabaseStats> {
        self.databases
            .get(&db)
            .copied()
            .or_else(|| self.complete.then(DatabaseStats::default))
    }
}

#[derive(Default)]
pub struct Metrics {
    pub version: Option<String>,
    pub role: Option<Role>,
    pub replica_link_up: Option<bool>,
    pub replication: Replication,
    pub persistence: Persistence,
    pub keyspace: Option<Keyspace>,
    pub uptime: Option<u64>,
    pub memory: Option<u64>,
    pub maxmemory: Option<u64>,
    pub ops: Option<u64>,
    pub clients: Option<u64>,
    pub blocked: Option<u64>,
    pub evictions: Option<u64>,
    pub rejected: Option<u64>,
    run_id: Option<String>,
    hits: Option<u64>,
    misses: Option<u64>,
}

impl Metrics {
    pub fn process_id(&self) -> Option<&str> {
        self.run_id.as_deref()
    }

    fn parse(info: &str) -> Self {
        let fields: HashMap<_, _> = info
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                Some((key, value.trim()))
            })
            .collect();
        let get = |key| fields.get(key).copied().filter(|value| !value.is_empty());
        let integer = |key| get(key).and_then(|value| value.parse().ok());
        let role = match get("role") {
            Some("master") => Some(Role::Primary),
            Some("slave" | "replica") => Some(Role::Replica),
            _ => None,
        };
        let replica_link_up = match get("master_link_status") {
            Some("up") => Some(true),
            Some("down") => Some(false),
            _ => None,
        };
        let rdb_saves = integer("rdb_saves");
        let rdb_status = WriteStatus::parse(get("rdb_last_bgsave_status"));
        let aof_enabled = flag(get("aof_enabled"));
        Self {
            version: get("redis_version").map(str::to_owned),
            role,
            replica_link_up,
            replication: Replication::parse(&fields, role),
            keyspace: Keyspace::parse(info),
            persistence: Persistence {
                rdb_saves,
                rdb_changes_since_save: integer("rdb_changes_since_last_save"),
                rdb_save_in_progress: flag(get("rdb_bgsave_in_progress")),
                rdb_background_status: rdb_status
                    .filter(|status| *status == WriteStatus::Error || rdb_saves != Some(0)),
                aof_enabled,
                aof_write_status: aof_enabled
                    .filter(|enabled| *enabled)
                    .and_then(|_| WriteStatus::parse(get("aof_last_write_status"))),
                aof_rewrite_in_progress: flag(get("aof_rewrite_in_progress")),
                aof_pending_fsync: integer("aof_pending_bio_fsync"),
                aof_delayed_fsync: integer("aof_delayed_fsync"),
            },
            uptime: integer("uptime_in_seconds"),
            memory: integer("used_memory"),
            maxmemory: integer("maxmemory"),
            ops: integer("instantaneous_ops_per_sec"),
            clients: integer("connected_clients"),
            blocked: integer("blocked_clients"),
            evictions: integer("evicted_keys"),
            rejected: integer("rejected_connections"),
            run_id: get("run_id").map(str::to_owned),
            hits: integer("keyspace_hits"),
            misses: integer("keyspace_misses"),
        }
    }

    pub fn lifetime_hit_rate(&self) -> Option<f64> {
        hit_rate(self.hits?, self.misses?)
    }
}

#[derive(Default)]
pub struct Interval {
    pub elapsed: Option<Duration>,
    pub hit_rate: Option<f64>,
    pub evictions: Option<u64>,
    pub rejected: Option<u64>,
}

fn hit_rate(hits: u64, misses: u64) -> Option<f64> {
    let total = u128::from(hits) + u128::from(misses);
    if total == 0 {
        return None;
    }
    Some(100.0 * hits as f64 / total as f64)
}

pub struct Reading {
    pub metrics: Metrics,
    pub latency: Duration,
    observed_at: Instant,
}

impl Reading {
    pub fn age(&self) -> Duration {
        self.observed_at.elapsed()
    }

    pub fn interval_since(&self, previous: &Self) -> Interval {
        let (current, prior) = (&self.metrics, &previous.metrics);
        let (Some(current_uptime), Some(prior_uptime)) = (current.uptime, prior.uptime) else {
            return Interval::default();
        };
        if current.run_id.is_none()
            || current.run_id != prior.run_id
            || current_uptime < prior_uptime
        {
            return Interval::default();
        }
        let elapsed = self
            .observed_at
            .saturating_duration_since(previous.observed_at);
        let difference =
            |current: Option<u64>, previous: Option<u64>| current?.checked_sub(previous?);
        let hit_rate = difference(current.hits, prior.hits)
            .zip(difference(current.misses, prior.misses))
            .and_then(|(hits, misses)| hit_rate(hits, misses));
        Interval {
            elapsed: Some(elapsed),
            hit_rate,
            evictions: difference(current.evictions, prior.evictions),
            rejected: difference(current.rejected, prior.rejected),
        }
    }
}

pub struct HealthRow {
    pub node: Node,
    pub topology_primary: Option<bool>,
    pub reading: Result<Reading, ScanStatus>,
    pub interval: Interval,
    pub process_changed: bool,
}

impl HealthRow {
    pub fn new(
        node: Node,
        topology_primary: Option<bool>,
        reading: Result<Reading, ScanStatus>,
    ) -> Self {
        Self {
            node,
            topology_primary,
            reading,
            interval: Interval::default(),
            process_changed: false,
        }
    }

    pub fn role_changed(&self) -> bool {
        let Some(expected) = self.topology_primary else {
            return false;
        };
        self.reading
            .as_ref()
            .ok()
            .and_then(|reading| reading.metrics.role)
            .is_some_and(|role| (role == Role::Primary) != expected)
    }
}

pub fn compare_health(rows: &mut [HealthRow], previous: &[HealthRow]) {
    let previous: HashMap<_, _> = previous
        .iter()
        .filter_map(|row| {
            row.reading
                .as_ref()
                .ok()
                .map(|reading| (row.node.label.as_str(), reading))
        })
        .collect();
    for row in rows {
        if let Some((reading, last)) = row
            .reading
            .as_ref()
            .ok()
            .zip(previous.get(row.node.label.as_str()))
        {
            row.interval = reading.interval_since(last);
            row.process_changed = reading
                .metrics
                .process_id()
                .zip(last.metrics.process_id())
                .is_some_and(|(current, prior)| current != prior)
                || reading
                    .metrics
                    .uptime
                    .zip(last.metrics.uptime)
                    .is_some_and(|(current, prior)| current < prior);
        }
    }
}

pub async fn health(nodes: Vec<(Node, Option<bool>)>, cancel: CancellationToken) -> Vec<HealthRow> {
    let deadline = Instant::now() + PROBE_BUDGET;
    stream::iter(nodes)
        .map(|(node, topology_primary)| {
            let cancel = &cancel;
            async move {
                let start = Instant::now();
                let reading = request(deadline, cancel, async {
                    let mut connection = connect(&node).await?;
                    let info: String = redis::cmd("INFO").query_async(&mut connection).await?;
                    let observed_at = Instant::now();
                    Ok(Reading {
                        metrics: Metrics::parse(&info),
                        observed_at,
                        latency: observed_at - start,
                    })
                })
                .await;
                HealthRow::new(node, topology_primary, reading)
            }
        })
        .buffered(PROBE_CONCURRENCY)
        .collect()
        .await
}

#[derive(Clone, Copy, Default)]
pub struct CommandCounts {
    pub calls: u64,
    pub time_us: u64,
    pub failed: Option<u64>,
    pub rejected: Option<u64>,
}

impl CommandCounts {
    fn since(self, previous: Self) -> Option<Self> {
        let difference = |current: Option<u64>, old: Option<u64>| match (current, old) {
            (Some(current), Some(old)) => current.checked_sub(old).map(Some),
            _ => Some(None),
        };
        Some(Self {
            calls: self.calls.checked_sub(previous.calls)?,
            time_us: self.time_us.checked_sub(previous.time_us)?,
            failed: difference(self.failed, previous.failed)?,
            rejected: difference(self.rejected, previous.rejected)?,
        })
    }

    fn has_activity(self) -> bool {
        self.calls > 0 || self.time_us > 0 || self.failed > Some(0) || self.rejected > Some(0)
    }
}

pub struct CommandRow {
    pub name: String,
    pub counts: CommandCounts,
    pub p99_us: Option<f64>,
}

pub struct CommandWindow {
    pub elapsed: Duration,
    pub rows: Vec<CommandRow>,
}

#[derive(Default, Clone, Copy)]
pub enum CommandSort {
    #[default]
    Time,
    Calls,
    P99,
}

impl CommandSort {
    pub fn next(self) -> Self {
        match self {
            Self::Time => Self::Calls,
            Self::Calls => Self::P99,
            Self::P99 => Self::Time,
        }
    }

    pub fn rows(self, input: &[CommandRow]) -> Vec<&CommandRow> {
        let mut rows: Vec<_> = input.iter().collect();
        rows.sort_unstable_by(|a, b| {
            let order = match self {
                Self::Time => b.counts.time_us.cmp(&a.counts.time_us),
                Self::Calls => b.counts.calls.cmp(&a.counts.calls),
                Self::P99 => b
                    .p99_us
                    .unwrap_or(-1.0)
                    .total_cmp(&a.p99_us.unwrap_or(-1.0)),
            };
            order.then_with(|| a.name.cmp(&b.name))
        });
        rows
    }
}

pub struct CommandStats {
    pub node: Node,
    pub rows: Vec<CommandRow>,
    pub window: Option<CommandWindow>,
    pub observed_at: Instant,
    pub had_previous: bool,
    process: Option<(String, u64)>,
}

impl CommandStats {
    pub fn visible_rows(&self, interval: bool) -> &[CommandRow] {
        match (interval, &self.window) {
            (true, Some(window)) => &window.rows,
            _ => &self.rows,
        }
    }

    fn window_since(&self, previous: &Self) -> Option<CommandWindow> {
        let ((id, uptime), (prior_id, prior_uptime)) =
            self.process.as_ref().zip(previous.process.as_ref())?;
        if self.node.label != previous.node.label || id != prior_id || uptime < prior_uptime {
            return None;
        }
        let mut earlier: HashMap<_, _> = previous
            .rows
            .iter()
            .map(|row| (row.name.as_str(), row.counts))
            .collect();
        let mut rows = Vec::new();
        for row in &self.rows {
            let known = earlier.remove(row.name.as_str());
            let initial = CommandCounts {
                failed: row.counts.failed.map(|_| 0),
                rejected: row.counts.rejected.map(|_| 0),
                ..CommandCounts::default()
            };
            let counts = row.counts.since(known.unwrap_or(initial))?;
            if counts.has_activity() {
                rows.push(CommandRow {
                    name: row.name.clone(),
                    counts,
                    p99_us: row.p99_us,
                });
            }
        }
        // Reset counters can disappear from INFO until their command runs again.
        earlier.is_empty().then_some(CommandWindow {
            elapsed: self.observed_at.duration_since(previous.observed_at),
            rows,
        })
    }
}

pub async fn command_stats(
    node: Node,
    previous: Option<&CommandStats>,
    cancel: CancellationToken,
) -> Result<CommandStats> {
    let deadline = Instant::now() + PROBE_BUDGET;
    let (stats, mut connection) = request(deadline, &cancel, async {
        let mut connection = connect(&node).await?;
        let stats: String = redis::cmd("INFO")
            .arg("commandstats")
            .query_async(&mut connection)
            .await?;
        Ok((stats, connection))
    })
    .await
    .map_err(|status| anyhow::anyhow!("INFO commandstats 读取失败（{}）", status.label()))?;
    let observed_at = Instant::now();
    let server: Option<String> = request(
        deadline,
        &cancel,
        redis::cmd("INFO")
            .arg("server")
            .query_async(&mut connection),
    )
    .await
    .ok();
    let latency: Option<String> = request(
        deadline,
        &cancel,
        redis::cmd("INFO")
            .arg("latencystats")
            .query_async(&mut connection),
    )
    .await
    .ok();
    let process = server.and_then(|info| {
        let metrics = Metrics::parse(&info);
        metrics.run_id.zip(metrics.uptime)
    });
    let mut capture = CommandStats {
        node,
        rows: parse_command_stats(&stats, latency.as_deref().unwrap_or("")),
        window: None,
        observed_at,
        had_previous: previous.is_some(),
        process,
    };
    capture.window = previous.and_then(|prior| capture.window_since(prior));
    Ok(capture)
}

fn parse_command_stats(stats: &str, latency: &str) -> Vec<CommandRow> {
    let percentiles: HashMap<_, _> = latency
        .lines()
        .filter_map(|line| {
            let (name, fields) = line
                .strip_prefix("latency_percentiles_usec_")?
                .split_once(':')?;
            let p99 = fields.split(',').find_map(|field| {
                let (percentile, value) = field.split_once('=')?;
                let percentile = percentile.trim().strip_prefix('p')?.parse::<f64>().ok()?;
                let value = value.trim().parse::<f64>().ok()?;
                (percentile == 99.0 && value.is_finite() && value >= 0.0).then_some(value)
            })?;
            Some((name, p99))
        })
        .collect();
    stats
        .lines()
        .filter_map(|line| {
            let (name, fields) = line.strip_prefix("cmdstat_")?.split_once(':')?;
            let fields: HashMap<_, _> = fields
                .split(',')
                .filter_map(|field| field.split_once('='))
                .collect();
            let number = |key| fields.get(key).and_then(|value| value.trim().parse().ok());
            Some(CommandRow {
                name: command_name(name)?,
                counts: CommandCounts {
                    calls: number("calls")?,
                    time_us: number("usec")?,
                    failed: number("failed_calls"),
                    rejected: number("rejected_calls"),
                },
                p99_us: percentiles.get(name).copied(),
            })
        })
        .collect()
}

fn command_name(name: &str) -> Option<String> {
    (!name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-|".contains(&byte)))
    .then(|| name.to_ascii_uppercase())
}

pub struct SlowEntry {
    pub id: u64,
    pub epoch: u64,
    pub micros: u64,
    pub command: String,
}

pub struct Slowlog {
    pub node: Node,
    pub entries: Vec<SlowEntry>,
    pub checked_at: Instant,
}

pub async fn slowlog(node: Node, cancel: CancellationToken) -> Result<Slowlog> {
    let deadline = Instant::now() + PROBE_BUDGET;
    let reply = request(deadline, &cancel, async {
        let mut connection = connect(&node).await?;
        redis::cmd("SLOWLOG")
            .arg("GET")
            .arg(SLOWLOG_LIMIT)
            .query_async(&mut connection)
            .await
    })
    .await
    .map_err(|status| anyhow::anyhow!("SLOWLOG GET 读取失败（{}）", status.label()))?;
    let entries = parse_slowlog(&reply)?;
    Ok(Slowlog {
        node,
        entries,
        checked_at: Instant::now(),
    })
}

fn parse_slowlog(reply: &Value) -> Result<Vec<SlowEntry>> {
    reply
        .as_sequence()
        .context("Redis 返回了无法读取的慢日志")?
        .iter()
        .take(SLOWLOG_LIMIT)
        .map(|entry| {
            let fields = entry
                .as_sequence()
                .filter(|fields| fields.len() >= 4)
                .context("Redis 慢日志条目格式异常")?;
            // Redis puts key names, command parameters, and client details in the remaining fields.
            // Keep only the normalized command name and numbers in the application state.
            let command = fields[3]
                .as_sequence()
                .and_then(|args| args.first())
                .and_then(|value| redis::from_redis_value_ref::<String>(value).ok())
                .and_then(|name| command_name(&name))
                .unwrap_or_else(|| "—".to_owned());
            Ok(SlowEntry {
                id: redis::from_redis_value_ref(&fields[0])?,
                epoch: redis::from_redis_value_ref(&fields[1])?,
                micros: redis::from_redis_value_ref(&fields[2])?,
                command,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyspace_distinguishes_empty_missing_and_partial_inventory() {
        assert!(Keyspace::parse("# Server\r\nredis_version:7.4.0\r\n").is_none());
        let empty =
            Keyspace::parse("# Keyspace\r\n\r\n# Stats\r\ndb4:keys=5,expires=0\r\n").unwrap();
        assert!(empty.complete && empty.databases.is_empty());
        assert_eq!(empty.database(4).unwrap().keys, 0);
        let partial = Keyspace::parse(concat!(
            "# Keyspace\r\n",
            "db7:keys=5,expires=2,avg_ttl=500,subexpiry=2\r\n",
            "db2:keys=1,expires=2,avg_ttl=1\r\n",
            "db0:keys=9,expires=1,avg_ttl=0\r\n",
        ))
        .unwrap();
        assert!(!partial.complete);
        assert_eq!(
            partial.databases.keys().copied().collect::<Vec<_>>(),
            [0, 7]
        );
        assert!(partial.database(2).is_none());
        assert_eq!(partial.database(7).unwrap().average_ttl_ms, Some(500));
        assert!(partial.database(0).unwrap().average_ttl_ms.is_none());
    }

    #[test]
    fn replication_only_measures_online_replicas_with_comparable_offsets() {
        let metrics = Metrics::parse(concat!(
            "role:master\nconnected_slaves:4\nmaster_repl_offset:1000\n",
            "slave0:ip=private,port=6379,offset=950,lag=3,state=online\n",
            "slave1:state=online,offset=1200,lag=2\n",
            "slave2:state=wait_bgsave,offset=0,lag=20\n",
            "slave3:state=online,offset=bad,lag=-1\n",
            "repl_backlog_active:1\nrepl_backlog_histlen:200\nrepl_backlog_size:256\n",
        ));
        let data = &metrics.replication;
        assert_eq!(data.online_replicas, Some(3));
        assert_eq!(data.max_unacked_bytes, Some(50));
        assert_eq!(data.max_ack_age_seconds, Some(3));
        assert_eq!(data.offset_samples, 1);
        assert_eq!(data.backlog_history_bytes, Some(200));
        assert_eq!(data.backlog_capacity_bytes, Some(256));

        let partial = Metrics::parse("role:master\nconnected_slaves:2\nslave0:state=online");
        assert_eq!(partial.replication.online_replicas, None);
        assert_eq!(partial.replication.max_unacked_bytes, None);
        let idle = Metrics::parse("role:master\nconnected_slaves:0");
        assert_eq!(idle.replication.online_replicas, Some(0));
        assert_eq!(idle.replication.max_unacked_bytes, None);
    }

    #[test]
    fn durability_preserves_unknowns_and_reports_explicit_errors() {
        let metrics = Metrics::parse(concat!(
            "role:slave\nmaster_link_status:down\nmaster_last_io_seconds_ago:-1\n",
            "master_link_down_since_seconds:30\nmaster_sync_in_progress:1\n",
            "master_sync_read_bytes:512\nmaster_sync_total_bytes:0\n",
            "rdb_saves:0\nrdb_last_bgsave_status:err\naof_enabled:0\naof_last_write_status:ok\n",
        ));
        assert_eq!(metrics.replica_link_up, Some(false));
        assert_eq!(metrics.replication.upstream_idle_seconds, None);
        assert_eq!(metrics.replication.upstream_down_seconds, Some(30));
        assert_eq!(metrics.replication.sync_read_bytes, Some(512));
        assert_eq!(metrics.replication.sync_total_bytes, None);
        assert!(metrics.persistence.write_failed());
        assert!(metrics.persistence.aof_write_status.is_none());
        let unobserved = Metrics::parse(
            "rdb_saves:0\nrdb_last_bgsave_status:ok\naof_enabled:1\naof_last_write_status:unknown",
        );
        assert!(unobserved.persistence.rdb_background_status.is_none());
        assert!(unobserved.persistence.aof_write_status.is_none());
        assert!(!unobserved.persistence.write_failed());
    }

    #[test]
    fn interval_uses_counter_deltas_and_ignores_restarts_and_resets() {
        let old = Reading {
            metrics: Metrics::parse(
                "run_id:a\r\nuptime_in_seconds:40\r\nkeyspace_hits:101\r\nkeyspace_misses:101\r\nevicted_keys:50\r\nrejected_connections:6",
            ),
            observed_at: Instant::now(),
            latency: Duration::ZERO,
        };
        let mut updated = Reading {
            metrics: Metrics::parse(
                "run_id:a\r\nuptime_in_seconds:41\r\nkeyspace_hits:110\r\nkeyspace_misses:102\r\nevicted_keys:49\r\nrejected_connections:8",
            ),
            observed_at: old.observed_at + Duration::from_secs(1),
            latency: Duration::ZERO,
        };
        let interval = updated.interval_since(&old);
        assert_eq!(interval.hit_rate, Some(90.0));
        assert_eq!(interval.evictions, None);
        assert_eq!(interval.rejected, Some(2));
        updated.metrics.run_id = Some("b".into());
        assert_eq!(updated.interval_since(&old).elapsed, None);
        assert_eq!(
            Metrics::parse("keyspace_hits:0\r\nkeyspace_misses:0").lifetime_hit_rate(),
            None
        );
    }

    #[test]
    fn slowlog_keeps_only_command_name_and_numeric_fields() {
        let text = |text: &str| Value::BulkString(text.as_bytes().to_owned());
        let reply = Value::Array(vec![Value::Array(vec![
            Value::Int(2),
            Value::Int(1_500_000_000),
            Value::Int(27),
            Value::Array(vec![text("HSET"), text("private:key"), text("credential")]),
            text("192.0.2.1:123"),
            text("private-client"),
        ])]);
        let logs = parse_slowlog(&reply).unwrap();
        assert_eq!(logs[0].command, "HSET");
        assert_eq!(logs[0].micros, 27);
        assert_eq!(logs[0].epoch, 1_500_000_000);
    }
}
