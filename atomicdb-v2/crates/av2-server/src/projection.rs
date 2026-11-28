//! The relational projection inside the service (plan D7,
//! `docs/projection.md`): what the writer logs for it, and the projector
//! thread that turns the log into `meta.sqlite` for the pages and the API.
//!
//! **Writer side** (called from `pipeline.rs`):
//! - [`closure_fact`]: every `Effects::node_closed` becomes one
//!   `Fact::Closure` (kind 12), which carries the proof and the provenance
//!   v1's `ClosureProvenance` needs besides the `NODE_CLOSED` payload;
//! - [`clock_fact`]: one `Fact::Clock` (kind 14) per frame, the batch's
//!   latest input time (the HTTP layer's wall clock, so a replay stamps the
//!   same rows);
//! - [`meta_fact`]: a `Fact::Meta` op (kind 13) for a table the writer owns.
//!   Today the writer owns none of them yet (campaign votes, trust, watched
//!   keys and the hourly snapshots have no writer state); whoever adds that
//!   state logs its changes through this.
//!
//! **Reader side**: [`Projection::start`] runs the projector on its own
//! thread.  It follows the log up to the writer's applied (durable)
//! sequence number, resolves v2 ids to keys through the graph, commits in
//! transactions of `frames_per_tx` frames, and restarts from the file's
//! `applied_seq`.  It may lag: nothing waits for it, and an error is
//! retried after `retry`, except a hole in the log (a needed frame is gone),
//! which stops it until the projection is rebuilt.  [`Projection::reader`]
//! is the shared [`MetaReader`] the site and the API read.

use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};
use av2_model::{GraphRead, PosId};
use av2_projection::{FnResolver, LogTail, MetaReader, ProjError, Projector, key_from_graph};
use av2_rules::effects::NodeClosed;
use av2_store::Reader;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- writer

/// The fact of one closure (CAS-7.1): the `NODE_CLOSED` payload's fields
/// plus the proof and the provenance (CAS-4.2).
pub fn closure_fact(c: &NodeClosed, key: &dyn Fn(PosId) -> String) -> Fact {
    let prov = c.provenance.clone().unwrap_or_default();
    Fact::Closure(av2_facts::Closure {
        key: key(c.pos),
        status: c.status.v1().to_string(),
        closure: c.closure.v1().to_string(),
        proof: c.proof.v1().to_string(),
        source: c.source.v1().to_string(),
        task: prov.task,
        account: prov.account,
        engine_sha: prov.engine_sha,
        extra: c.extra.clone(),
    })
}

/// The frame's clock: `now` (Unix ms) of the batch, `None` when no input
/// carried a time.
pub fn clock_fact(now_ms: i64) -> Option<Fact> {
    (now_ms > 0).then_some(Fact::Clock(av2_facts::Clock { ms: now_ms }))
}

/// A meta op for a table the writer owns (`docs/projection.md` section 2).
pub fn meta_fact(at_ms: i64, op: MetaOp) -> Fact {
    Meta::new(at_ms, op).to_fact()
}

// ---------------------------------------------------------------- reader

#[derive(Clone, Debug)]
pub struct ProjectionConfig {
    /// `meta.sqlite`.
    pub meta: PathBuf,
    /// The store directory (its `log/`).
    pub store_dir: PathBuf,
    /// Where released segments go when the store is `Archive::FactsIn(dir)`;
    /// `None` = `<store>/archive`.
    pub archive_dir: Option<PathBuf>,
    /// Sleep when caught up.
    pub poll: Duration,
    /// Sleep after an error before retrying.
    pub retry: Duration,
    /// Frames per SQLite transaction.
    pub frames_per_tx: usize,
}

impl ProjectionConfig {
    pub fn new(meta: PathBuf, store_dir: PathBuf) -> ProjectionConfig {
        ProjectionConfig {
            meta,
            store_dir,
            archive_dir: None,
            poll: Duration::from_millis(250),
            retry: Duration::from_secs(5),
            frames_per_tx: 512,
        }
    }
}

/// What the projector thread has done (all counters since the start).
#[derive(Default)]
struct Status {
    applied: AtomicU64,
    writer: AtomicU64,
    frames: AtomicU64,
    facts: AtomicU64,
    errors: AtomicU64,
    catch_up_micros_max: AtomicU64,
    /// Stopped for good (a hole in the log): rebuild the projection.
    failed: AtomicBool,
    last_error: Mutex<Option<String>>,
}

/// A copy of the projector's status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectionStatus {
    /// Last frame in `meta.sqlite`.
    pub applied_seq: u64,
    /// The writer's applied sequence number at the last catch-up.
    pub writer_seq: u64,
    pub frames: u64,
    pub facts: u64,
    pub errors: u64,
    pub failed: bool,
    pub last_error: Option<String>,
}

impl ProjectionStatus {
    /// Frames the projection is behind the writer.
    pub fn lag(&self) -> u64 {
        self.writer_seq.saturating_sub(self.applied_seq)
    }
}

