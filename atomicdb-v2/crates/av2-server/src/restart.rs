//! The writer's in-memory state kept next to the checkpoints, so that a
//! restart does not read the whole log.
//!
//! The rules hold state the graph does not: the queue, the claims accepted
//! and not landed ([`PendingLandings`]), the claim book (CLM-4.1) and the
//! trust set.  Each is rebuilt from facts of the log (`recovery`), which is
//! correct from an empty start but reads every frame.  [`RestartState`] is
//! that rebuild at a frame `seq`, written to `<store>/snapshots/` (a JSON
//! document and the queue's own snapshot bytes, both named for `seq`, written
//! to a temporary name and renamed; the two newest kept).  A restart loads
//! the newest and replays the frames after it, so a lost or old snapshot only
//! costs time.
//!
//! The snapshot is taken from the log, not from the writer: a thread
//! ([`spawn_snapshotter`]) replays the frames written since its last snapshot
//! every few minutes (and once more when it stops).  It never touches the
//! writer, and what it writes is exactly the state after frame `seq`.
//!
//! Restart sequence (`RestartState::install`): open the store (recovery),
//! load the newest snapshot, replay the frames after it, install the state
//! in the rules, start the writer, re-land the pending claims
//! (`Lander::recover`).

use crate::pipeline::{PENDING_CLAIM_FACT, PipelineRules};
use crate::recovery::{PendingLandings, for_each_fact_frame, replay_claim_book, trust_of};
use av2_closure::claims::ClaimBook;
use av2_facts::Fact;
use av2_queue::QueueState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const SNAPSHOT_DIR: &str = "snapshots";
const KEEP: usize = 2;

#[derive(Serialize, Deserialize)]
pub struct RestartState {
    /// The last frame whose facts are in.
    pub seq: u64,
    pub pending: PendingLandings,
    pub claim_book: ClaimBook,
    /// The `trust_change.v1` facts in log order (a handful).
    pub trust: Vec<Value>,
    #[serde(skip)]
    pub queue: Option<QueueState>,
}

impl RestartState {
    /// The state before any frame, with `queue` as the empty queue.
    pub fn empty(queue: QueueState) -> RestartState {
        RestartState { seq: 0, pending: PendingLandings::default(), claim_book: ClaimBook::new(), trust: Vec::new(), queue: Some(queue) }
    }

    fn dir(store: &Path) -> PathBuf {
        store.join(SNAPSHOT_DIR)
    }

    /// The sequence numbers of the snapshots in `store`, newest first.
    fn list(store: &Path) -> Vec<u64> {
        let mut v: Vec<u64> = std::fs::read_dir(Self::dir(store))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let n = e.file_name().to_string_lossy().to_string();
                        n.strip_prefix("restart-").and_then(|s| s.strip_suffix(".json")).and_then(|s| s.parse().ok())
                    })
                    .collect()
            })
            .unwrap_or_default();
        v.sort_unstable_by(|a, b| b.cmp(a));
        v
    }

    /// The newest readable snapshot of `store` (or `empty`), then every frame
    /// after it.
    pub fn load(store: &Path, empty_queue: impl Fn() -> QueueState) -> Result<RestartState, String> {
        let mut st = None;
        for seq in Self::list(store) {
            let d = Self::dir(store);
            let doc = std::fs::read_to_string(d.join(format!("restart-{seq}.json"))).ok();
            let q = std::fs::read(d.join(format!("queue-{seq}.bin"))).ok();
            if let (Some(doc), Some(q)) = (doc, q)
                && let (Ok(mut s), Ok(queue)) = (serde_json::from_str::<RestartState>(&doc), QueueState::restore(&q))
            {
                s.claim_book = s.claim_book.restore();
                s.queue = Some(queue);
                st = Some(s);
                break;
            }
        }
        let mut st = st.unwrap_or_else(|| RestartState::empty(empty_queue()));
        st.advance(store)?;
        Ok(st)
    }

    /// Replay the frames written after `self.seq`; returns how many.
    pub fn advance(&mut self, store: &Path) -> Result<u64, String> {
        let mut n = 0u64;
        let mut err = None;
        let from = self.seq;
        for_each_fact_frame(store, from, |seq, facts| {
            if let Err(e) = self.observe(seq, facts) {
                err.get_or_insert(e);
            }
            n += 1;
        })?;
        match err {
            Some(e) => Err(e),
            None => Ok(n),
        }
    }

    fn observe(&mut self, seq: u64, facts: &[Fact]) -> Result<(), String> {
        if seq <= self.seq {
            return Ok(());
        }
        self.pending.observe(seq, facts);
        if facts.iter().any(|f| matches!(f, Fact::Opaque(o) if o.kind == PENDING_CLAIM_FACT)) {
            self.claim_book = replay_claim_book(std::mem::take(&mut self.claim_book), facts);
        }
        for f in facts {
            if let Fact::Opaque(o) = f
                && o.kind == "trust_change.v1"
                && let Ok(v) = serde_json::from_str::<Value>(&o.data.0)
            {
                self.trust.push(v);
            }
        }
        if let Some(q) = self.queue.as_mut() {
            av2_queue::fact::replay(q, facts).map_err(|e| format!("queue facts of frame {seq}: {e}"))?;
        }
        self.seq = seq;
        Ok(())
    }

    /// Write this state as the snapshot of frame `seq` (keeps the two newest).
    pub fn write(&self, store: &Path) -> Result<(), String> {
        let d = Self::dir(store);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        let put = |name: String, bytes: &[u8]| -> Result<(), String> {
            let tmp = d.join(format!("{name}.tmp"));
            {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
                f.write_all(bytes).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
            }
            std::fs::rename(&tmp, d.join(name)).map_err(|e| e.to_string())
        };
        let q = self.queue.as_ref().map(QueueState::snapshot).unwrap_or_default();
        // The queue first: a JSON document is only read with its queue file.
        put(format!("queue-{}.bin", self.seq), &q)?;
        put(format!("restart-{}.json", self.seq), serde_json::to_string(self).map_err(|e| e.to_string())?.as_bytes())?;
        for old in Self::list(store).into_iter().skip(KEEP) {
            let _ = std::fs::remove_file(d.join(format!("restart-{old}.json")));
            let _ = std::fs::remove_file(d.join(format!("queue-{old}.bin")));
        }
        Ok(())
    }

    /// Put the state into the rules (before the writer starts).
    pub fn install(self, rules: &mut PipelineRules) {
        if let Some(q) = self.queue {
            rules.queue = q;
        }
        rules.claim_book = self.claim_book;
        for v in &self.trust {
            if let Some(c) = trust_of(v) {
                rules.trust.apply(&c);
            }
        }
    }
}

