use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, error::Elapsed, sleep_until, timeout_at};

use crate::{
    incident::{Incident, now_millis, save_local_report, write_report_json},
    key_detail::{Detail, KeyFields, KeyType, MissingKey, PrimaryUnconfirmed, Reading},
    key_expectations::{CheckStatus, Expectations, Verification},
    key_lookup::{BatchLookup, RoutingStats},
    profiles::Login,
    redis_scan::{MEMORY_USAGE_SAMPLES, Topology},
};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_KEY_BYTES: usize = 4096;
const MAX_KEYS: usize = 200;
const CONCURRENCY: usize = 4;
const BUDGET: Duration = Duration::from_secs(15);
const SENTINEL_SETTLE: Duration = Duration::from_secs(3);
const SENTINEL_RECHECK: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
#[serde(untagged)]
enum InputKey {
    Text(String),
    Object(KeyEntry),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyEntry {
    key: Option<String>,
    hex: Option<String>,
    expect: Option<Expectations>,
}

pub enum Mode {
    Inspect,
    Verify,
    Copy,
}

pub struct AuditTarget {
    key: Vec<u8>,
    expect: Option<Expectations>,
    fields: KeyFields,
}

impl AuditTarget {
    pub fn into_key(self) -> Vec<u8> {
        self.key
    }
}

pub fn read_keys(path: &Path, mode: Mode) -> Result<Vec<AuditTarget>> {
    let metadata = path.metadata().context("无法访问 Key 名单")?;
    ensure!(metadata.is_file(), "Key 名单必须是普通文件");
    ensure!(metadata.len() <= MAX_FILE_BYTES, "Key 名单超过 1 MiB");
    let mut input = Vec::new();
    File::open(path)
        .context("无法打开 Key 名单")?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut input)
        .context("无法读取 Key 名单")?;
    ensure!(input.len() as u64 <= MAX_FILE_BYTES, "Key 名单超过 1 MiB");
    let inputs: Vec<InputKey> = serde_json::from_slice(&input).map_err(|error| {
        anyhow::anyhow!(
            "Key 名单格式无效（第 {} 行，第 {} 列）",
            error.line(),
            error.column()
        )
    })?;
    ensure!(
        (1..=MAX_KEYS).contains(&inputs.len()),
        "Key 名单必须包含 1 到 {MAX_KEYS} 项"
    );
    inputs
        .into_iter()
        .enumerate()
        .map(|(index, input)| {
            let (key, expect) = match input {
                InputKey::Text(text) => (text.into_bytes(), None),
                InputKey::Object(KeyEntry {
                    key: Some(key),
                    hex: None,
                    expect,
                }) => (key.into_bytes(), expect),
                InputKey::Object(KeyEntry {
                    key: None,
                    hex: Some(hex),
                    expect,
                }) => {
                    ensure!(
                        hex.len() <= MAX_KEY_BYTES * 2,
                        "第 {} 个 Key 超过 {MAX_KEY_BYTES} 字节",
                        index + 1
                    );
                    let decoded = decode_hex(hex.as_bytes())
                        .with_context(|| format!("第 {} 个 Key 的十六进制编码无效", index + 1))?;
                    (decoded, expect)
                }
                InputKey::Object(_) => {
                    anyhow::bail!("第 {} 个 Key 必须且只能提供 key 或 hex", index + 1)
                }
            };
            ensure!(
                key.len() <= MAX_KEY_BYTES,
                "第 {} 个 Key 超过 {MAX_KEY_BYTES} 字节",
                index + 1
            );
            if let Some(expect) = &expect {
                expect
                    .validate()
                    .with_context(|| format!("第 {} 个 Key 的 expect 无效", index + 1))?;
            }
            let fields = match mode {
                Mode::Inspect => KeyFields::ALL,
                Mode::Copy => {
                    ensure!(
                        expect.is_none(),
                        "第 {} 个 Key 的复制名单不能包含 expect",
                        index + 1
                    );
                    KeyFields::ALL
                }
                Mode::Verify => expect
                    .as_ref()
                    .with_context(|| format!("第 {} 个 Key 缺少 expect", index + 1))?
                    .fields(),
            };
            Ok(AuditTarget {
                key,
                expect,
                fields,
            })
        })
        .collect()
}

