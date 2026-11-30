//! The hand-off from an accepted submit to the landing pipeline.
//!
//! v1: `api_submit` claims the task and enqueues an `IngestJob` in one
//! transaction; `process_ingest_queue` applies it later (mate proofs,
//! expansion, edges, the climbs).  v2: the submit is one writer input
//! (`av2_queue::Input::Submit`); the queue's answer `SubmitOut::Accepted`
//! carries the `Claim` (v1's job payload plus the task context `apply_job`
//! reads).  The HTTP layer then hands an [`AcceptedSearch`] to a
//! [`Landings`] implementation and answers the worker at once, as v1 does
//! (`{"queued": true, "ingest_job": N, ...}`).
//!
//! **Where the payload lives.**  The submit's queue fact (`Fact::Queue`, kind
//! 11) holds the whole `SubmitReq`: the validated `lines` text exactly as
//! received, nodes, elapsed, `tb_wdl`/`tb_dtz`, `restricted`, the engine and
//! net shas, machine and account.  It is durable when the worker gets its
//! 200, so the raw payload is recorded as a fact before anything is landed.
//! A landing implementation that crashes or restarts recovers the
//! unlanded claims from the log (`crate::recovery::PendingLandings`): every
//! `landing_accepted.v1` fact of an accepted submit, minus the tasks with a
//! later `SEARCH_LANDED` or `LANDING_FAILED`; `av2-server` re-lands them
//! before the API serves again.
//!
//! **What plugs in here.**  The stage (a) agent (`landing`) implements
//! [`Landings`]: prepare the landing off the writer (mate proofs, TB checks,
//! the expansion, the showcase), then submit `PipelineInput::Landing` to the
//! service.  Until it lands, [`RecordOnly`] keeps the accepted claims in
//! memory (bounded) for inspection and lands nothing.

use av2_queue::{Claim, Ms};
use std::collections::VecDeque;
use std::sync::Mutex;

/// An accepted search, ready to be prepared and landed.
#[derive(Clone, Debug, PartialEq)]
pub struct AcceptedSearch {
    /// The number the worker was told (`ingest_job`): the task id, unique
    /// per accepted submit (a task is COMPLETED once).
    pub job: u64,
    /// The commit that made the claim durable.
    pub seq: u64,
    /// When the HTTP layer received the submit.
    pub received: Ms,
    /// The position's canonical FEN.
    pub fen: String,
    pub claim: Claim,
}

/// Where accepted searches go.  Called from the HTTP layer's threads after
/// the claim is durable; must not block for long (queue the work).
pub trait Landings: Send + Sync {
    fn accepted(&self, search: AcceptedSearch);
}

/// The placeholder until stage (a)'s landing pipeline plugs in: keeps the
/// last `cap` accepted searches, lands nothing (the payload is already in
/// the log, see the module notes).
pub struct RecordOnly {
    cap: usize,
    kept: Mutex<VecDeque<AcceptedSearch>>,
    total: std::sync::atomic::AtomicU64,
}

impl RecordOnly {
    pub fn new(cap: usize) -> RecordOnly {
        RecordOnly { cap, kept: Mutex::new(VecDeque::new()), total: Default::default() }
    }

    pub fn total(&self) -> u64 {
        self.total.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn recent(&self) -> Vec<AcceptedSearch> {
        self.kept.lock().map(|k| k.iter().cloned().collect()).unwrap_or_default()
    }
}

impl Landings for RecordOnly {
    fn accepted(&self, search: AcceptedSearch) {
        self.total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut k) = self.kept.lock() {
            if k.len() >= self.cap {
                k.pop_front();
            }
            k.push_back(search);
        }
    }
}

/// A channel-backed hand-off: the landing pipeline reads the receiver on its
/// own threads.
pub struct ChannelLandings(pub Mutex<std::sync::mpsc::Sender<AcceptedSearch>>);

impl Landings for ChannelLandings {
    fn accepted(&self, search: AcceptedSearch) {
        if let Ok(tx) = self.0.lock() {
            let _ = tx.send(search);
        }
    }
}

/// Lands accepted searches through `crate::landing::Lander` on background
/// threads (prepare outside the writer, then one `PipelineInput::Search`).
/// A claim that cannot be prepared or that the rules refuse is logged as
/// `LANDING_FAILED` (`Lander::land_or_fail`); one whose writer stopped first
/// stays pending in the log and the next start re-lands it
/// (`Lander::recover`).
pub struct LanderLandings {
    tx: Mutex<std::sync::mpsc::Sender<AcceptedSearch>>,
    pub landed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub failed: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl LanderLandings {
    pub fn start(svc: std::sync::Arc<super::Svc>, lander: crate::landing::Lander, threads: usize) -> LanderLandings {
        use std::sync::atomic::Ordering;
        let (tx, rx) = std::sync::mpsc::channel::<AcceptedSearch>();
        let rx = std::sync::Arc::new(Mutex::new(rx));
        let weak = std::sync::Arc::downgrade(&svc);
        drop(svc);
        let landed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        for i in 0..threads.max(1) {
            let (rx, weak, lander, landed, failed) = (rx.clone(), weak.clone(), lander.clone(), landed.clone(), failed.clone());
            let _ = std::thread::Builder::new().name(format!("av2-land-{i}")).spawn(move || {
                loop {
                    let next = rx.lock().map(|r| r.recv());
                    let Ok(Ok(s)) = next else { return };
                    let Some(svc) = weak.upgrade() else { return };
                    match lander.land_or_fail(&svc, &s.claim, s.received) {
                        Ok(_) => {
                            landed.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            eprintln!("av2-api: landing of task {} failed: {e}", s.job);
                        }
                    }
                }
            });
        }
        LanderLandings { tx: Mutex::new(tx), landed, failed }
    }
}

impl Landings for LanderLandings {
    fn accepted(&self, search: AcceptedSearch) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(search);
        }
    }
}
