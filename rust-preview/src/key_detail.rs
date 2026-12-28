use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt::{self, Write as _},
    rc::Rc,
};

use anyhow::{Context, Result, ensure};
use redis::Value;
use serde::Serialize;
use tokio::{
    sync::OnceCell,
    time::{Instant, timeout, timeout_at},
};

use crate::redis_scan::{
    LocatedKey, MEMORY_USAGE_SAMPLES, Node, REQUEST_LIMIT, Topology, connect, display_bytes,
    escape_glob,
};
use crate::sentinel::is_primary;
use crate::ssh_transport::RedisConnection;
use crate::text_preview::TextPreview;

pub const PAGE_SIZE: usize = 20;
pub(crate) type StreamFields = Vec<(Vec<u8>, Vec<u8>)>;
const STRING_LIMIT: usize = 64 * 1024;
const CELL_LIMIT: usize = 256;
const CURSOR_ROUNDS: usize = 8;
const CACHED_NODES: usize = 8;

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
    pub ttl: Reading<i64>,
    pub bytes: Reading<u64>,
    connection: RedisConnection,
    asking: bool,
}

pub async fn delete(topology: &Topology, detail: &Detail) -> Result<bool> {
    let key = &detail.key.key;
    let owner = topology.owner(key)?;
    ensure!(
        !detail.asking && owner.label == detail.key.node.label,
        "Key 路由已变化，请重新打开详情再确认删除"
    );
    let mut connection = detail.connection.clone();
    if topology.clustered {
        let expected = topology
            .peers()
            .iter()
            .find(|peer| peer.primary && peer.address() == owner.label)
            .and_then(|peer| peer.id())
            .context("无法确认槽位主节点身份")?;
        let actual: String = timeout(
            REQUEST_LIMIT,
            redis::cmd("CLUSTER")
                .arg("MYID")
                .query_async(&mut connection),
        )
        .await??;
        ensure!(actual == expected, "节点身份已变化，请重新打开 Key");
    } else {
        let role: Value = timeout(
            REQUEST_LIMIT,
            redis::cmd("ROLE").query_async(&mut connection),
        )
        .await??;
        ensure!(is_primary(&role), "当前 Redis 已不是主节点，请重新连接");
    }
    let result = timeout(
        REQUEST_LIMIT,
        redis::cmd("UNLINK")
            .arg(key)
            .query_async::<u64>(&mut connection),
    )
    .await
    .context("删除结果未知，请重新查看 Key")?;
    match result {
        Ok(count) => Ok(count == 1),
        Err(error) if error.is_io_error() || error.is_timeout() => {
            Err(error).context("删除结果未知，请重新查看 Key")
        }
        Err(error) => Err(error).context("Redis 拒绝删除"),
    }
}

#[derive(Clone, Copy)]
pub struct KeyFields {
    pub ttl: bool,
    pub memory: bool,
    pub verify_primary: bool,
}

impl KeyFields {
    pub const ALL: Self = Self {
        ttl: true,
        memory: true,
        verify_primary: false,
    };
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Reading<T> {
    Read(T),
    Missing,
    PermissionDenied,
    Unavailable,
    NotRequested,
}

impl<T: redis::FromRedisValue> Reading<T> {
    fn from_reply(reply: Option<redis::RedisResult<Value>>) -> Self {
        match reply {
            Some(Ok(Value::Nil)) => Self::Missing,
            Some(Ok(value)) => redis::from_redis_value(value).map_or(Self::Unavailable, Self::Read),
            Some(Err(error)) if error.code() == Some("NOPERM") => Self::PermissionDenied,
            _ => Self::Unavailable,
        }
    }
}

impl<T: Copy> Reading<T> {
    pub fn value(self) -> Option<T> {
        match self {
            Self::Read(value) => Some(value),
            _ => None,
        }
    }

    pub fn is_complete(self) -> bool {
        matches!(self, Self::Read(_) | Self::NotRequested)
    }
}

#[derive(Debug)]
pub struct MissingKey;

impl fmt::Display for MissingKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Key 不存在或已经过期")
    }
}

impl std::error::Error for MissingKey {}

#[derive(Debug)]
pub struct PrimaryUnconfirmed;

impl fmt::Display for PrimaryUnconfirmed {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("无法确认 Redis 读取来自主节点")
    }
}

impl std::error::Error for PrimaryUnconfirmed {}