fn decode_hex(value: &[u8]) -> Option<Vec<u8>> {
    let (pairs, remainder) = value.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| {
            let high = char::from(high).to_digit(16)?;
            let low = char::from(low).to_digit(16)?;
            Some(((high << 4) | low) as u8)
        })
        .collect()
}

pub struct Observation {
    status: &'static str,
    node: Option<String>,
    kind: Option<&'static str>,
    ttl: Option<Reading<i64>>,
    memory: Option<Reading<u64>>,
}

impl Observation {
    fn without_reading(status: &'static str) -> Self {
        Self {
            status,
            node: None,
            kind: None,
            ttl: None,
            memory: None,
        }
    }

    fn from_detail(detail: Detail) -> Self {
        let ttl = match detail.ttl {
            Reading::Read(-2) => Reading::Missing,
            Reading::Read(seconds) if seconds < -2 => Reading::Unavailable,
            reading => reading,
        };
        let complete = ttl.is_complete() && detail.bytes.is_complete();
        Self {
            status: if complete { "read" } else { "partial" },
            node: Some(detail.key.node.label),
            kind: Some(detail.kind.map_or("other", KeyType::name)),
            ttl: Some(ttl),
            memory: Some(detail.bytes),
        }
    }

    fn from_error(error: anyhow::Error) -> Self {
        let status = if error.is::<MissingKey>() {
            "missing"
        } else if let Some(redis) = error.downcast_ref::<redis::RedisError>() {
            if redis.code() == Some("NOPERM") {
                "permission_denied"
            } else if redis.is_timeout() {
                "timeout"
            } else {
                "unavailable"
            }
        } else if error.is::<Elapsed>() {
            "timeout"
        } else {
            "unavailable"
        };
        Self::without_reading(status)
    }

    fn present(&self) -> Option<bool> {
        if self.status == "missing" {
            Some(false)
        } else if matches!(self.ttl, Some(Reading::Missing))
            || matches!(self.memory, Some(Reading::Missing))
        {
            None
        } else {
            self.kind.map(|_| true)
        }
    }

    pub fn label(&self) -> &'static str {
        match self.status {
            "read" => "已读取",
            "partial" => "部分可读",
            "missing" => "不存在",
            "permission_denied" => "权限不足",
            "timeout" | "deadline" => "读取超时",
            "primary_unconfirmed" => "主节点未确认",
            _ => "无法读取",
        }
    }

    pub fn observed(&self, rule: &str) -> String {
        match rule {
            "exists" => self
                .present()
                .map_or(
                    self.label(),
                    |present| {
                        if present { "存在" } else { "不存在" }
                    },
                )
                .into(),
            "type" => self.kind.unwrap_or_else(|| self.label()).into(),
            "ttl" => self.field(self.ttl, |ttl| {
                if ttl == -1 {
                    "永久".into()
                } else {
                    format!("{ttl} 秒")
                }
            }),
            "max_estimated_bytes" => self.field(self.memory, |bytes| format!("{bytes} B")),
            _ => String::new(),
        }
    }

    fn field<T>(
        &self,
        reading: Option<Reading<T>>,
        format_value: impl FnOnce(T) -> String,
    ) -> String {
        match reading {
            Some(Reading::Read(value)) => format_value(value),
            Some(Reading::PermissionDenied) => "权限不足".into(),
            Some(Reading::Missing) => "已不存在".into(),
            Some(Reading::Unavailable) => "无法读取".into(),
            Some(Reading::NotRequested) => "未读取".into(),
            None => self.label().into(),
        }
    }
}

pub struct Row {
    pub key: Vec<u8>,
    pub expect: Option<Expectations>,
    pub reading: Observation,
    pub verification: Option<Verification>,
}

impl Row {
    pub fn status(&self) -> Option<CheckStatus> {
        self.verification
            .as_ref()
            .map(|verification| verification.status)
    }

    pub fn differs_from(&self, other: &Self) -> bool {
        self.verification != other.verification
    }
}

