use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::redis_scan::{Node, ScanStatus, connect, request};

const MAX_CLIENTS: usize = 5_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const BUDGET: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Name,
    Source,
    Blocked,
    Buffers,
}

impl Pane {
    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Source,
            Self::Source => Self::Blocked,
            Self::Blocked => Self::Buffers,
            Self::Buffers => Self::Name,
        }
    }
}

pub struct Client {
    pub id: u64,
    pub name: String,
    pub source: String,
    pub blocked: bool,
    pub buffer: u64,
    pub idle: u64,
}

pub struct Snapshot {
    pub node: Node,
    process: Option<String>,
    pub checked_at: Instant,
    pub clients: BTreeMap<u64, Client>,
}

#[derive(Default)]
pub struct Totals {
    pub connections: usize,
    pub blocked: usize,
    pub buffer: u128,
}

impl Totals {
    fn add(&mut self, client: &Client) {
        self.connections += 1;
        self.blocked += usize::from(client.blocked);
        self.buffer += u128::from(client.buffer);
    }
}

pub struct Group<'a> {
    pub label: &'a str,
    pub current: Totals,
    pub previous: Totals,
}

impl Group<'_> {
    pub fn connection_delta(&self) -> i128 {
        self.current.connections as i128 - self.previous.connections as i128
    }
}

pub struct View {
    pub current: Snapshot,
    pub previous: Option<Snapshot>,
    pub pane: Pane,
    pub by_change: bool,
    pub reset: bool,
}

impl View {
    pub fn new(current: Snapshot, old: Option<Self>) -> Self {
        let old = old.filter(|old| old.current.node.label == current.node.label);
        let pane = old.as_ref().map_or(Pane::Name, |old| old.pane);
        let same = old
            .as_ref()
            .is_some_and(|old| current.process.is_some() && current.process == old.current.process);
        let by_change = same && old.as_ref().is_some_and(|old| old.by_change);
        let reset = old.is_some() && !same;
        Self {
            current,
            previous: old.filter(|_| same).map(|old| old.current),
            pane,
            by_change,
            reset,
        }
    }

    pub fn totals(snapshot: &Snapshot) -> Totals {
        let mut totals = Totals::default();
        for client in snapshot.clients.values() {
            totals.add(client);
        }
        totals
    }

    pub fn groups(&self) -> Vec<Group<'_>> {
        let mut groups = BTreeMap::new();
        for (snapshot, previous) in [(&self.current, false)]
            .into_iter()
            .chain(self.previous.as_ref().map(|previous| (previous, true)))
        {
            for client in snapshot.clients.values() {
                let label = match self.pane {
                    Pane::Name => client.name.as_str(),
                    _ => client.source.as_str(),
                };
                let group = groups.entry(label).or_insert_with(|| Group {
                    label,
                    current: Totals::default(),
                    previous: Totals::default(),
                });
                if previous {
                    group.previous.add(client)
                } else {
                    group.current.add(client)
                }
            }
        }
        let mut rows: Vec<_> = groups.into_values().collect();
        rows.sort_unstable_by(|a, b| {
            let order = if self.by_change {
                b.connection_delta().abs().cmp(&a.connection_delta().abs())
            } else {
                b.current.connections.cmp(&a.current.connections)
            };
            order.then_with(|| a.label.cmp(b.label))
        });
        rows
    }

    pub fn clients(&self) -> Vec<&Client> {
        let mut rows: Vec<_> = self
            .current
            .clients
            .values()
            .filter(|client| match self.pane {
                Pane::Blocked => client.blocked,
                _ => client.buffer > 0,
            })
            .collect();
        rows.sort_unstable_by(|a, b| {
            let order = if self.pane == Pane::Blocked {
                b.idle.cmp(&a.idle)
            } else {
                b.buffer.cmp(&a.buffer)
            };
            order.then_with(|| a.id.cmp(&b.id))
        });
        rows
    }
}

