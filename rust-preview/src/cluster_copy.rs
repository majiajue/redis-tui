use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    process::ExitCode,
    time::Duration,
};

use anyhow::{Result, ensure};
use redis::{RedisError, RedisResult};
use serde_json::json;
use tokio::time::{Instant, timeout, timeout_at};

use crate::{
    incident::{millis, now_millis, write_report_json},
    profiles::Login,
    redis_scan::{Node, REQUEST_LIMIT, Topology, connect, key_slot},
    ssh_transport::RedisConnection,
};

pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
const RUN_BUDGET: Duration = Duration::from_secs(60);
const KEY_BUDGET: Duration = Duration::from_secs(8);
const CONNECTION_LIMIT: usize = 8;

pub(crate) struct Side {
    topology: Topology,
    sockets: BTreeMap<String, RedisConnection>,
}

impl Side {
    pub(crate) fn new(topology: Topology) -> Self {
        Self {
            topology,
            sockets: BTreeMap::new(),
        }
    }

    pub(crate) async fn socket(
        &mut self,
        key: &[u8],
    ) -> Result<&mut RedisConnection, &'static str> {
        let node = self.topology.owner(key).map_err(|_| "slot_unavailable")?;
        let label = node.label.clone();
        if !self.sockets.contains_key(&label) {
            if self.sockets.len() == CONNECTION_LIMIT {
                self.sockets.clear();
            }
            let connection = primary_socket(&self.topology, node).await?;
            self.sockets.insert(label.clone(), connection);
        }
        self.sockets.get_mut(&label).ok_or("connection_unavailable")
    }

    fn invalidate(&mut self, key: &[u8]) {
        if let Ok(node) = self.topology.owner(key) {
            self.sockets.remove(&node.label);
        }
    }
}

pub(crate) async fn primary_socket(
    topology: &Topology,
    node: &Node,
) -> Result<RedisConnection, &'static str> {
    let expected = topology
        .peers()
        .iter()
        .find(|peer| peer.primary && peer.address() == node.label)
        .and_then(|peer| peer.id())
        .ok_or("node_identity_unavailable")?;
    let mut connection = timeout(REQUEST_LIMIT, connect(node))
        .await
        .map_err(|_| "connection_timeout")?
        .map_err(|error| classify(&error, false))?;
    let actual: String = read_command(
        redis::cmd("CLUSTER")
            .arg("MYID")
            .query_async(&mut connection),
    )
    .await?;
    if actual != expected {
        return Err("node_identity_changed");
    }
    Ok(connection)
}

fn classify(error: &RedisError, writing: bool) -> &'static str {
    match error.code() {
        Some("NOPERM") | Some("NOAUTH") | Some("WRONGPASS") => "permission_denied",
        Some("MOVED") | Some("ASK") | Some("TRYAGAIN") | Some("CLUSTERDOWN") => "route_changed",
        Some("BUSYKEY") if writing => "target_exists",
        _ if writing && (error.is_io_error() || error.is_timeout()) => "write_unconfirmed",
        _ if writing => "restore_rejected",
        _ if error.is_timeout() => "read_timeout",
        _ => "read_failed",
    }
}

async fn read_command<T>(request: impl Future<Output = RedisResult<T>>) -> Result<T, &'static str> {
    timeout(REQUEST_LIMIT, request)
        .await
        .map_err(|_| "read_timeout")?
        .map_err(|error| classify(&error, false))
}

pub(crate) fn cluster_ids(topology: &Topology) -> Result<BTreeSet<&str>> {
    ensure!(
        topology.clustered && topology.db() == 0,
        "跨集群复制要求 Redis Cluster DB 0"
    );
    ensure!(topology.covered_slots() == 16_384, "两端都必须覆盖全部槽位");
    let ids: Option<BTreeSet<_>> = topology.peers().iter().map(|peer| peer.id()).collect();
    let ids = ids.unwrap_or_default();
    ensure!(!ids.is_empty(), "无法确认集群节点身份");
    Ok(ids)
}

fn deadline_ttl(ttl: i64, started: Instant) -> Result<u64, &'static str> {
    match ttl {
        -1 => Ok(0),
        1.. => {
            let remaining = (ttl as u64).saturating_sub(millis(started.elapsed()));
            if remaining == 0 {
                Err("expired_during_copy")
            } else {
                Ok(remaining)
            }
        }
        -2 | 0 => Err("expired_during_copy"),
        _ => Err("invalid_ttl"),
    }
}