pub enum Content {
    Text {
        preview: TextPreview,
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

type ConnectionSlot = Rc<OnceCell<RedisConnection>>;

#[derive(Default)]
pub struct MetadataConnections {
    nodes: RefCell<VecDeque<(Node, ConnectionSlot)>>,
}

impl MetadataConnections {
    fn slot(&self, node: &Node) -> ConnectionSlot {
        let mut nodes = self.nodes.borrow_mut();
        let index = nodes
            .iter()
            .position(|(configured, _)| configured.same_connection_config(node));
        let slot = index
            .and_then(|index| nodes.remove(index))
            .map_or_else(|| Rc::new(OnceCell::new()), |(_, slot)| slot);
        nodes.push_front((node.clone(), slot.clone()));
        nodes.truncate(CACHED_NODES);
        slot
    }

    fn discard(&self, rejected: &ConnectionSlot) {
        self.nodes
            .borrow_mut()
            .retain(|(_, slot)| !Rc::ptr_eq(slot, rejected));
    }

    async fn read(
        &self,
        key: &LocatedKey,
        fields: KeyFields,
    ) -> Result<(RedisConnection, Metadata)> {
        let deadline = Instant::now() + REQUEST_LIMIT;
        let mut recovered = false;
        loop {
            let slot = self.slot(&key.node);
            let result: Result<_> = timeout_at(deadline, async {
                let mut connection = slot.get_or_try_init(|| connect(&key.node)).await?.clone();
                let metadata =
                    Detail::read_metadata(&key.key, false, fields, &mut connection).await?;
                Ok((connection, metadata))
            })
            .await
            .context("读取 Key 详情超时")
            .and_then(|result| result);
            if let Err(error) = &result
                && slot.get().is_some()
            {
                let disconnected = error
                    .downcast_ref::<redis::RedisError>()
                    .is_some_and(redis::RedisError::is_io_error);
                if disconnected || error.is::<tokio::time::error::Elapsed>() {
                    self.discard(&slot);
                }
                // Sentinel must resolve the service again before retrying a lost connection.
                if disconnected && !fields.verify_primary && !recovered && Instant::now() < deadline
                {
                    recovered = true;
                    continue;
                }
            }
            return result;
        }
    }
}

struct Metadata {
    type_name: String,
    kind: Option<KeyType>,
    ttl: Reading<i64>,
    bytes: Reading<u64>,
}

impl Detail {
    pub async fn open(
        key: LocatedKey,
        asking: bool,
        fields: KeyFields,
        connections: Option<&MetadataConnections>,
    ) -> Result<Self> {
        // ASKING is connection-local state. Keep redirected reads off the shared connections.
        let (connection, metadata) = if let Some(connections) = connections.filter(|_| !asking) {
            connections.read(&key, fields).await?
        } else {
            timeout(REQUEST_LIMIT, async {
                let mut connection = connect(&key.node).await?;
                let metadata =
                    Self::read_metadata(&key.key, asking, fields, &mut connection).await?;
                Ok::<_, anyhow::Error>((connection, metadata))
            })
            .await
            .context("读取 Key 详情超时")??
        };
        Ok(Self {
            key,
            type_name: metadata.type_name,
            kind: metadata.kind,
            ttl: metadata.ttl,
            bytes: metadata.bytes,
            connection,
            asking,
        })
    }

    async fn read_metadata(
        key: &[u8],
        asking: bool,
        fields: KeyFields,
        connection: &mut RedisConnection,
    ) -> Result<Metadata> {
        let mut pipeline = redis::pipe();
        pipeline.ignore_errors();
        let mut kind = redis::cmd("TYPE");
        kind.arg(key);
        let mut ttl = redis::cmd("TTL");
        ttl.arg(key);
        let mut memory = redis::cmd("MEMORY");
        memory
            .arg("USAGE")
            .arg(key)
            .arg("SAMPLES")
            .arg(MEMORY_USAGE_SAMPLES);
        for command in [
            Some(kind),
            fields.ttl.then_some(ttl),
            fields.memory.then_some(memory),
        ]
        .into_iter()
        .flatten()
        {
            if asking {
                pipeline.cmd("ASKING");
            }
            pipeline.add_command(command);
        }
        if fields.verify_primary {
            pipeline.cmd("ROLE");
        }
        let mut replies: Vec<redis::RedisResult<Value>> = pipeline.query_async(connection).await?;
        if fields.verify_primary {
            let role = replies
                .pop()
                .ok_or(PrimaryUnconfirmed)?
                .context(PrimaryUnconfirmed)?;
            if !is_primary(&role) {
                return Err(PrimaryUnconfirmed.into());
            }
        }
        let replies = if asking {
            let mut result = Vec::new();
            let mut replies = replies.into_iter();
            while let Some(asking) = replies.next() {
                let response = replies
                    .next()
                    .context("Redis 未返回迁移中的 Key 查询结果")?;
                result.push(asking.and(response));
            }
            result
        } else {
            replies
        };
        let mut replies = replies.into_iter();
        let type_name: String =
            redis::from_redis_value(replies.next().context("Redis 未返回 Key 类型")??)?;
        if type_name == "none" {
            return Err(MissingKey.into());
        }
        let kind = KeyType::ALL
            .into_iter()
            .find(|kind| kind.name() == type_name);
        let ttl = if fields.ttl {
            Reading::from_reply(replies.next())
        } else {
            Reading::NotRequested
        };
        let bytes = if fields.memory {
            Reading::from_reply(replies.next())
        } else {
            Reading::NotRequested
        };
        Ok(Metadata {
            type_name,
            kind,
            ttl,
            bytes,
        })
    }

    pub async fn page(&self, start: &Position, hash_filter: &str) -> Result<Page> {
        timeout(REQUEST_LIMIT, self.page_inner(start, hash_filter))
            .await
            .context("读取详情页超时")?
    }

    async fn query<T: redis::FromRedisValue>(
        &self,
        connection: &mut RedisConnection,
        command: &redis::Cmd,
    ) -> Result<T> {
        if !self.asking {
            return Ok(command.query_async(connection).await?);
        }
        // ASKING applies to just the following command on this connection.
        let (_, value): ((), T) = redis::pipe()
            .cmd("ASKING")
            .add_command(command.clone())
            .query_async(connection)
            .await?;
        Ok(value)
    }

    pub(crate) async fn stream_command<T: redis::FromRedisValue>(
        &self,
        command: &redis::Cmd,
    ) -> Result<T> {
        ensure!(self.kind == Some(KeyType::Stream), "请先打开 Stream Key");
        let result = timeout(
            REQUEST_LIMIT,
            self.query(&mut self.connection.clone(), command),
        )
        .await
        .context("读取 Stream 状态超时")?;
        if result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<redis::RedisError>())
            .is_some_and(|error| error.code() == Some("NOPERM"))
        {
            anyhow::bail!("当前 ACL 用户没有读取权限");
        }
        result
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
                let value: Vec<u8> = self
                    .query(
                        &mut connection,
                        redis::cmd("GETRANGE")
                            .arg(&self.key.key)
                            .arg(0)
                            .arg(STRING_LIMIT),
                    )
                    .await?;
                let truncated = value.len() > STRING_LIMIT;
                let value = &value[..value.len().min(STRING_LIMIT)];
                let (text, json) = string_preview(value, truncated);
                Ok(Page {
                    content: Content::Text {
                        preview: TextPreview::new(text),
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
        connection: &mut RedisConnection,
        start: &Position,
        kind: KeyType,
    ) -> Result<Page> {
        let start = match start {
            Position::Index(index) => *index,
            _ => 0,
        };
        let stop = start + PAGE_SIZE;
        let rows = if kind == KeyType::List {
            let items: Vec<Vec<u8>> = self
                .query(
                    connection,
                    redis::cmd("LRANGE").arg(&self.key.key).arg(start).arg(stop),
                )
                .await?;
            items
                .into_iter()
                .enumerate()
                .map(|(index, bytes)| ((start + index).to_string(), cell(&bytes)))
                .collect::<Vec<_>>()
        } else {
            let items: Vec<(Vec<u8>, f64)> = self
                .query(
                    connection,
                    redis::cmd("ZRANGE")
                        .arg(&self.key.key)
                        .arg(start)
                        .arg(stop)
                        .arg("WITHSCORES"),
                )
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
        connection: &mut RedisConnection,
        start: &Position,
    ) -> Result<Page> {
        let start = match start {
            Position::Stream(id) => id.as_str(),
            _ => "-",
        };
        let entries: Vec<(String, StreamFields)> = self
            .query(
                connection,
                redis::cmd("XRANGE")
                    .arg(&self.key.key)
                    .arg(start)
                    .arg("+")
                    .arg("COUNT")
                    .arg(PAGE_SIZE + 1),
            )
            .await?;
        let next = entries
            .get(PAGE_SIZE)
            .map(|(id, _)| Position::Stream(id.clone()));
        let rows = entries
            .into_iter()
            .take(PAGE_SIZE)
            .map(|(id, fields)| (id, stream_fields(fields)))
            .collect();
        Ok(Page {
            content: Content::Rows(rows),
            next,
        })
    }

    async fn scan_page(
        &self,
        connection: &mut RedisConnection,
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
            let (next, items): (u64, Vec<Vec<u8>>) = self.query(connection, &command).await?;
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

pub(crate) fn stream_fields(fields: StreamFields) -> String {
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
    text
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
