use std::{collections::HashMap, time::Duration};

use anyhow::{Result, anyhow, ensure};
use serde::Serialize;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::redis_scan::{Node, connect, request};

const EVENT_LIMIT: usize = 64;
const HISTORY_LIMIT: usize = 160;
const BUDGET: Duration = Duration::from_secs(6);
const THRESHOLD: &str = "latency-monitor-threshold";
const REDIS_EVENTS: &[&str] = &[
    "active-defrag-cycle",
    "aof-fstat",
    "aof-fsync-always",
    "aof-rename",
    "aof-rewrite-diff-write",
    "aof-stat",
    "aof-write",
    "aof-write-active-child",
    "aof-write-alone",
    "aof-write-pending-fsync",
    "command",
    "eviction-cycle",
    "eviction-del",
    "expire-cycle",
    "fast-command",
    "fork",
    "rdb-unlink-temp-file",
];

pub struct Event {
    pub name: Vec<u8>,
    pub latest: Point,
    pub peak_ms: u64,
}

#[derive(Serialize)]
pub struct Point {
    pub unix_seconds: u64,
    pub latency_ms: u64,
}

pub struct Latest {
    pub node: Node,
    pub events: Vec<Event>,
    pub total_events: usize,
    pub threshold_ms: Option<u64>,
    pub checked_at: Instant,
}

impl Latest {
    pub fn report_name(&self, name: &[u8]) -> String {
        if let Some(event) = REDIS_EVENTS.iter().find(|event| event.as_bytes() == name) {
            return (*event).to_owned();
        }
        self.events
            .iter()
            .position(|event| event.name == name)
            .map_or_else(|| "other".into(), |index| format!("event-{:03}", index + 1))
    }
}

pub struct History {
    pub name: Vec<u8>,
    pub points: Vec<Point>,
    pub checked_at: Instant,
}

pub async fn latest(node: Node, cancel: CancellationToken) -> Result<Latest> {
    let deadline = Instant::now() + BUDGET;
    let rows: Vec<(Vec<u8>, u64, u64, u64)> = request(deadline, &cancel, async {
        let mut connection = connect(&node).await?;
        redis::cmd("LATENCY")
            .arg("LATEST")
            .query_async(&mut connection)
            .await
    })
    .await
    .map_err(|status| anyhow!("LATENCY LATEST 读取失败（{}）", status.label()))?;
    let total_events = rows.len();
    let mut events = Vec::with_capacity(total_events);
    for (name, unix_seconds, latency_ms, peak_ms) in rows {
        ensure!(
            (1..=128).contains(&name.len()) && latency_ms <= peak_ms,
            "Redis 返回了无效的延迟事件"
        );
        events.push(Event {
            name,
            latest: Point {
                unix_seconds,
                latency_ms,
            },
            peak_ms,
        });
    }
    events.sort_unstable_by(|a, b| {
        b.latest
            .unix_seconds
            .cmp(&a.latest.unix_seconds)
            .then_with(|| b.latest.latency_ms.cmp(&a.latest.latency_ms))
            .then_with(|| a.name.cmp(&b.name))
    });
    events.truncate(EVENT_LIMIT);

    let threshold_ms = if events.is_empty() {
        request(deadline, &cancel, async {
            let mut connection = connect(&node).await?;
            redis::cmd("CONFIG")
                .arg("GET")
                .arg(THRESHOLD)
                .query_async::<HashMap<String, u64>>(&mut connection)
                .await
        })
        .await
        .ok()
        .and_then(|settings| settings.get(THRESHOLD).copied())
    } else {
        None
    };
    Ok(Latest {
        node,
        events,
        total_events,
        threshold_ms,
        checked_at: Instant::now(),
    })
}

pub async fn history(node: &Node, name: Vec<u8>, cancel: CancellationToken) -> Result<History> {
    let rows: Vec<(u64, u64)> = request(Instant::now() + BUDGET, &cancel, async {
        let mut connection = connect(node).await?;
        redis::cmd("LATENCY")
            .arg("HISTORY")
            .arg(name.as_slice())
            .query_async(&mut connection)
            .await
    })
    .await
    .map_err(|status| anyhow!("LATENCY HISTORY 读取失败（{}）", status.label()))?;
    ensure!(
        rows.len() <= HISTORY_LIMIT,
        "Redis 返回的延迟历史超过 160 条"
    );
    let mut points: Vec<_> = rows
        .into_iter()
        .map(|(unix_seconds, latency_ms)| Point {
            unix_seconds,
            latency_ms,
        })
        .collect();
    points.sort_unstable_by_key(|point| std::cmp::Reverse(point.unix_seconds));
    Ok(History {
        name,
        points,
        checked_at: Instant::now(),
    })
}
