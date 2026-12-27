use std::collections::HashMap;

use anyhow::{Context, Result};
use redis::{Value, from_redis_value_ref};

use crate::key_detail::{Detail, PAGE_SIZE, StreamFields, stream_fields};
use crate::text_preview::TextPreview;

pub const GROUP_LIMIT: u64 = 128;

pub struct Group {
    pub name: Vec<u8>,
    pub consumers: u64,
    pub pending: u64,
    pub lag: Option<u64>,
}

pub enum Groups {
    Rows(Vec<Group>),
    OverLimit(u64),
}

impl Groups {
    pub fn rows(&self) -> &[Group] {
        match self {
            Self::Rows(rows) => rows,
            Self::OverLimit(_) => &[],
        }
    }
}

pub struct PendingEntry {
    pub id: String,
    pub consumer: Vec<u8>,
    pub idle_ms: u64,
    pub deliveries: u64,
}

pub struct PendingPage {
    pub entries: Vec<PendingEntry>,
    pub next: Option<String>,
}

pub struct Preview {
    pub id: String,
    pub content: Option<TextPreview>,
}

pub async fn groups(detail: &Detail) -> Result<Groups> {
    // XINFO GROUPS has no limit. Check the group count without the FULL
    // option before explicitly reading the group metadata.
    let meta: HashMap<String, Value> = detail
        .stream_command(redis::cmd("XINFO").arg("STREAM").arg(&detail.key.key))
        .await
        .context("XINFO STREAM 读取失败")?;
    let count = required::<u64>(&meta, "groups")?;
    if count > GROUP_LIMIT {
        return Ok(Groups::OverLimit(count));
    }
    let rows: Vec<HashMap<String, Value>> = detail
        .stream_command(redis::cmd("XINFO").arg("GROUPS").arg(&detail.key.key))
        .await
        .context("XINFO GROUPS 读取失败")?;
    if rows.len() as u64 > GROUP_LIMIT {
        return Ok(Groups::OverLimit(rows.len() as u64));
    }
    let mut groups = rows
        .into_iter()
        .map(|row| {
            Ok(Group {
                name: required(&row, "name")?,
                consumers: required(&row, "consumers")?,
                pending: required(&row, "pending")?,
                lag: row
                    .get("lag")
                    .and_then(|value| from_redis_value_ref(value).ok()),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    groups.sort_by(|a, b| {
        b.lag
            .cmp(&a.lag)
            .then_with(|| b.pending.cmp(&a.pending))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Groups::Rows(groups))
}

fn required<T: redis::FromRedisValue>(row: &HashMap<String, Value>, field: &str) -> Result<T> {
    let value = row
        .get(field)
        .with_context(|| format!("Redis 未返回 {field}"))?;
    from_redis_value_ref(value).with_context(|| format!("Redis 返回的 {field} 格式无效"))
}

pub async fn pending(detail: &Detail, group: &[u8], start: Option<&str>) -> Result<PendingPage> {
    let rows: Vec<(String, Vec<u8>, u64, u64)> = detail
        .stream_command(
            redis::cmd("XPENDING")
                .arg(&detail.key.key)
                .arg(group)
                .arg(start.unwrap_or("-"))
                .arg("+")
                .arg(PAGE_SIZE + 1),
        )
        .await
        .context("XPENDING 读取失败")?;
    let next = rows.get(PAGE_SIZE).map(|row| row.0.clone());
    let entries = rows
        .into_iter()
        .take(PAGE_SIZE)
        .map(|(id, consumer, idle_ms, deliveries)| PendingEntry {
            id,
            consumer,
            idle_ms,
            deliveries,
        })
        .collect();
    Ok(PendingPage { entries, next })
}

pub async fn preview(detail: &Detail, id: String) -> Result<Preview> {
    let rows: Vec<(String, StreamFields)> = detail
        .stream_command(
            redis::cmd("XRANGE")
                .arg(&detail.key.key)
                .arg(&id)
                .arg(&id)
                .arg("COUNT")
                .arg(1),
        )
        .await
        .context("XRANGE 消息读取失败")?;
    let content = rows
        .into_iter()
        .next()
        .map(|(_, fields)| TextPreview::new(stream_fields(fields)));
    Ok(Preview { id, content })
}
