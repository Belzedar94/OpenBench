//! The writer's in-memory state kept next to the checkpoints, so that a
//! restart does not read the whole log.
//!
//! The rules hold state the graph does not: the queue, the claims accepted
//! and not landed ([`PendingLandings`]) and the claim book (CLM-4.1).  (The
//! people tables, trust included, have their own restore: `people.rs`.)  Each is rebuilt from facts of the log (`recovery`), which is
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
//! The people tables (trust, campaigns, moderation, watched keys, Alice
//! games: `people::PeopleState`) come back with [`restore_people`]: the
//! projection's copy, once it has caught up with the log, plus the frames
//! after it; without a projection (the follower), every frame from empty.
//!
//! Restart sequence (`RestartState::install`): open the store (recovery),
//! catch the projection up, restore the people tables, load the newest
//! snapshot, replay the frames after it, install the state in the rules,
//! start the writer, re-land the pending claims (`Lander::recover`) before
//! the worker API serves.  The snapshot is only a cache of that replay: the
//! facts (`archive/` + `log/`) are the system of record, so a lost or torn
//! snapshot costs time, never state (`docs/landing.md` section 8, test
//! `tests/restart_state.rs`).

use crate::pipeline::PipelineRules;
use crate::recovery::{PendingLandings, for_each_fact_frame, replay_claims};
use av2_closure::claims::ClaimBook;
use av2_facts::Fact;
use av2_queue::QueueState;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A position id by its key (64 hex), for the claim book's facts.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<av2_model::PosId>;

/// `Lookup` through a store reader (positions are never deleted, so a reader
/// newer than the frame replayed finds every key the frame names).
pub fn key_lookup(reader: &av2_store::Reader) -> impl Fn(&str) -> Option<av2_model::PosId> + '_ {
    use av2_model::GraphRead;
    move |k: &str| av2_model::Key::from_hex(k).ok().and_then(|key| reader.read(|g| g.lookup(&key.fingerprint())))
}
use std::time::{Duration, Instant};

pub const SNAPSHOT_DIR: &str = "snapshots";
const KEEP: usize = 2;

#[derive(Serialize, Deserialize)]
pub struct RestartState {
    /// The last frame whose facts are in.
    pub seq: u64,
    pub pending: PendingLandings,
    pub claim_book: ClaimBook,
    #[serde(skip)]
    pub queue: Option<QueueState>,
}