pub struct Audit {
    pub mode: &'static str,
    pub db: i64,
    pub rows: Vec<Row>,
    pub check_counts: BTreeMap<CheckStatus, usize>,
    pub primary_confirmed: Option<bool>,
    replayed: bool,
    routing: Option<RoutingStats>,
    counts: BTreeMap<&'static str, usize>,
    completed_at: u64,
}

async fn read_pass(
    lookup: &BatchLookup,
    keys: &[AuditTarget],
    deadline: Instant,
    sentinel: bool,
) -> Option<Vec<(usize, Observation)>> {
    let mut requests = stream::iter(keys.iter().enumerate())
        .map(|(index, target)| async move {
            let reading = if Instant::now() >= deadline {
                Observation::without_reading("deadline")
            } else {
                match timeout_at(deadline, lookup.open(target.key.clone(), target.fields)).await {
                    Ok(Ok(detail)) => Observation::from_detail(detail),
                    Ok(Err(error))
                        if sentinel
                            && (error.is::<PrimaryUnconfirmed>()
                                || error.is::<Elapsed>()
                                || error
                                    .downcast_ref::<redis::RedisError>()
                                    .is_some_and(redis::RedisError::is_io_error)) =>
                    {
                        return None;
                    }
                    Ok(Err(error)) => Observation::from_error(error),
                    Err(_) => Observation::without_reading("deadline"),
                }
            };
            Some((index, reading))
        })
        .buffer_unordered(CONCURRENCY);
    let mut observations = Vec::with_capacity(keys.len());
    while let Some(row) = requests.next().await {
        observations.push(row?);
    }
    Some(observations)
}

async fn confirm_primary(
    lookup: &BatchLookup,
    deadline: Instant,
    interrupted: bool,
) -> Option<(Topology, bool)> {
    let settle = (Instant::now() + SENTINEL_SETTLE).min(deadline);
    while Instant::now() < deadline {
        let resolved = timeout_at(deadline, lookup.confirm_sentinel())
            .await
            .ok()
            .and_then(Result::ok);
        // A socket can time out before Sentinel publishes the promoted endpoint.
        if !interrupted
            || Instant::now() >= settle
            || resolved.as_ref().is_some_and(|(_, same)| !same)
        {
            return resolved;
        }
        sleep_until((Instant::now() + SENTINEL_RECHECK).min(settle)).await;
    }
    None
}

pub async fn write(login: &Login, keys: Vec<AuditTarget>, output: impl Write) -> Result<ExitCode> {
    let audit = run(login.connect().await?, keys).await?;
    audit.write_report(output)?;
    Ok(audit.exit_code())
}

pub async fn run(topology: Topology, keys: Vec<AuditTarget>) -> Result<Audit> {
    let mode = Incident::mode(&topology);
    let db = topology.db();
    let clustered = topology.clustered;
    let sentinel = topology.sentinel_service().is_some();
    let mut lookup = BatchLookup::new(topology);
    let deadline = Instant::now() + BUDGET;
    let mut replayed = false;
    let (mut observations, primary_confirmed) = loop {
        let readings = read_pass(&lookup, &keys, deadline, sentinel).await;
        if !sentinel {
            break (readings.context("无法完成 Key 检查")?, None);
        }
        if let Some((refreshed, same_primary)) =
            confirm_primary(&lookup, deadline, readings.is_none()).await
        {
            if same_primary && let Some(readings) = readings {
                break (readings, Some(true));
            }
            if !replayed && Instant::now() < deadline {
                // Discard every reading from the earlier attempt to keep one primary per result.
                lookup = BatchLookup::new(refreshed);
                replayed = true;
                continue;
            }
        }
        let unconfirmed = (0..keys.len())
            .map(|index| (index, Observation::without_reading("primary_unconfirmed")))
            .collect();
        break (unconfirmed, Some(false));
    };
    let routing = clustered.then(|| lookup.routing_stats());
    drop(lookup);
    observations.sort_unstable_by_key(|(index, _)| *index);

    let mut counts = BTreeMap::new();
    let mut check_counts = BTreeMap::new();
    let rows: Vec<_> = observations
        .into_iter()
        .zip(keys)
        .map(|((_, reading), target)| {
            let verification = target.expect.as_ref().map(|expect| {
                expect.check(
                    reading.present(),
                    reading.kind,
                    reading.ttl.and_then(Reading::value),
                    reading.memory.and_then(Reading::value),
                )
            });
            *counts.entry(reading.status).or_insert(0usize) += 1;
            if let Some(verification) = &verification {
                *check_counts.entry(verification.status).or_insert(0usize) += 1;
            }
            Row {
                key: target.key,
                expect: target.expect,
                reading,
                verification,
            }
        })
        .collect();
    Ok(Audit {
        mode,
        db,
        rows,
        counts,
        check_counts,
        primary_confirmed,
        replayed,
        routing,
        completed_at: now_millis(),
    })
}