/// Keep `<store>/snapshots/` current: every `every`, replay the new frames
/// onto the state and write it; once more when `stop` is set.  `state` is
/// what the writer started from (`RestartState::load`).
pub fn spawn_snapshotter(store: PathBuf, mut state: RestartState, every: Duration, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("av2-snapshots".into())
        .spawn(move || {
            let mut last = Instant::now();
            loop {
                let stopping = stop.load(Ordering::Relaxed);
                if stopping || last.elapsed() >= every {
                    last = Instant::now();
                    let before = state.seq;
                    match state.advance(&store) {
                        Ok(_) if state.seq > before => {
                            if let Err(e) = state.write(&store) {
                                eprintln!("snapshots: {e}");
                            }
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("snapshots: {e}"),
                    }
                }
                if stopping {
                    return;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
        .expect("snapshot thread")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Service, ServiceConfig};
    use av2_store::{Config, Store};

    fn trust_input(name: &str) -> crate::pipeline::PipelineInput {
        crate::pipeline::PipelineInput::Trust(av2_closure::trust::TrustChange::Add { username: name.into() })
    }

    #[test]
    fn a_snapshot_plus_the_frames_after_it_rebuild_the_state() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Config::default()
        };
        let store = Store::create(d.path(), cfg.clone()).unwrap();
        let rules = PipelineRules::with_defaults(av2_model::PosId(0));
        let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
        svc.submit_wait(trust_input("alice")).unwrap();
        drop(svc.shutdown());
        let q = || QueueState::new(av2_queue::QueueConfig::default());
        let st = RestartState::load(d.path(), q).unwrap();
        assert_eq!(st.trust.len(), 1);
        let seq = st.seq;
        st.write(d.path()).unwrap();
        // More frames after the snapshot.
        let store = Store::open(d.path(), cfg).unwrap();
        let svc: Arc<Service<_, _>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        svc.submit_wait(trust_input("bob")).unwrap();
        drop(svc.shutdown());
        let st = RestartState::load(d.path(), q).unwrap();
        assert!(st.seq > seq, "the frames after the snapshot are replayed");
        assert_eq!(st.trust.len(), 2);
        let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
        st.install(&mut rules);
        assert!(rules.trust.account_trusted("alice") && rules.trust.account_trusted("bob"));
        // A snapshot without its queue file is skipped.
        std::fs::remove_file(d.path().join(SNAPSHOT_DIR).join(format!("queue-{seq}.bin"))).unwrap();
        assert_eq!(RestartState::load(d.path(), q).unwrap().trust.len(), 2, "rebuilt from the log instead");
    }
}