impl RestartState {
    /// The state before any frame, with `queue` as the empty queue.
    pub fn empty(queue: QueueState) -> RestartState {
        RestartState { seq: 0, pending: PendingLandings::default(), claim_book: ClaimBook::new(), queue: Some(queue) }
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
    pub fn load(store: &Path, empty_queue: impl Fn() -> QueueState, lookup: Lookup) -> Result<RestartState, String> {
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
        st.advance(store, lookup)?;
        Ok(st)
    }

    /// Replay the frames written after `self.seq`; returns how many.
    pub fn advance(&mut self, store: &Path, lookup: Lookup) -> Result<u64, String> {
        let mut n = 0u64;
        let mut err = None;
        let from = self.seq;
        for_each_fact_frame(store, from, |seq, facts| {
            if let Err(e) = self.observe(seq, facts, lookup) {
                err.get_or_insert(e);
            }
            n += 1;
        })?;
        match err {
            Some(e) => Err(e),
            None => Ok(n),
        }
    }

    fn observe(&mut self, seq: u64, facts: &[Fact], lookup: Lookup) -> Result<(), String> {
        if seq <= self.seq {
            return Ok(());
        }
        self.pending.observe(seq, facts);
        // Claims are stored and refuted by meta facts, resolved by closures.
        if facts.iter().any(|f| matches!(f, Fact::Meta(_)) || matches!(f, Fact::Opaque(o) if o.kind == "NODE_CLOSED")) {
            replay_claims(&mut self.claim_book, facts, lookup);
        }
        if let Some(q) = self.queue.as_mut() {
            av2_queue::fact::replay(q, facts).map_err(|e| format!("queue facts of frame {seq}: {e}"))?;
        }
        self.seq = seq;
        Ok(())
    }

    /// Write this state as the snapshot of frame `seq` (keeps the two newest).
    pub fn write(&self, store: &Path) -> Result<(), String> {
        self.write_paced(store, 0, &AtomicBool::new(false))
    }

    /// [`Self::write`] at `rate` bytes per second at most (0 = no limit), a
    /// piece at a time, so the disk serves everyone else in between.  Once
    /// `stop` is set the rest goes at full speed.
    pub fn write_paced(&self, store: &Path, rate: u64, stop: &AtomicBool) -> Result<(), String> {
        let d = Self::dir(store);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        let put = |name: String, bytes: &[u8]| -> Result<(), String> {
            let tmp = d.join(format!("{name}.tmp"));
            put_paced(&tmp, bytes, rate, stop).map_err(|e| e.to_string())?;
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
    }
}

/// The people tables at the writer's start: `projection` (its reader and the
/// last frame it applied, after catching up) loaded with
/// `PeopleState::load`, then every frame after that frame replayed; with no
/// projection, every frame onto an empty state.  Returns the state and how
/// many frames were replayed.
pub fn restore_people(
    store: &Path,
    projection: Option<(&av2_projection::MetaReader, u64)>,
) -> Result<(crate::people::PeopleState, u64), String> {
    let (mut s, from) = match projection {
        Some((meta, seq)) => (crate::people::PeopleState::load(meta).map_err(|e| format!("people tables from the projection: {e}"))?, seq),
        None => (crate::people::PeopleState::default(), 0),
    };
    let mut n = 0u64;
    for_each_fact_frame(store, from, |_, facts| {
        n += 1;
        for f in facts {
            s.replay(f);
        }
    })?;
    Ok((s, n))
}

/// Bytes per second the periodic snapshot writes.  Production's is 880 MB
/// (27-Dec): written at once it kept the disk busy for 10 s every ten
/// minutes, and every commit and page read of the site waited behind it.
const SNAPSHOT_RATE: u64 = 25 << 20;
/// What goes to the disk in one go.
const SNAPSHOT_PIECE: usize = 8 << 20;

/// Write `bytes` to `path`, durable, at `rate` bytes per second at most
/// (0 = no limit).  Each piece is on the disk before the next is written, so
/// at most one piece is ever waiting in the disk's queue.
fn put_paced(path: &Path, bytes: &[u8], rate: u64, stop: &AtomicBool) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    let mut rest = bytes;
    while rate > 0 && rest.len() > SNAPSHOT_PIECE && !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let (piece, after) = rest.split_at(SNAPSHOT_PIECE);
        f.write_all(piece)?;
        f.sync_data()?;
        rest = after;
        std::thread::sleep(Duration::from_secs_f64(piece.len() as f64 / rate as f64).saturating_sub(start.elapsed()));
    }
    f.write_all(rest)?;
    f.sync_all()
}
/// The snapshot thread's own state; a failed reading is tried again when the
/// next snapshot is due.
fn load_own(store: &Path, empty_queue: fn() -> QueueState, reader: &av2_store::Reader) -> Option<RestartState> {
    let lookup = key_lookup(reader);
    RestartState::load(store, empty_queue, &lookup).map_err(|e| eprintln!("snapshots: restart state: {e}")).ok()
}