pub async fn read(node: Node, cancel: CancellationToken) -> Result<Snapshot> {
    let deadline = Instant::now() + BUDGET;
    let mut socket = request(deadline, &cancel, connect(&node))
        .await
        .map_err(|s| failure("连接", s))?;
    let info: String = request(
        deadline,
        &cancel,
        redis::cmd("INFO").query_async(&mut socket),
    )
    .await
    .map_err(|s| failure("INFO", s))?;
    let field = |name: &str| {
        info.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name).then_some(value.trim())
        })
    };
    let count = field("connected_clients")
        .and_then(|value| value.parse::<usize>().ok())
        .context("无法确认连接数，读取 CLIENT LIST 需要 INFO clients")?;
    ensure!(
        count <= MAX_CLIENTS,
        "连接数 {count} 超过诊断上限 {MAX_CLIENTS}"
    );
    let process = field("run_id")
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let list: Vec<u8> = request(
        deadline,
        &cancel,
        redis::cmd("CLIENT").arg("LIST").query_async(&mut socket),
    )
    .await
    .map_err(|s| failure("CLIENT LIST", s))?;
    let clients = parse(&list)?;
    Ok(Snapshot {
        node,
        process,
        checked_at: Instant::now(),
        clients,
    })
}

fn failure(stage: &str, status: ScanStatus) -> anyhow::Error {
    let reason = match &status {
        ScanStatus::Error(_) => "命令不可用或读取失败",
        _ => status.label(),
    };
    anyhow!("{stage} 读取失败（{reason}）")
}

fn parse(list: &[u8]) -> Result<BTreeMap<u64, Client>> {
    ensure!(list.len() <= MAX_BYTES, "CLIENT LIST 超过 4 MiB");
    let text = String::from_utf8_lossy(list);
    let mut rows = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        ensure!(
            rows.len() < MAX_CLIENTS,
            "CLIENT LIST 超过 {MAX_CLIENTS} 条"
        );
        let mut id = None;
        let mut name = String::new();
        let mut source = String::new();
        let mut blocked = None;
        let mut buffer = None;
        let mut idle = None;
        for (field, value) in line
            .split_ascii_whitespace()
            .filter_map(|field| field.split_once('='))
        {
            match field {
                "id" => id = value.parse().ok(),
                "name" => name = value.chars().take(256).collect(),
                "addr" => source = source_host(value).chars().take(256).collect(),
                "flags" => blocked = Some(value.contains('b')),
                "omem" => buffer = value.parse().ok(),
                "idle" => idle = value.parse().ok(),
                _ => {}
            }
        }
        let id = id.context("CLIENT LIST 客户端编号无效")?;
        let client = Client {
            id,
            name: if name.is_empty() {
                "（未命名）".into()
            } else {
                name
            },
            source: if source.is_empty() {
                "（未知）".into()
            } else {
                source
            },
            blocked: blocked.context("CLIENT LIST 客户端标志缺失")?,
            buffer: buffer.context("CLIENT LIST 输出缓冲值无效")?,
            idle: idle.context("CLIENT LIST 空闲时间无效")?,
        };
        ensure!(
            rows.insert(id, client).is_none(),
            "CLIENT LIST 有重复的客户端编号"
        );
    }
    Ok(rows)
}

fn source_host(address: &str) -> &str {
    if address.starts_with('/') {
        return "Unix socket";
    }
    address
        .rsplit_once(':')
        .filter(|(_, port)| port.parse::<u16>().is_ok())
        .map_or(address, |(host, _)| host)
        .trim_matches(['[', ']'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_blocked_and_output_buffers_and_removes_source_ports() {
        let rows = parse(
            b"id=1 addr=127.0.0.1:123 name=orders flags=b omem=4096 idle=6 user=hidden\n\
                           id=2 addr=[::1]:123 name= flags=N omem=0 idle=1\n",
        )
        .unwrap();
        assert_eq!(
            (&rows[&1].source[..], rows[&1].buffer, rows[&1].blocked),
            ("127.0.0.1", 4096, true)
        );
        assert_eq!(
            (&rows[&2].source[..], &rows[&2].name[..]),
            ("::1", "（未命名）")
        );
        assert!(parse(b"id=1 name=test flags=N idle=1").is_err());
    }
}
