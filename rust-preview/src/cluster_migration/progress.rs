//! The CLI follows a signal file and prints stable machine-readable events.
//! The TUI instead observes only the latest snapshot, with no terminal I/O.
use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::Result;
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{EngineState, Primaries, Shard, fenced, key_count};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Phase {
    #[default]
    Starting,
    FullSync,
    Incremental,
    AwaitingFence,
    Draining,
    Validating,
    Validated,
}

#[derive(Clone, Default)]
pub(crate) struct Progress {
    pub phase: Phase,
    pub source_keys: u64,
    pub target_keys: u64,
    pub full_shards: usize,
    pub lag_bytes: Option<u64>,
    pub pending_entries: Option<u64>,
    pub shards: Vec<Shard>,
    pub counts_match: bool,
    pub checked: u64,
}

impl Progress {
    fn sample(&mut self, state: Option<&EngineState>, marks: &Primaries, writers: usize) {
        // Iterate over expected sources. A repeated address cannot count twice
        // or make a missing shard look caught up.
        let mut readers = BTreeMap::new();
        if let Some(state) = state {
            for reader in &state.reader {
                readers
                    .entry(&reader.address)
                    .and_modify(|duplicate| *duplicate = None)
                    .or_insert(Some(reader));
            }
        }
        self.shards = marks
            .iter()
            .map(|(address, mark)| {
                let reader = readers.get(address).copied().flatten();
                let full = reader.is_some_and(|reader| reader.status == "syncing aof");
                Shard {
                    full,
                    required: mark.offset,
                    forwarded: reader.filter(|_| full).map(|r| r.aof_sent_offset),
                }
            })
            .collect();
        self.full_shards = self.shards.iter().filter(|shard| shard.full).count();
        self.lag_bytes = state
            .filter(|s| s.reader.len() == marks.len())
            .and_then(|_| {
                self.shards.iter().try_fold(0u64, |sum, shard| {
                    let offset = shard.forwarded?;
                    Some(sum.saturating_add(shard.required.saturating_sub(offset).max(0) as u64))
                })
            });
        self.pending_entries = state.filter(|s| s.writer.len() == writers).map(|s| {
            s.writer
                .iter()
                .map(|writer| writer.unanswered_entries)
                .fold(0, u64::saturating_add)
        });
    }

    pub(super) fn compare_counts(&mut self, source: &Primaries, target: &Primaries) {
        self.source_keys = key_count(source);
        self.target_keys = key_count(target);
        self.counts_match = self.source_keys == self.target_keys;
    }

    pub(super) fn full_sync_complete(&self, state: &EngineState) -> bool {
        self.pending_entries.is_some()
            && self.full_shards == self.shards.len()
            && self.shards.len() == state.reader.len()
            && !self.shards.is_empty()
    }

    pub(super) fn caught_up(&self, state: &EngineState) -> bool {
        self.full_sync_complete(state)
            && state.consistent
            && self.pending_entries == Some(0)
            && self.lag_bytes == Some(0)
            && state
                .writer
                .iter()
                .all(|writer| writer.unanswered_bytes == 0)
    }
}

#[derive(Clone)]
pub(crate) struct Control {
    cancel: CancellationToken,
    fence: CancellationToken,
    updates: watch::Sender<Progress>,
}