/// Keep `<store>/snapshots/` current: every `every`, replay the new frames
/// onto the state and write it at `SNAPSHOT_RATE`; once more, at full speed,
/// when `stop` is set.  `state` is
/// what the writer started from (`RestartState::load`); without one the
/// thread loads its own, so a start does not wait for a second reading.
pub fn spawn_snapshotter(
    store: PathBuf,
    mut state: Option<RestartState>,
    empty_queue: fn() -> QueueState,
    every: Duration,
    stop: Arc<AtomicBool>,
    reader: av2_store::Reader,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("av2-snapshots".into())
        .spawn(move || {
            let mut last = Instant::now();
            if state.is_none() {
                state = load_own(&store, empty_queue, &reader);
            }
            loop {
                let stopping = stop.load(Ordering::Relaxed);
                if stopping || last.elapsed() >= every {
                    last = Instant::now();
                    if state.is_none() {
                        state = load_own(&store, empty_queue, &reader);
                    }
                    if let Some(state) = state.as_mut() {
                        let before = state.seq;
                        let lookup = key_lookup(&reader);
                        match state.advance(&store, &lookup) {
                            Ok(_) if state.seq > before => {
                                if let Err(e) = state.write_paced(&store, SNAPSHOT_RATE, &stop) {
                                    eprintln!("snapshots: {e}");
                                }
                            }
                            Ok(_) => {}
                            Err(e) => eprintln!("snapshots: {e}"),
                        }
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

    /// A claim of the claim book, stored (as the landing logs it).
    fn claim_input(id: u64) -> crate::pipeline::PipelineInput {
        let op = av2_facts::meta::MetaOp::ClaimStored {
            id: Some(id),
            position_key: format!("pos{id}"),
            parent_key: "pos0".into(),
            task: None,
            account: "mallory".into(),
            engine_sha: String::new(),
            kind: "MATE".into(),
            winner: "WHITE".into(),
            pv: "e2e4".into(),
        };
        crate::pipeline::PipelineInput::Facts(vec![av2_facts::meta::Meta::new(1, op).to_fact()])
    }

    fn lookup(k: &str) -> Option<av2_model::PosId> {
        k.strip_prefix("pos").and_then(|n| n.parse().ok()).map(av2_model::PosId)
    }
    #[test]
    fn the_people_tables_come_back_after_a_restart() {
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
        let svc: Arc<Service<_, _>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        let meta = |op| crate::pipeline::PipelineInput::People(Box::new(crate::people::PeopleInput::Meta { now: 1, op }));
        svc.submit_wait(meta(av2_facts::meta::MetaOp::TrustAdd { username: "alice".into(), note: String::new() })).unwrap();
        svc.submit_wait(meta(av2_facts::meta::MetaOp::TrustAdd { username: "bob".into(), note: String::new() })).unwrap();
        svc.submit_wait(meta(av2_facts::meta::MetaOp::TrustRemove { username: "bob".into() })).unwrap();
        drop(svc.shutdown());
        // A restart without a projection replays every frame.
        let (people, frames) = restore_people(d.path(), None).unwrap();
        assert!(frames >= 3);
        assert!(people.trusted.contains("alice") && !people.trusted.contains("bob"));
        // The writer started with them answers from them.
        let store = Store::open(d.path(), cfg).unwrap();
        let rules = PipelineRules::with_defaults(av2_model::PosId(0));
        *rules.people.write().unwrap() = people;
        let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
        let o = svc.submit_wait(meta(av2_facts::meta::MetaOp::TrustRemove { username: "alice".into() })).unwrap().output;
        assert!(matches!(o, crate::pipeline::PipelineOutput::People(ref p) if p.logged()), "{o:?}");
        drop(svc.shutdown());
    }

    /// An Alice game opened before a restart is still there after it: the
    /// writer started with the restored tables answers it ("No such game"
    /// before #438).
    #[test]
    fn an_alice_game_survives_a_restart() {
        use av2_alice::{Answer, Request};
        let d = tempfile::tempdir().unwrap();
        let cfg = Config {
            durable: false,
            background_checkpoint: false,
            prealloc: false,
            shard_bits: 2,
            initial_positions: 1024,
            ..Config::default()
        };
        let (w, b) = ("w".repeat(24), "b".repeat(24));
        let alice = |r: Request| crate::pipeline::PipelineInput::People(Box::new(crate::people::PeopleInput::Alice(Box::new(r))));
        let answer = |o: crate::pipeline::PipelineOutput| match o {
            crate::pipeline::PipelineOutput::People(p) => crate::alice::answer_of(&p).expect("an answer"),
            other => panic!("{other:?}"),
        };
        let store = Store::create(d.path(), cfg.clone()).unwrap();
        let svc: Arc<Service<_, _>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        let create =
            Request::Create { now: 1, color: "white".into(), white_token: w.clone(), black_token: b.clone(), name: "ann".into(), ip: None };
        assert!(matches!(answer(svc.submit_wait(alice(create)).unwrap().output), Answer::Created { .. }));
        let join = Request::Join { now: 2, token: b.clone(), name: "bo".into() };
        assert!(!matches!(answer(svc.submit_wait(alice(join)).unwrap().output), Answer::Error { .. }));
        drop(svc.shutdown());
        // Restart: the game comes back with the people tables.
        let (people, _) = restore_people(d.path(), None).unwrap();
        assert_eq!(people.alice.len(), 1);
        assert!(people.alice.find(&w).is_some() && people.alice.find(&b).is_some());
        let store = Store::open(d.path(), cfg.clone()).unwrap();
        let rules = PipelineRules::with_defaults(av2_model::PosId(0));
        *rules.people.write().unwrap() = people;
        let svc: Arc<Service<_, _>> = Service::start(store, rules, ServiceConfig::default()).unwrap();
        let resign = Request::Resign { now: 3, token: w.clone() };
        let a = answer(svc.submit_wait(alice(resign)).unwrap().output);
        assert!(!matches!(a, Answer::Error { status: 404, .. }), "the game is known after the restart: {a:?}");
        drop(svc.shutdown());
        // Without the restore (the bug), the same request finds no game.
        let store = Store::open(d.path(), cfg).unwrap();
        let svc: Arc<Service<_, _>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        let a = answer(svc.submit_wait(alice(Request::Resign { now: 4, token: b })).unwrap().output);
        assert!(matches!(a, Answer::Error { status: 404, .. }), "{a:?}");
        drop(svc.shutdown());
    }
    #[test]
    fn a_paced_file_has_every_byte_and_keeps_its_rate() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        let bytes: Vec<u8> = (0..2 * SNAPSHOT_PIECE + 12_345).map(|i| (i * 31 % 251) as u8).collect();
        // Two whole pieces at 80 MiB/s are 0.2 s at least.
        let go = AtomicBool::new(false);
        let start = Instant::now();
        put_paced(&p, &bytes, 80 << 20, &go).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(195), "{:?}", start.elapsed());
        assert!(std::fs::read(&p).unwrap() == bytes);
        // Stopping: a rate that would take hours does not hold the exit.
        put_paced(&p, &bytes, 1024, &AtomicBool::new(true)).unwrap();
        assert!(std::fs::read(&p).unwrap() == bytes);
        // Shorter than a piece, and empty.
        for n in [0, 1, SNAPSHOT_PIECE] {
            put_paced(&p, &bytes[..n], 1024, &go).unwrap();
            assert!(std::fs::read(&p).unwrap() == bytes[..n]);
        }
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
        svc.submit_wait(claim_input(1)).unwrap();
        drop(svc.shutdown());
        let q = || QueueState::new(av2_queue::QueueConfig::default());
        let st = RestartState::load(d.path(), q, &lookup).unwrap();
        assert_eq!(st.claim_book.claims.len(), 1);
        let seq = st.seq;
        st.write(d.path()).unwrap();
        // More frames after the snapshot.
        let store = Store::open(d.path(), cfg).unwrap();
        let svc: Arc<Service<_, _>> =
            Service::start(store, PipelineRules::with_defaults(av2_model::PosId(0)), ServiceConfig::default()).unwrap();
        svc.submit_wait(claim_input(2)).unwrap();
        drop(svc.shutdown());
        let st = RestartState::load(d.path(), q, &lookup).unwrap();
        assert!(st.seq > seq, "the frames after the snapshot are replayed");
        assert_eq!(st.claim_book.claims.len(), 2);
        let mut rules = PipelineRules::with_defaults(av2_model::PosId(0));
        st.install(&mut rules);
        assert_eq!(rules.claim_book.open_on(av2_model::PosId(2)).len(), 1);
        // A snapshot without its queue file is skipped.
        std::fs::remove_file(d.path().join(SNAPSHOT_DIR).join(format!("queue-{seq}.bin"))).unwrap();
        assert_eq!(RestartState::load(d.path(), q, &lookup).unwrap().claim_book.claims.len(), 2, "rebuilt from the log instead");
    }
}
