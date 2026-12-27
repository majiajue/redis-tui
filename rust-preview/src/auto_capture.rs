use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    diagnostics::HealthRow,
    health_history::SLOW_PROBE_MS,
    incident::{self, save_local_report, write_report_json},
    redis_scan::ScanStatus,
};

const COOLDOWN: Duration = Duration::from_secs(300);
const RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    SlowProbe,
    Evictions,
    Replication,
    Persistence,
    ReadFailure,
}

impl Trigger {
    pub fn label(self) -> &'static str {
        match self {
            Self::SlowProbe => "探测慢",
            Self::Evictions => "发生驱逐",
            Self::Replication => "复制断开",
            Self::Persistence => "落盘失败",
            Self::ReadFailure => "读取失败",
        }
    }
}

type Events = BTreeSet<(Trigger, String)>;
type Counts = BTreeMap<Trigger, usize>;

#[derive(Default)]
struct Gate {
    previous: Events,
    until: BTreeMap<Trigger, Instant>,
}

impl Gate {
    fn observe(&mut self, current: Events, now: Instant) -> Counts {
        let mut ready = Counts::new();
        for (reason, _) in self.previous.intersection(&current) {
            if self.until.get(reason).is_none_or(|until| now >= *until) {
                *ready.entry(*reason).or_default() += 1;
            }
        }
        self.previous = current;
        ready
    }

    fn cooldown(&mut self, reasons: Counts, until: Instant) {
        for reason in reasons.into_keys() {
            self.until.insert(reason, until);
        }
    }
}

#[derive(Deserialize, Serialize)]
pub struct Record {
    pub sequence: u64,
    pub triggers: Counts,
}

struct Pending {
    file: JoinHandle<Result<PathBuf>>,
    reasons: Counts,
}

pub struct Capture {
    directory: PathBuf,
    gate: Gate,
    pending: Option<Pending>,
    pub saved: usize,
}

impl Capture {
    pub fn new(directory: &Path) -> Result<Self> {
        let directory =
            fs::canonicalize(incident::local_path(directory)?).context("无法访问留证目录")?;
        ensure!(directory.is_dir(), "留证路径必须是目录");
        Ok(Self {
            directory,
            gate: Gate::default(),
            pending: None,
            saved: 0,
        })
    }

    pub fn reset_streak(&mut self) {
        self.gate.previous.clear();
    }

    pub fn observe(&mut self, rows: &[HealthRow], sequence: u64) -> Option<Record> {
        let mut current = Events::new();
        let resets: HashSet<_> = rows
            .iter()
            .filter(|row| row.process_changed)
            .map(|row| row.node.label.as_str())
            .collect();
        self.gate
            .previous
            .retain(|(_, node)| !resets.contains(node.as_str()));
        for row in rows {
            let mut add = |reason| {
                current.insert((reason, row.node.label.clone()));
            };
            match &row.reading {
                Ok(reading) => {
                    if incident::millis(reading.latency) >= SLOW_PROBE_MS {
                        add(Trigger::SlowProbe);
                    }
                    if row.interval.evictions.is_some_and(|count| count > 0) {
                        add(Trigger::Evictions);
                    }
                    if reading.metrics.replica_link_up == Some(false) {
                        add(Trigger::Replication);
                    }
                    if reading.metrics.persistence.write_failed() {
                        add(Trigger::Persistence);
                    }
                }
                Err(ScanStatus::Denied | ScanStatus::Cancelled) => {}
                Err(_) => {
                    add(Trigger::ReadFailure);
                }
            }
        }
        let triggers = self.gate.observe(current, Instant::now());
        (self.pending.is_none() && !triggers.is_empty()).then_some(Record { sequence, triggers })
    }

    pub fn save(&mut self, mut report: Value, record: Record) {
        let filename = format!(
            "redis-tui-auto-{}-{}-{}.json",
            incident::now_millis(),
            std::process::id(),
            record.sequence
        );
        let path = self.directory.join(filename);
        report["automatic_capture"] = serde_json::json!(&record);
        self.pending = Some(Pending {
            reasons: record.triggers,
            file: tokio::task::spawn_blocking(move || {
                save_local_report(&path, |file| write_report_json(file, &report))
            }),
        });
    }

    pub fn writing(&self) -> bool {
        self.pending.is_some()
    }

    pub async fn finish(&mut self) -> Option<Result<PathBuf>> {
        self.pending
            .as_ref()
            .filter(|pending| pending.file.is_finished())?;
        let pending = self.pending.take()?;
        let result = pending
            .file
            .await
            .context("自动留证任务中断")
            .and_then(|result| result);
        let delay = if result.is_ok() {
            self.saved += 1;
            COOLDOWN
        } else {
            RETRY_DELAY
        };
        self.gate.cooldown(pending.reasons, Instant::now() + delay);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_consecutive_matches_on_the_same_node_and_cools_down_by_reason() {
        let now = Instant::now();
        let replication = |node: &str| Events::from([(Trigger::Replication, node.into())]);
        let mut gate = Gate::default();
        assert!(gate.observe(replication("node-a"), now).is_empty());
        assert!(gate.observe(replication("node-b"), now).is_empty());
        assert!(gate.observe(Events::new(), now).is_empty());
        assert!(gate.observe(replication("node-b"), now).is_empty());
        let fired = gate.observe(replication("node-b"), now);
        assert_eq!(fired, Counts::from([(Trigger::Replication, 1)]));
        gate.cooldown(fired, now + COOLDOWN);

        let two = Events::from([
            (Trigger::Replication, "node-b".into()),
            (Trigger::Persistence, "node-b".into()),
        ]);
        assert!(gate.observe(two.clone(), now).is_empty());
        assert_eq!(
            gate.observe(two.clone(), now),
            Counts::from([(Trigger::Persistence, 1)])
        );
        assert_eq!(
            gate.observe(two, now + COOLDOWN),
            Counts::from([(Trigger::Replication, 1), (Trigger::Persistence, 1)])
        );
    }
}
