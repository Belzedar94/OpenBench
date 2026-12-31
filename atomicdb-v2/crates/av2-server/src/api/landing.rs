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

    /// Searches handed over and not settled yet (landed, failed, or left
    /// pending by a stopped writer).  The shutdown drain waits for 0.
    fn outstanding(&self) -> u64 {
        0
    }

    /// The frame ([`AcceptedSearch::seq`]) of the first of them in the log
    /// and when it was received: every search before that frame is in the
    /// tree.  0 for one from before a restart.
    fn oldest(&self) -> Option<(u64, Ms)> {
        None
    }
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

/// The shutdown drain of the worker submits (4-Dec-2026: a deploy's SIGTERM
/// killed the process with accepted results still in the landers' channel).
///
/// `api/submit` holds a [`SubmitPass`] from before its writer input until
/// the accepted search is handed to [`Landings::accepted`]; once
/// [`begin`](Drain::begin) is called no new pass is given (the worker gets
/// a 503 and retries the same result after the restart).  [`wait`](Drain::wait)
/// then waits for the passes in flight and for every handed-over search to
/// settle.  The pass count and the flag are both `SeqCst`, so a submit either
/// sees the flag or is counted before the drain reads the count.
///
/// [`DRAIN_SECS`] bounds the wait: the unit's `TimeoutStopSec=60`
/// (deploy/systemd/atomicdb-v2.service) SIGKILLs a process still running
/// after 60 s.
///
/// The passes also say what [`Landings::oldest`] cannot know yet: a search
/// that the log has and that nobody handed over ([`Drain::oldest`]).
#[derive(Default)]
pub struct Drain {
    stopping: std::sync::atomic::AtomicBool,
    submits: std::sync::atomic::AtomicU64,
    passes: std::sync::atomic::AtomicU64,
    held: Mutex<std::collections::BTreeSet<(u64, u64, Ms)>>,
}

/// The default bound of the shutdown drain (`--drain-secs`).  A landing is
/// prepared in milliseconds and committed in one group commit (~16 ms
/// fsync), so the channel empties in well under a second at production's
/// rate (~5 results/s); 20 s covers a slow mate proof or a checkpoint in
/// the way and still leaves 40 s of the unit's 60 s `TimeoutStopSec` for
/// the exit.  Whatever is left at the deadline is re-landed at the next
/// start.
pub const DRAIN_SECS: u64 = 20;

/// A submit allowed in before the drain began (counted until dropped).
pub struct SubmitPass<'a>(&'a Drain, (u64, u64, Ms));

