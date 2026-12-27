use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use anyhow::{Result, bail};
use redis::{ErrorKind, RedisError, ServerErrorKind};
use serde::Serialize;
use tokio::{
    sync::Mutex,
    time::{Instant, error::Elapsed},
};

use crate::{
    key_detail::{Detail, KeyFields, MetadataConnections},
    redis_scan::{LocatedKey, Topology, key_slot},
};

const REFRESH_BACKOFF: Duration = Duration::from_millis(500);

struct RefreshRequest {
    moved: bool,
    old_address: Option<String>,
}

impl RefreshRequest {
    fn accepts(&self, topology: &Topology, key: &[u8]) -> bool {
        topology.owner(key).is_ok_and(|node| {
            !self.moved || self.old_address.as_deref() != Some(node.label.as_str())
        })
    }

    async fn resolve(&self, topology: &Topology, key: &[u8]) -> Result<Topology> {
        // Fetch a slot map from known members. Redirect replies never choose credential targets.
        topology
            .refresh(self.moved.then_some(key), self.old_address.as_deref())
            .await
    }
}

type KeyRead = std::result::Result<Detail, RefreshRequest>;

async fn read_key(
    topology: &Topology,
    key: &[u8],
    fields: KeyFields,
    connections: Option<&MetadataConnections>,
) -> Result<KeyRead> {
    let node = match topology.owner(key) {
        Ok(node) => node,
        Err(_) if topology.clustered => {
            return Ok(Err(RefreshRequest {
                moved: true,
                old_address: None,
            }));
        }
        Err(error) => return Err(error),
    };
    let request = LocatedKey {
        key: key.to_vec(),
        node: node.clone(),
    };
    match Detail::open(request, false, fields, connections).await {
        Ok(detail) => Ok(Ok(detail)),
        Err(error) if topology.clustered => {
            let redis_error = error.downcast_ref::<RedisError>();
            if let Some(redirect) =
                redis_error.filter(|error| error.kind() == ErrorKind::Server(ServerErrorKind::Ask))
            {
                let target = topology.ask_target(redirect, key, node)?.clone();
                let request = LocatedKey {
                    key: key.to_vec(),
                    node: target,
                };
                return Ok(Ok(Detail::open(request, true, fields, None).await?));
            }
            let moved = redis_error
                .is_some_and(|error| error.kind() == ErrorKind::Server(ServerErrorKind::Moved));
            if moved || redis_error.is_some_and(RedisError::is_io_error) || error.is::<Elapsed>() {
                Ok(Err(RefreshRequest {
                    moved,
                    old_address: Some(node.label.clone()),
                }))
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}

fn locate_key(topology: &Topology, key: Vec<u8>) -> Result<LocatedKey> {
    let node = topology.owner(&key)?.clone();
    Ok(LocatedKey { key, node })
}

pub async fn open_key(
    topology: &Topology,
    key: Vec<u8>,
    fields: KeyFields,
) -> Result<(Result<Detail>, Option<Topology>)> {
    match read_key(topology, &key, fields, None).await? {
        Ok(detail) => Ok((Ok(detail), None)),
        Err(request) => {
            let refreshed = request.resolve(topology, &key).await?;
            let located = locate_key(&refreshed, key)?;
            let detail = Detail::open(located, false, fields, None).await;
            Ok((detail, Some(refreshed)))
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct RoutingStats {
    pub refresh_attempts: usize,
    pub refreshes_applied: usize,
    pub refreshes_deferred: usize,
}

#[derive(Default)]
struct RefreshState {
    // A failed MOVED lookup applies to its slot, while a transport failure applies to the endpoint.
    failures: BTreeMap<(Option<u16>, Option<String>), Instant>,
    stats: RoutingStats,
}

pub struct BatchLookup {
    current: RefCell<Rc<Topology>>,
    refresh: Mutex<RefreshState>,
    connections: MetadataConnections,
}

impl BatchLookup {
    pub fn new(topology: Topology) -> Self {
        Self {
            current: RefCell::new(Rc::new(topology)),
            refresh: Mutex::default(),
            connections: MetadataConnections::default(),
        }
    }

    pub async fn open(&self, key: Vec<u8>, fields: KeyFields) -> Result<Detail> {
        let observed = self.current.borrow().clone();
        let fields = KeyFields {
            verify_primary: observed.sentinel_service().is_some(),
            ..fields
        };
        match read_key(&observed, &key, fields, Some(&self.connections)).await? {
            Ok(detail) => Ok(detail),
            Err(request) => {
                let refreshed = self.refresh(&observed, &key, request).await?;
                let located = locate_key(&refreshed, key)?;
                Detail::open(located, false, fields, Some(&self.connections)).await
            }
        }
    }

    pub fn routing_stats(&mut self) -> RoutingStats {
        self.refresh.get_mut().stats
    }

    pub async fn confirm_sentinel(&self) -> Result<(Topology, bool)> {
        let observed = self.current.borrow().clone();
        let refreshed = observed.confirm_sentinel().await?;
        let same_primary = observed.same_routing(&refreshed);
        Ok((refreshed, same_primary))
    }

    async fn refresh(
        &self,
        observed: &Rc<Topology>,
        key: &[u8],
        request: RefreshRequest,
    ) -> Result<Rc<Topology>> {
        // Only refreshes are serialized. Reads use a snapshot and never wait on that lock.
        let mut state = self.refresh.lock().await;
        let current = self.current.borrow().clone();
        if !Rc::ptr_eq(observed, &current) && request.accepts(&current, key) {
            return Ok(current);
        }
        let scope = (
            request.moved.then(|| key_slot(key)),
            request.old_address.clone(),
        );
        if state
            .failures
            .get(&scope)
            .is_some_and(|until| *until > Instant::now())
        {
            state.stats.refreshes_deferred += 1;
            bail!("近期未能刷新此 Key 的集群路由");
        }
        state.stats.refresh_attempts += 1;
        match request.resolve(&current, key).await {
            Ok(topology) => {
                let topology = Rc::new(topology);
                *self.current.borrow_mut() = topology.clone();
                state.failures.clear();
                state.stats.refreshes_applied += 1;
                Ok(topology)
            }
            Err(error) => {
                state
                    .failures
                    .insert(scope, Instant::now() + REFRESH_BACKOFF);
                Err(error)
            }
        }
    }
}