impl Audit {
    pub fn save(&self, path: &Path) -> Result<PathBuf> {
        save_local_report(path, |file| self.write_report(file))
    }

    pub fn targets(&self) -> Result<Vec<AuditTarget>> {
        self.rows
            .iter()
            .map(|row| {
                let expect = row.expect.clone().context("请先导入验收规则")?;
                let fields = expect.fields();
                Ok(AuditTarget {
                    key: row.key.clone(),
                    expect: Some(expect),
                    fields,
                })
            })
            .collect()
    }

    pub fn save_pair(&self, peer: &Self, path: &Path) -> Result<PathBuf> {
        let differences: Vec<_> = self
            .rows
            .iter()
            .zip(&peer.rows)
            .enumerate()
            .filter(|(_, (current, other))| current.differs_from(other))
            .map(|(index, _)| format!("key-{:03}", index + 1))
            .collect();
        let report = json!({
            "schema": "redis-tui-key-audit-comparison",
            "schema_version": 1,
            "exported_at_unix_ms": now_millis(),
            "rule_differences": differences,
            "current": self.report_json(),
            "peer": peer.report_json(),
        });
        save_local_report(path, |file| write_report_json(file, &report))
    }

    pub fn overall(&self) -> Option<CheckStatus> {
        self.check_counts.keys().next_back().copied()
    }

    fn has_gaps(&self) -> bool {
        self.counts
            .keys()
            .any(|status| !matches!(*status, "read" | "missing"))
    }

    fn exit_code(&self) -> ExitCode {
        if self.overall() == Some(CheckStatus::Failed) {
            ExitCode::from(3)
        } else if self.has_gaps() || self.overall() == Some(CheckStatus::Indeterminate) {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        }
    }

    fn write_report(&self, mut output: impl Write) -> Result<()> {
        write_report_json(&mut output, &self.report_json()).context("无法写入 Key 检查报告")?;
        output.flush().context("无法刷新 Key 检查报告")?;
        Ok(())
    }

    fn report_json(&self) -> Value {
        let mut nodes = BTreeMap::new();
        let rows: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let reading = &row.reading;
                let next = nodes.len() + 1;
                let node = reading
                    .node
                    .as_deref()
                    .map(|label| *nodes.entry(label).or_insert(next));
                let mut value = json!({
                    "key": format!("key-{:03}", index + 1),
                    "status": reading.status,
                    "node": node.map(|alias| format!("node-{alias:03}")),
                    "type": reading.kind,
                    "ttl_seconds": reading.ttl,
                    "estimated_bytes": reading.memory,
                });
                if let Some(verification) = &row.verification {
                    value["verification"] = json!(verification);
                }
                value
            })
            .collect();
        let mut audit = json!({
            "schema": "redis-tui-key-audit",
            "schema_version": 1,
            "exported_at_unix_ms": self.completed_at,
            "has_gaps": self.has_gaps(),
            "connection": {"mode": self.mode, "db": self.db},
            "work_limits": {"concurrency": CONCURRENCY, "read_budget_seconds": BUDGET.as_secs(), "memory_usage_samples": MEMORY_USAGE_SAMPLES},
            "counts": self.counts,
            "keys": rows,
        });
        if let Some(routing) = self.routing {
            audit["routing"] = json!(routing);
        }
        if let Some(confirmed) = self.primary_confirmed {
            audit["primary_verification"] =
                json!({"confirmed": confirmed, "replayed": self.replayed});
        }
        if let Some(status) = self.overall() {
            audit["verification"] = json!({"status": status, "counts": self.check_counts});
        }
        audit
    }
}