impl Drop for SubmitPass<'_> {
    fn drop(&mut self) {
        self.0.held().remove(&self.1);
        self.0.submits.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What [`Drain::wait`] saw when it returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainReport {
    /// Every submit in flight finished and every search settled.
    pub drained: bool,
    /// Submits still between their writer input and the hand-off.
    pub submits: u64,
    /// Searches handed over and not settled.
    pub outstanding: u64,
    pub elapsed: std::time::Duration,
}

impl Drain {
    fn held(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<(u64, u64, Ms)>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first frame a submit in flight can have, and when it came in.
    /// Read it before [`Landings::oldest`]: a search goes from here to there.
    pub fn oldest(&self) -> Option<(u64, Ms)> {
        self.held().first().map(|p| (p.0, p.2))
    }

    /// A pass for one submit, or `None` once the drain began.  `frame`: the
    /// first one the submit can have, after the last one of the store.
    pub fn enter(&self, frame: u64, now: Ms) -> Option<SubmitPass<'_>> {
        use std::sync::atomic::Ordering::SeqCst;
        self.submits.fetch_add(1, SeqCst);
        let pass = SubmitPass(self, (frame, self.passes.fetch_add(1, SeqCst), now));
        self.held().insert(pass.1);
        if self.stopping.load(SeqCst) {
            return None;
        }
        Some(pass)
    }

    /// Stop giving passes.
    pub fn begin(&self) {
        self.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// [`begin`](Self::begin), then wait until no submit is in flight and
    /// `landings` has settled everything, for at most `deadline`.  What is
    /// left at the deadline is still durable as accepted and re-landed by
    /// the next start (`recovery::PendingLandings`).
    pub fn wait(&self, landings: &dyn Landings, deadline: std::time::Duration) -> DrainReport {
        use std::sync::atomic::Ordering::SeqCst;
        self.begin();
        let t = std::time::Instant::now();
        loop {
            // Submits first: a submit in flight may still hand a search over.
            let submits = self.submits.load(SeqCst);
            let outstanding = landings.outstanding();
            let drained = submits == 0 && outstanding == 0;
            if drained || t.elapsed() >= deadline {
                return DrainReport { drained, submits, outstanding, elapsed: t.elapsed() };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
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
    /// Handed over and not settled (queued in the channel or being landed),
    /// by the frame, the task and the time received.
    outstanding: std::sync::Arc<Outstanding>,
}

#[derive(Default)]
struct Outstanding(Mutex<std::collections::BTreeSet<(u64, u64, Ms)>>);

impl Outstanding {
    fn set(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<(u64, u64, Ms)>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Told the position of every search that landed; must not block.
pub type Landed = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

impl LanderLandings {
    pub fn start(svc: std::sync::Arc<super::Svc>, lander: crate::landing::Lander, threads: usize) -> LanderLandings {
        Self::start_and_tell(svc, lander, threads, None)
    }

    pub fn start_and_tell(
        svc: std::sync::Arc<super::Svc>,
        lander: crate::landing::Lander,
        threads: usize,
        tell: Option<Landed>,
    ) -> LanderLandings {
        use std::sync::atomic::Ordering;
        let (tx, rx) = std::sync::mpsc::channel::<AcceptedSearch>();
        let rx = std::sync::Arc::new(Mutex::new(rx));
        let weak = std::sync::Arc::downgrade(&svc);
        drop(svc);
        let landed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let outstanding = std::sync::Arc::new(Outstanding::default());
        for i in 0..threads.max(1) {
            let (rx, weak, lander, landed, failed, outstanding, tell) =
                (rx.clone(), weak.clone(), lander.clone(), landed.clone(), failed.clone(), outstanding.clone(), tell.clone());
            let _ = std::thread::Builder::new().name(format!("av2-land-{i}")).spawn(move || {
                loop {
                    let next = rx.lock().map(|r| r.recv());
                    let Ok(Ok(s)) = next else { return };
                    let Some(svc) = weak.upgrade() else { return };
                    match lander.land_or_fail(&svc, &s.claim, s.received) {
                        Ok(_) => {
                            landed.fetch_add(1, Ordering::Relaxed);
                            if let Some(tell) = &tell {
                                tell(s.claim.pos);
                            }
                        }
                        Err(e) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            eprintln!("av2-api: landing of task {} failed: {e}", s.job);
                        }
                    }
                    outstanding.set().remove(&(s.seq, s.job, s.received));
                }
            });
        }
        LanderLandings { tx: Mutex::new(tx), landed, failed, outstanding }
    }
}

impl Landings for LanderLandings {
    fn accepted(&self, search: AcceptedSearch) {
        if let Ok(tx) = self.tx.lock() {
            // Counted before the send, so a drain never sees 0 while a
            // search sits in the channel.
            let mark = (search.seq, search.job, search.received);
            self.outstanding.set().insert(mark);
            if tx.send(search).is_err() {
                self.outstanding.set().remove(&mark);
            }
        }
    }

    fn outstanding(&self) -> u64 {
        self.outstanding.set().len() as u64
    }

    fn oldest(&self) -> Option<(u64, Ms)> {
        self.outstanding.set().first().map(|m| (m.0, m.2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    /// Landings whose outstanding count the test sets.
    #[derive(Default)]
    struct Counted(AtomicU64);

    impl Landings for Counted {
        fn accepted(&self, _: AcceptedSearch) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn outstanding(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn the_drain_refuses_new_submits_and_waits_for_the_accepted_ones() {
        let drain = Arc::new(Drain::default());
        let landings = Arc::new(Counted::default());
        // A submit in flight: its pass is held across the drain's start.
        let pass = drain.enter(8, 80).expect("before the drain, a pass");
        let later = drain.enter(9, 70).unwrap();
        assert_eq!(drain.oldest(), Some((8, 80)));
        drop(later);
        let (d, l) = (drain.clone(), landings.clone());
        let waiter = std::thread::spawn(move || d.wait(&*l, Duration::from_secs(30)));
        while !drain.stopping() {
            std::thread::yield_now();
        }
        assert!(drain.enter(9, 90).is_none(), "no pass once the drain began");
        assert_eq!(drain.oldest(), Some((8, 80)), "the refused one left nothing");
        // The submit hands its search over, then lets its pass go; the
        // landing settles a little later.
        landings.0.fetch_add(1, Ordering::SeqCst);
        drop(pass);
        assert_eq!(drain.oldest(), None);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "a handed-over search is waited for");
        landings.0.fetch_sub(1, Ordering::SeqCst);
        let r = waiter.join().unwrap();
        assert!(r.drained, "{r:?}");
        assert_eq!((r.submits, r.outstanding), (0, 0));
    }

    #[test]
    fn the_drain_gives_up_at_its_deadline() {
        let drain = Drain::default();
        let landings = Counted::default();
        landings.0.store(3, Ordering::SeqCst);
        let r = drain.wait(&landings, Duration::from_millis(30));
        assert!(!r.drained);
        assert_eq!(r.outstanding, 3);
        assert!(r.elapsed >= Duration::from_millis(30));
    }
}