impl Control {
    pub fn new() -> (Self, watch::Receiver<Progress>) {
        let (updates, receiver) = watch::channel(Progress::default());
        (
            Self {
                cancel: CancellationToken::new(),
                fence: CancellationToken::new(),
                updates,
            },
            receiver,
        )
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn confirm_fence(&self) {
        if matches!(
            self.updates.borrow().phase,
            Phase::Incremental | Phase::AwaitingFence
        ) {
            self.fence.cancel();
        }
    }
}

pub(super) enum Session<'a> {
    Cli(&'a Path),
    Tui(Control),
}

impl Session<'_> {
    pub async fn interrupted(&self) {
        match self {
            Self::Cli(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
            Self::Tui(control) => tokio::select! {
                () = control.cancel.cancelled() => (),
                () = control.updates.closed() => (),
            },
        }
    }

    pub fn fenced(&self) -> Result<bool> {
        match self {
            Self::Cli(path) => fenced(path),
            Self::Tui(control) => Ok(control.fence.is_cancelled()),
        }
    }

    pub fn publish(&self, progress: &Progress) {
        if let Self::Tui(control) = self {
            control.updates.send_replace(progress.clone());
        }
    }

    pub fn transition(&self, progress: &mut Progress, phase: Phase) {
        if progress.phase == phase {
            return;
        }
        progress.phase = phase;
        if let Self::Cli(_) = self {
            let label = match phase {
                Phase::FullSync => "full_sync",
                Phase::Incremental => "incremental_sync",
                Phase::AwaitingFence => "awaiting_write_fence",
                Phase::Draining => "draining",
                Phase::Validating => "validating",
                Phase::Starting | Phase::Validated => return,
            };
            eprintln!("migration_phase={label}");
        }
        self.publish(progress);
    }

    pub fn observe(
        &self,
        progress: &mut Progress,
        source: &Primaries,
        target: &Primaries,
        state: Option<&EngineState>,
        fence: Option<&Primaries>,
    ) {
        progress.source_keys = key_count(source);
        progress.target_keys = key_count(target);
        progress.sample(state, fence.unwrap_or(source), target.len());
        self.publish(progress);
    }

    pub fn report_lag(&self, progress: &Progress, next: &mut Instant) {
        if let Self::Cli(_) = self
            && let (Some(lag), Some(pending)) = (progress.lag_bytes, progress.pending_entries)
            && Instant::now() >= *next
        {
            eprintln!("migration_lag_bytes={lag} pending_target_entries={pending}");
            *next = Instant::now() + Duration::from_secs(5);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_migration::{Primary, Reader, Writer};

    fn sample() -> (Primaries, EngineState) {
        let sources = ["a", "b"]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    Primary {
                        process: String::new(),
                        history: String::new(),
                        offset: 100,
                        keys: 5,
                    },
                )
            })
            .collect();
        let state = EngineState {
            consistent: true,
            reader: ["b", "a"]
                .into_iter()
                .map(|name| Reader {
                    address: name.to_owned(),
                    status: "syncing aof".to_owned(),
                    aof_sent_offset: 100,
                })
                .collect(),
            writer: vec![Writer {
                unanswered_entries: 0,
                unanswered_bytes: 0,
            }],
        };
        (sources, state)
    }

    #[test]
    fn progress_tracks_each_reader_and_never_offsets_one_shards_lag_against_another() {
        let (marks, mut state) = sample();
        let mut progress = Progress::default();
        state.reader[0].status = "syncing rdb".to_owned();
        progress.sample(Some(&state), &marks, 1);
        assert_eq!(progress.full_shards, 1);
        assert!(progress.shards[0].full);
        assert_eq!(progress.shards[1].forwarded, None);
        assert_eq!(progress.lag_bytes, None);

        state.reader[0].status = "syncing aof".to_owned();
        state.reader[0].aof_sent_offset = 75;
        state.reader[1].aof_sent_offset = 125;
        state.writer[0].unanswered_entries = 4;
        progress.sample(Some(&state), &marks, 1);
        assert_eq!(progress.full_shards, 2);
        assert_eq!(progress.lag_bytes, Some(25));
        assert_eq!(progress.pending_entries, Some(4));
        assert!(!progress.caught_up(&state));

        state.reader[0].aof_sent_offset = 100;
        state.writer[0].unanswered_entries = 0;
        state.writer[0].unanswered_bytes = 1;
        progress.sample(Some(&state), &marks, 1);
        assert!(!progress.caught_up(&state));
        state.writer[0].unanswered_bytes = 0;
        assert!(progress.caught_up(&state));
        state.consistent = false;
        assert!(!progress.caught_up(&state));
    }

    #[test]
    fn duplicate_readers_and_missing_writers_cannot_pass() {
        let (marks, mut state) = sample();
        let mut progress = Progress::default();
        progress.sample(Some(&state), &marks, 2);
        assert_eq!(progress.pending_entries, None);
        assert!(!progress.caught_up(&state));
        state.reader[0].address = "a".to_owned();
        progress.sample(Some(&state), &marks, 1);
        assert_eq!(progress.lag_bytes, None);
        assert!(!progress.caught_up(&state));
        progress.sample(None, &marks, 1);
        assert_eq!(progress.pending_entries, None);
        assert_eq!(progress.full_shards, 0);
    }

    #[tokio::test]
    async fn fence_requires_the_live_phase_and_disconnect_stops_the_session() {
        let (control, receiver) = Control::new();
        let session = Session::Tui(control.clone());
        let mut progress = Progress::default();
        session.transition(&mut progress, Phase::FullSync);
        control.confirm_fence();
        assert!(!session.fenced().unwrap());
        session.transition(&mut progress, Phase::Incremental);
        assert_eq!(receiver.borrow().phase, Phase::Incremental);
        control.confirm_fence();
        assert!(session.fenced().unwrap());
        drop(receiver);
        tokio::time::timeout(Duration::from_secs(1), session.interrupted())
            .await
            .unwrap();
    }
}
