use std::fmt::Write as _;

use anyhow::{Context, Result, ensure};
use redis::{Value, aio::MultiplexedConnection, from_redis_value_ref};
use tokio::time::timeout;

use crate::redis_scan::{LocatedKey, REQUEST_LIMIT, connect, display_bytes, escape_glob};

pub const PAGE_SIZE: usize = 20;
const STRING_LIMIT: usize = 64 * 1024;
const CELL_LIMIT: usize = 256;
const CURSOR_ROUNDS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    String,
    Hash,
    Set,
    List,
    ZSet,
    Stream,
}

impl KeyType {
    pub const ALL: [Self; 6] = [
        Self::String,
        Self::Hash,
        Self::Set,
        Self::List,
        Self::ZSet,
        Self::Stream,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Hash => "hash",
            Self::Set => "set",
            Self::List => "list",
            Self::ZSet => "zset",
            Self::Stream => "stream",
        }
    }
}

#[derive(Clone, Default)]
pub enum Position {
    #[default]
    First,
    Index(usize),
    Scan {
        cursor: u64,
        skip: usize,
    },
    Stream(String),
}

pub struct Detail {
    pub key: LocatedKey,
    pub type_name: String,
    pub kind: Option<KeyType>,
    pub ttl: Option<i64>,
    pub bytes: Option<u64>,
    connection: MultiplexedConnection,
}

pub enum Content {
    Text {
        text: String,
        json: bool,
        truncated: bool,
    },
    Rows(Vec<(String, String)>),
    Metadata,
}

pub struct Page {
    pub content: Content,
    pub next: Option<Position>,
}

impl Detail {
    pub async fn open(key: LocatedKey) -> Result<Self> {
        timeout(REQUEST_LIMIT, Self::open_inner(key))
            .await
            .context("读取 Key 详情超时")?
    }

    async fn open_inner(key: LocatedKey) -> Result<Self> {
        let mut connection = connect(&key.node).await?;
        let replies: Vec<redis::RedisResult<Value>> = redis::pipe()
            .ignore_errors()
            .cmd("TYPE")
            .arg(&key.key)
            .cmd("TTL")
            .arg(&key.key)
            .cmd("MEMORY")
            .arg("USAGE")
            .arg(&key.key)
            .arg("SAMPLES")
            .arg(5)
            .query_async(&mut connection)
            .await?;
        let mut replies = replies.into_iter();
        let type_name: String =
            redis::from_redis_value(replies.next().context("Redis 未返回 Key 类型")??)?;
        ensure!(type_name != "none", "Key 不存在或已经过期");
        let kind = KeyType::ALL
            .into_iter()
            .find(|kind| kind.name() == type_name);
        let ttl = replies
            .next()
            .and_then(Result::ok)
            .and_then(|value| from_redis_value_ref(&value).ok());
        let bytes = replies
            .next()
            .and_then(Result::ok)
            .and_then(|value| from_redis_value_ref(&value).ok());
        Ok(Self {
            key,
            type_name,
            kind,
            ttl,
            bytes,
            connection,
        })
    }

    pub async fn page(&self, start: &Position, hash_filter: &str) -> Result<Page> {
        timeout(REQUEST_LIMIT, self.page_inner(start, hash_filter))
            .await
            .context("读取详情页超时")?
    }

    async fn page_inner(&self, start: &Position, filter: &str) -> Result<Page> {
        let mut connection = self.connection.clone();
        let Some(kind) = self.kind else {
            return Ok(Page {
                content: Content::Metadata,
                next: None,
            });
        };
        match kind {
            KeyType::String => {
                let value: Vec<u8> = redis::cmd("GETRANGE")
                    .arg(&self.key.key)
                    .arg(0)
                    .arg(STRING_LIMIT)
                    .query_async(&mut connection)
                    .await?;
                let truncated = value.len() > STRING_LIMIT;
                let value = &value[..value.len().min(STRING_LIMIT)];
                let (text, json) = string_preview(value, truncated);
                Ok(Page {
                    content: Content::Text {
                        text,
                        json,
                        truncated,
                    },
                    next: None,
                })
            }
            KeyType::Hash | KeyType::Set => {
                self.scan_page(&mut connection, start, kind, filter).await
            }
            KeyType::List | KeyType::ZSet => self.index_page(&mut connection, start, kind).await,
            KeyType::Stream => self.stream_page(&mut connection, start).await,
        }
    }

    async fn index_page(
        &self,
        connection: &mut MultiplexedConnection,
        start: &Position,
        kind: KeyType,
    ) -> Result<Page> {
        let start = match start {
            Position::Index(index) => *index,
            _ => 0,
        };
        let stop = start + PAGE_SIZE;
        let rows = if kind == KeyType::List {
            let items: Vec<Vec<u8>> = redis::cmd("LRANGE")
                .arg(&self.key.key)
                .arg(start)
                .arg(stop)
                .query_async(connection)
                .await?;
            items
                .into_iter()
                .enumerate()
                .map(|(index, bytes)| ((start + index).to_string(), cell(&bytes)))
                .collect::<Vec<_>>()
        } else {
            let items: Vec<(Vec<u8>, f64)> = redis::cmd("ZRANGE")
                .arg(&self.key.key)
                .arg(start)
                .arg(stop)
                .arg("WITHSCORES")
                .query_async(connection)
                .await?;
            items
                .into_iter()
                .map(|(member, score)| (cell(&member), score.to_string()))
                .collect()
        };
        let next = (rows.len() > PAGE_SIZE).then_some(Position::Index(stop));
        Ok(Page {
            content: Content::Rows(rows.into_iter().take(PAGE_SIZE).collect()),
            next,
        })
    }