enum Preparation {
    Skip(&'static str),
    Value(Vec<u8>, i64, Instant),
}

async fn prepare(
    source: &mut Side,
    target: &mut Side,
    key: &[u8],
    apply: bool,
) -> Result<Preparation, &'static str> {
    let existing = read_command(
        redis::cmd("EXISTS")
            .arg(key)
            .query_async::<bool>(target.socket(key).await?),
    )
    .await?;
    if existing {
        return Ok(Preparation::Skip("target_exists"));
    }
    let socket = source.socket(key).await?;
    let memory = read_command(
        redis::cmd("MEMORY")
            .arg("USAGE")
            .arg(key)
            .arg("SAMPLES")
            .arg(5)
            .query_async::<Option<u64>>(socket),
    )
    .await?;
    let Some(memory) = memory else {
        return Ok(Preparation::Skip("source_missing"));
    };
    if memory > MAX_BYTES as u64 {
        return Err("source_over_limit");
    }
    if !apply {
        return Ok(Preparation::Skip("ready"));
    }

    let started = Instant::now();
    let mut snapshot = redis::pipe();
    snapshot.atomic().cmd("DUMP").arg(key).cmd("PTTL").arg(key);
    let (payload, ttl): (Option<Vec<u8>>, i64) = read_command(snapshot.query_async(socket)).await?;
    let Some(payload) = payload else {
        return Ok(Preparation::Skip("source_missing"));
    };
    if payload.len() > MAX_BYTES {
        return Err("payload_over_limit");
    }
    Ok(Preparation::Value(payload, ttl, started))
}

async fn copy_one(
    source: &mut Side,
    target: &mut Side,
    key: &[u8],
    apply: bool,
    deadline: Instant,
) -> Result<&'static str, &'static str> {
    let (payload, ttl, started) = match timeout_at(deadline, prepare(source, target, key, apply))
        .await
        .map_err(|_| "deadline")??
    {
        Preparation::Skip(status) => return Ok(status),
        Preparation::Value(payload, ttl, started) => (payload, ttl, started),
    };
    let socket = timeout_at(deadline, target.socket(key))
        .await
        .map_err(|_| "deadline")??;
    let ttl = deadline_ttl(ttl, started)?;
    if Instant::now() >= deadline {
        return Err("deadline");
    }
    let reply = timeout_at(
        deadline.min(Instant::now() + REQUEST_LIMIT),
        redis::cmd("RESTORE")
            .arg(key)
            .arg(ttl)
            .arg(payload)
            .query_async::<String>(socket),
    )
    .await
    .map_err(|_| "write_unconfirmed")?;
    match reply {
        Ok(status) if status == "OK" => Ok("copied"),
        Ok(_) => Err("write_unconfirmed"),
        Err(error) if error.code() == Some("BUSYKEY") => Ok("target_exists"),
        Err(error) => Err(classify(&error, true)),
    }
}

pub async fn run(
    source: &Login,
    target: &Login,
    keys: Vec<Vec<u8>>,
    apply: bool,
    output: impl Write,
) -> Result<ExitCode> {
    let (source, target) = tokio::try_join!(source.connect(), target.connect())?;
    ensure!(
        cluster_ids(&source)?.is_disjoint(&cluster_ids(&target)?),
        "源与目标属于同一集群或共享节点"
    );
    let (mut source, mut target) = (Side::new(source), Side::new(target));
    let mut counts = BTreeMap::new();
    let deadline = Instant::now() + RUN_BUDGET;
    let mut complete = true;
    let mut rows = Vec::with_capacity(keys.len());
    for (index, key) in keys.into_iter().enumerate() {
        let status = if Instant::now() >= deadline {
            Err("deadline")
        } else {
            let key_deadline = deadline.min(Instant::now() + KEY_BUDGET);
            // Leave timeout classification to RESTORE once a write has been sent.
            copy_one(&mut source, &mut target, &key, apply, key_deadline).await
        };
        let status = match status {
            Ok(status) => status,
            Err(status) => {
                complete = false;
                source.invalidate(&key);
                target.invalidate(&key);
                status
            }
        };
        *counts.entry(status).or_insert(0usize) += 1;
        rows.push(json!({"key": format!("key-{:03}", index + 1), "slot": key_slot(&key), "status": status}));
    }
    write_report_json(
        output,
        &json!({
            "schema": "redis-tui-cluster-copy",
            "schema_version": 1,
            "mode": if apply { "copy" } else { "preview" },
            "exported_at_unix_ms": now_millis(),
            "has_gaps": !complete,
            "max_payload_bytes": MAX_BYTES,
            "counts": counts,
            "keys": rows,
        }),
    )?;
    Ok(if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}