/// The projector thread and the shared reader.
pub struct Projection {
    reader: Arc<MetaReader>,
    status: Arc<Status>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Projection {
    /// Open (or create) `meta.sqlite` and start following the log of the
    /// store `graph` reads.  Errors opening the file are returned here;
    /// later errors go to the status and are retried.
    pub fn start(cfg: ProjectionConfig, graph: Reader) -> Result<Projection, ProjError> {
        let g = graph.clone();
        let resolver = FnResolver(move |id| g.read(|v| key_from_graph(v as &dyn GraphRead, id)));
        let mut projector = Projector::open(&cfg.meta, Box::new(resolver))?;
        let reader = Arc::new(MetaReader::open(&cfg.meta)?);
        let status = Arc::new(Status::default());
        status.applied.store(projector.applied_seq(), Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (status.clone(), stop.clone());
        let handle = std::thread::Builder::new().name("av2-projector".into()).spawn(move || {
            let tail = || match &cfg.archive_dir {
                Some(a) => LogTail::with_archive(&cfg.store_dir, a),
                None => LogTail::new(&cfg.store_dir),
            };
            let mut t = tail();
            while !sp.load(Ordering::Relaxed) {
                let upto = graph.applied_seq();
                st.writer.store(upto, Ordering::Relaxed);
                let t0 = Instant::now();
                match projector.catch_up(&mut t, upto, cfg.frames_per_tx) {
                    Ok(c) => {
                        st.applied.store(c.last_seq, Ordering::Relaxed);
                        st.frames.fetch_add(c.frames, Ordering::Relaxed);
                        st.facts.fetch_add(c.facts, Ordering::Relaxed);
                        st.catch_up_micros_max.fetch_max(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
                        if c.frames == 0 {
                            std::thread::sleep(cfg.poll);
                        }
                    }
                    Err(e) => {
                        st.errors.fetch_add(1, Ordering::Relaxed);
                        let gap = matches!(e, ProjError::Tail(av2_projection::tail::TailError::Gap { .. }));
                        eprintln!("av2-projector: {e}{}", if gap { " (stopped)" } else { "" });
                        *st.last_error.lock().unwrap() = Some(e.to_string());
                        if gap {
                            st.failed.store(true, Ordering::Relaxed);
                            return;
                        }
                        // Start over from the file's checkpoint.
                        t = tail();
                        sleep_unless(&sp, cfg.retry);
                    }
                }
            }
        })?;
        Ok(Projection { reader, status, stop, handle: Some(handle) })
    }

    /// The shared reader of `meta.sqlite` (`av2_projection::query`).
    pub fn reader(&self) -> Arc<MetaReader> {
        self.reader.clone()
    }

    pub fn status(&self) -> ProjectionStatus {
        let s = &self.status;
        ProjectionStatus {
            applied_seq: s.applied.load(Ordering::Relaxed),
            writer_seq: s.writer.load(Ordering::Relaxed),
            frames: s.frames.load(Ordering::Relaxed),
            facts: s.facts.load(Ordering::Relaxed),
            errors: s.errors.load(Ordering::Relaxed),
            failed: s.failed.load(Ordering::Relaxed),
            last_error: s.last_error.lock().unwrap().clone(),
        }
    }

    /// Wait until the projection has applied frame `seq` (tests, tools).
    pub fn wait_for(&self, seq: u64, timeout: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if self.status.applied.load(Ordering::Relaxed) >= seq {
                return true;
            }
            if self.status.failed.load(Ordering::Relaxed) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Prometheus text of the projector (appended to `/metrics`).
    pub fn metrics_text(&self) -> String {
        let s = self.status();
        let max = self.status.catch_up_micros_max.load(Ordering::Relaxed) as f64 / 1e6;
        format!(
            "# HELP av2_projection_applied_seq Last log frame in meta.sqlite.\n# TYPE av2_projection_applied_seq gauge\nav2_projection_applied_seq {}\n\
             # HELP av2_projection_lag_frames Frames the projection is behind the writer.\n# TYPE av2_projection_lag_frames gauge\nav2_projection_lag_frames {}\n\
             # HELP av2_projection_frames_total Frames projected since start.\n# TYPE av2_projection_frames_total counter\nav2_projection_frames_total {}\n\
             # HELP av2_projection_facts_total Facts projected since start.\n# TYPE av2_projection_facts_total counter\nav2_projection_facts_total {}\n\
             # HELP av2_projection_errors_total Catch-ups that failed (retried).\n# TYPE av2_projection_errors_total counter\nav2_projection_errors_total {}\n\
             # HELP av2_projection_failed 1 when the projector stopped (a hole in the log): rebuild.\n# TYPE av2_projection_failed gauge\nav2_projection_failed {}\n\
             # HELP av2_projection_catch_up_seconds_max Longest catch-up since start.\n# TYPE av2_projection_catch_up_seconds_max gauge\nav2_projection_catch_up_seconds_max {max}\n",
            s.applied_seq,
            s.lag(),
            s.frames,
            s.facts,
            s.errors,
            s.failed as u8
        )
    }
}

fn sleep_unless(stop: &AtomicBool, d: Duration) {
    let t0 = Instant::now();
    while t0.elapsed() < d && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50).min(d));
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use av2_model::{Closure, Proof, Status};
    use av2_rules::effects::{ClosureSource, Provenance};

    #[test]
    fn a_closure_carries_proof_and_provenance() {
        let c = NodeClosed {
            pos: PosId(3),
            status: Status::WhiteWin,
            closure: Closure::MatePv,
            proof: Proof::AndOr,
            source: ClosureSource::User,
            provenance: Some(Provenance::clean(Some(9), "alice", "abc")),
            extra: vec![("dtz".into(), serde_json::json!(4))],
        };
        let Fact::Closure(f) = closure_fact(&c, &|p: PosId| format!("k{}", p.0)) else { panic!() };
        assert_eq!((f.key.as_str(), f.status.as_str(), f.closure.as_str(), f.proof.as_str()), ("k3", "WHITE_WIN", "MATE_PV", "ANDOR"));
        assert_eq!((f.source.as_str(), f.task, f.account.as_str(), f.engine_sha.as_str()), ("USER", Some(9), "alice", "abc"));
        assert_eq!(f.extra, c.extra);
        assert_eq!(clock_fact(0), None);
        assert_eq!(clock_fact(5), Some(Fact::Clock(av2_facts::Clock { ms: 5 })));
    }
}