    async fn stream_page(
        &self,
        connection: &mut MultiplexedConnection,
        start: &Position,
    ) -> Result<Page> {
        type StreamFields = Vec<(Vec<u8>, Vec<u8>)>;
        let start = match start {
            Position::Stream(id) => id.as_str(),
            _ => "-",
        };
        let entries: Vec<(String, StreamFields)> = redis::cmd("XRANGE")
            .arg(&self.key.key)
            .arg(start)
            .arg("+")
            .arg("COUNT")
            .arg(PAGE_SIZE + 1)
            .query_async(connection)
            .await?;
        let next = entries
            .get(PAGE_SIZE)
            .map(|(id, _)| Position::Stream(id.clone()));
        let rows = entries
            .into_iter()
            .take(PAGE_SIZE)
            .map(|(id, fields)| {
                let remaining = fields.len().saturating_sub(8);
                let mut text = fields
                    .into_iter()
                    .take(8)
                    .map(|(field, value)| format!("{} = {}", cell(&field), cell(&value)))
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                if remaining > 0 {
                    let _ = write!(text, "  … +{remaining} 字段");
                }
                (id, text)
            })
            .collect();
        Ok(Page {
            content: Content::Rows(rows),
            next,
        })
    }

    async fn scan_page(
        &self,
        connection: &mut MultiplexedConnection,
        start: &Position,
        kind: KeyType,
        filter: &str,
    ) -> Result<Page> {
        let (mut cursor, mut skip) = match start {
            Position::Scan { cursor, skip } => (*cursor, *skip),
            _ => (0, 0),
        };
        let hash = kind == KeyType::Hash;
        let stride = if hash { 2 } else { 1 };
        let pattern = if hash && !filter.is_empty() {
            Some(format!("*{}*", escape_glob(filter)))
        } else {
            None
        };
        let mut rows = Vec::new();
        for _ in 0..CURSOR_ROUNDS {
            let mut command = redis::cmd(if hash { "HSCAN" } else { "SSCAN" });
            command
                .arg(&self.key.key)
                .arg(cursor)
                .arg("COUNT")
                .arg(PAGE_SIZE);
            if let Some(pattern) = &pattern {
                command.arg("MATCH").arg(pattern);
            }
            let (next, items): (u64, Vec<Vec<u8>>) = command.query_async(connection).await?;
            ensure!(items.len().is_multiple_of(stride), "集合返回的数据格式无效");
            let available = items.len() / stride;
            let remaining = PAGE_SIZE - rows.len();
            rows.extend(
                items
                    .chunks_exact(stride)
                    .skip(skip)
                    .take(remaining)
                    .map(|item| {
                        if hash {
                            (cell(&item[0]), cell(&item[1]))
                        } else {
                            (cell(&item[0]), String::new())
                        }
                    }),
            );
            if available > skip + remaining {
                return Ok(Page {
                    content: Content::Rows(rows),
                    next: Some(Position::Scan {
                        cursor,
                        skip: skip + remaining,
                    }),
                });
            }
            if next == 0 {
                return Ok(Page {
                    content: Content::Rows(rows),
                    next: None,
                });
            }
            cursor = next;
            skip = 0;
            if rows.len() == PAGE_SIZE {
                break;
            }
        }
        Ok(Page {
            content: Content::Rows(rows),
            next: Some(Position::Scan { cursor, skip: 0 }),
        })
    }
}

fn cell(bytes: &[u8]) -> String {
    if bytes.len() <= CELL_LIMIT {
        return display_bytes(bytes);
    }
    let cut = std::str::from_utf8(bytes)
        .ok()
        .map_or(CELL_LIMIT, |text| text.floor_char_boundary(CELL_LIMIT));
    format!("{}…", display_bytes(&bytes[..cut]))
}

fn string_preview(value: &[u8], truncated: bool) -> (String, bool) {
    if !truncated
        && let Ok(json @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) =
            serde_json::from_slice(value)
        && let Ok(pretty) = serde_json::to_string_pretty(&json)
    {
        let mut text = String::new();
        for character in pretty.chars() {
            if character != '\n' && character.is_control() {
                let _ = write!(text, "\\u{:04x}", u32::from(character));
            } else {
                text.push(character);
            }
        }
        return (text, true);
    }
    let text = value
        .split(|byte| *byte == b'\n')
        .map(display_bytes)
        .collect::<Vec<_>>()
        .join("\n");
    (text, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_preview_keeps_large_numbers() {
        let (pretty, json) = string_preview(br#"{"z":18446744073709551616,"a":[1]}"#, false);
        assert!(json);
        assert!(pretty.contains("18446744073709551616"));
        assert!(pretty.find("\"z\"").unwrap() < pretty.find("\"a\"").unwrap());
        assert!(!string_preview(b"{\"a\":[1]}", true).1);
    }
}
