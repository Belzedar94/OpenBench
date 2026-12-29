//! The writer's batch pipeline with the real rules: replaces `stub.rs`.
//!
//! For each batch the single writer calls [`PipelineRules`] (an
//! `av2_rules::Rules`), which, input by input and in order:
//!
//! 1. **lands a prepared search** ([`PreparedLanding`], what stage (a)'s
//!    preparers hand over: the position, its legal moves with the child keys,
//!    FENs and born-terminal statuses, the search's numbers): the expansion
//!    (EXP-1.1, children born closed when terminal, POS-2.1), visits and
//!    nodes (EXP-2.2), own eval and best move (EXP-2.6);
//! 2. **climbs** (spec section 2.3): the status cascade then the backed
//!    ascent (`av2_rules::climb`) with v1's loop rules (`V1Loops`), the
//!    purchases answered by the queue's quality arm (`QualityBuyer`), the
//!    proof-refresh calls collected (`ProofCalls`);
//! 3. **applies the queue's side** of the landing in the same batch: every
//!    closure absorbs the position's PENDING tasks (CAS-7.1,
//!    `Input::PositionClosed`), the landing absorbs the requests it covers
//!    (EXP-5.2, `Input::Landed`), and the purchases; each queue change is a
//!    `queue.v1` fact of the frame, so recovery rebuilds the queue from the
//!    log;
//! 4. or applies a **queue input** (lease, submit, request...) as it is.
//!
//! The rules' events (guards, purchases) go into the frame as `Opaque`
//! facts, every closure as a `Closure` fact (kind 12, `projection.rs`), and
//! the frame gets its `Clock` (kind 14): what the relational projection
//! reads.  After the frame is durable and applied (the store's epoch
//! publishes it to readers), the writer calls [`Rules::after_commit`]: the
//! batch's proof calls are replayed on the committed view
//! (`av2_proof::Proofs::after_batch`, PN-8.2), under the write lock of the
//! [`SharedProofs`] that readers (the selector, the pages) share: the second
//! publication of the batch.
//!
//! What stage (a) adds and this does not (the stage-(a) agent's port): the
//! lines of a pass (showcase arbitration, claims, mate-line closures, trust,
//! tablebases).  A [`PreparedLanding`] carries the pass's verdict on its own
//! eval and best move instead.
//!
//! A failed batch: `apply` mutates the queue as it goes, like v1's
//! transaction does its rows, but there is no rollback of the in-memory
//! queue; a batch the rules reject leaves the queue ahead of the store, and
//! the writer should restart (the queue is rebuilt from its snapshot and the
//! log).  Rules errors are graph errors (capacity, I/O), not bad inputs:
//! bad inputs are rejected before anything is changed.

use av2_facts::Fact;
use av2_facts::meta::{Meta, MetaOp};
use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED, F_REACHABLE, NO_SLACK};
use av2_model::{Closure, Core, Edge, Fingerprint, GraphRead, GraphWrite, Move, PosId, Proof, Rng, Status};
use av2_proof::{Campaign, Proofs, RefreshConfig, SharedProofs};
use av2_queue::{GraphEnv, NoRefill, QueueState};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, ClosureSource, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::proofs::ProofCalls;
use av2_rules::{Rules, RulesError};
use std::collections::VecDeque;
use std::sync::{Arc, RwLock};

/// Milliseconds since the epoch (the queue's clock unit), carried by inputs.
pub type Ms = av2_queue::Ms;

/// One legal move of a landed position, prepared.
#[derive(Clone, Debug)]
pub struct PreparedChild {
    pub mv: Move,
    pub fp: Fingerprint,
    pub fen: Option<String>,
    /// `logic.terminal_status(child)` when the child is terminal.
    pub terminal: Option<Status>,
}

/// A search result as the preparers hand it to the writer.
#[derive(Clone, Debug)]
pub struct PreparedLanding {
    pub pos: PosId,
    /// Every legal move (empty when the position is already expanded).
    pub children: Vec<PreparedChild>,
    pub eval_cp: Option<i16>,
    pub best_move: Move,
    /// Nodes the worker searched (EXP-2.2).
    pub nodes: u64,
    /// The task it answers, and the arbiter budget (EXP-5.1).
    pub task: Option<u64>,
    pub arbiter: u64,
    pub now: Ms,
    /// The showcase as v1 stores it (`last_analysis` JSON), when the pass
    /// takes it.
    pub analysis: Option<Vec<u8>>,
    /// The search fact to log (the system of record of the landing).
    pub fact: Option<Box<av2_facts::SearchLanded>>,
}

#[derive(Clone, Debug)]
pub enum PipelineInput {
    /// A stand-in landing (benchmarks of the climb): expansion, visits,
    /// nodes, own eval; no lines.
    Landing(Box<PreparedLanding>),
    /// A search as stage (a)'s preparers hand it over (`av2-landing`, see
    /// `landing.rs`): the real landing, lines, claims and mate lines.
    Search(Box<av2_landing::PreparedLanding>),
    /// A click or a page view that writes (POS-3).
    Door(Box<crate::landing::Door>),
    Queue(Box<av2_queue::Input>),
    /// A write door of the public API (`door.rs`): seed + request, ...
    Api(Box<crate::door::DoorInput>),
    /// A people-side change (`people.rs`): notices seen, settings, names,
    /// votes, flags, campaigns, trust, watched keys, snapshots.
    People(Box<crate::people::PeopleInput>),
    /// A solver submission (SOL-2.1): the queue's `SolveSubmit`, then, for a
    /// COMPLETED one only, the tree half (`apply_solve_result`) under the
    /// `SOLVE` attribution.  The verification ran before the writer.
    Solve(Box<SolveSubmission>),
    /// A claim the queue accepted that cannot be prepared (v1: the
    /// `IngestJob` ends FAILED): logged, so that recovery does not retry it.
    LandingFailed {
        now: Ms,
        task: u64,
        pos: PosId,
        error: String,
    },
    /// v1's structure as the follower copies it in hybrid mode (positions and
    /// edges, `mirror::MirrorRules`): values come from the landings.
    Mirror(Box<crate::mirror::MirrorInput>),
    /// Facts to log as they are, changing nothing (the v1 follower: the jobs
    /// it read, v1's events, its cursor; `av2-follow`).
    Facts(Vec<Fact>),
    /// A climb v1 still owed when the archive the store was loaded from was
    /// taken: one `PropagationSeed` row (Q-4.1), its landing already applied
    /// in the archive, its ancestors not yet (`crate::seeds`).
    Climb(Box<DeferredClimb>),
    /// The one-off v1 reconcile of the follow window (`crate::reconcile`):
    /// v1's frozen rows onto positions v2 has not written since the cut-over,
    /// then the climb from them.
    Reconcile(Box<crate::reconcile::ReconcileInput>),
    /// The one-off v1 ladder backfill (`crate::ladder_backfill`): v1's
    /// COMPLETED task rows folded into the ext ladder (Q-6.2) the pgdump
    /// load left empty.
    Ladder(Box<crate::ladder_backfill::LadderInput>),
    /// Records whose eval the new net gave (`crate::new_net`).
    NewNet(Vec<crate::new_net::Mark>),
    /// Benchmarks: a landing prepared inside the batch, on an unexpanded open
    /// position chosen from the seed, with 20 to 38 children of random FENs
    /// and evals (the store benchmark's write shape) and a real climb.
    Synthetic {
        seed: u64,
        now: Ms,
    },
    /// A scheduled maintenance job's write (`maintenance`): a backed
    /// ascent, a reachability batch, a mate regrade, its receipt.
    Maint(Box<crate::maintenance::MaintInput>),
}

/// One v1 `PropagationSeed` (Q-4.1) mapped to v2 ids: the landing's lists
/// as `Landing.from_payload` reads them (Q-4.8: `closed`, `others`,
/// `parents`, `audience`; the stored `cascade`/`backed` lists are ignored and
/// recomputed), and its closure source.
#[derive(Clone, Debug)]
pub struct DeferredClimb {
    pub now: Ms,
    pub landing: av2_landing::Landing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PipelineOutput {
    Landed(LandingSummary),
    /// A search landed (or was skipped, EXP-2.7).
    Searched(SearchSummary),
    /// A door ran.
    Door(DoorSummary),
    /// MPV-6: the Verify-PV walk's receipt.
    Verified(av2_landing::verify::VerifyOutcome),
    /// EXP-2.7: the position was closed when the landing came.
    AlreadyClosed,
    Queue(av2_queue::Output),
    Api(Box<crate::door::DoorOutput>),
    People(crate::people::PeopleOutput),
    /// A COMPLETED solver submission and what its tree half did.
    Solved {
        queue: av2_queue::Output,
        summary: av2_closure::solve::SolveSummary,
    },
    /// `LandingFailed` or `Facts` logged.
    Done,
    /// What a hybrid-mode structure copy did.
    Mirrored(crate::mirror::MirrorOutput),
    /// What a maintenance input did.
    Maint(crate::maintenance::MaintOutput),
    /// What a v1 reconcile batch did.
    Reconciled(crate::reconcile::ReconcileOutput),
    /// What a v1 ladder backfill batch did.
    Laddered(crate::ladder_backfill::LadderOutput),
    NewNet(u64),
}

/// A solver submission as the submit door hands it to the writer.
#[derive(Clone, Debug)]
pub struct SolveSubmission {
    pub req: av2_queue::SolveSubmitReq,
    /// `av2_prepare::verdict::prepare_solve`'s verification.
    pub verification: av2_closure::solve::Verification,
    pub certificate_bytes: usize,
    pub budget_stage: serde_json::Value,
    pub verify_seconds: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandingSummary {
    pub pos: PosId,
    pub created: usize,
    pub closed: usize,
    pub cascade_writes: usize,
    pub backed_writes: u64,
    pub bought: u64,
    pub absorbed: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchSummary {
    pub pos: PosId,
    /// v1's `IngestJob.summary`: `closed_children`, `revoked`, `certified`,
    /// `absorbed`, or `skipped` / `tb_rejected`.
    pub summary: serde_json::Value,
    pub created: usize,
    pub closed: usize,
    pub cascade_writes: usize,
    pub backed_writes: u64,
    pub bought: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoorSummary {
    pub pos: Option<PosId>,
    pub created: bool,
    pub edges: usize,
    pub closed: usize,
}

pub struct PipelineRules {
    pub cfg: RulesConfig,
    pub loops: V1Loops,
    pub queue: QueueState,
    pub proofs: SharedProofs,
    /// The proof calls of each batch computed and not yet committed, oldest
    /// first, with the batch's logical time.
    /// Per uncommitted batch: its proof calls, its time, and the positions
    /// whose display-only entropy inputs it changed (`entropy_touch`), and
    /// the searches the bell tells about.
    pending: VecDeque<(Vec<Vec<PosId>>, Ms, Vec<PosId>, Vec<crate::bell::Finished>)>,
    /// The searches of the batch being computed, for the bell.
    finished: Vec<crate::bell::Finished>,
    /// Where the pages show other evals than the stored ones: who tells what
    /// a search changed (`bell.rs`).  Without it the writer does.
    pub bell: Option<Arc<crate::bell::Bell>>,
    /// Called after each commit with the queue and the batch's sequence
    /// number: how the website gets its read copy of the queue (av2-web,
    /// `docs/web.md` `Running inside av2-server`).  Outside the batch:
    /// it changes nothing the rules decide.
    pub publish: Option<QueuePublisher>,
    /// The server's tables (TB-2.4 re-checks, MPV-5.4 ends of TB lines).
    pub tables: Option<Arc<av2_prepare::tb::ServerTables>>,
    /// The writer-owned people tables (`people.rs`), shared with readers.
    pub people: crate::people::SharedPeople,
    /// CLM-4.1: the pending claims of untrusted accounts (writer state; its
    /// changes are the projection's `claim_stored` / `claim_refuted` ops, see
    /// `claim_facts` and `recovery::replay_claim_book`).
    pub claim_book: av2_closure::claims::ClaimBook,
    /// The queue's selector (PRI-4.3/4.4, v1 `ATOMICDB_SELECTOR=pn`): when on,
    /// the lease's refill (Q-2) and `Input::Pool` mint through `PnSelector`
    /// over the proof tables (`ProofDescent`); off, nothing is minted
    /// (`NoRefill`, tests).  The production writer turns it on
    /// (`av2-server`, `--no-selector` to turn it off).
    pub selector: bool,
    /// v1's stored priorities (`<store>/v1prio.col`): the AUTO/FILL lease
    /// order and the tombstones the queue reads through `GraphEnv`.
    pub v1prio: Option<Arc<av2_queue::V1Priority>>,
    /// The background startup rebuild of the proof tables (`proof_rebuild`).
    pub rebuild: Option<crate::proof_rebuild::SharedRebuild>,
    /// The "improve distance" request (owner, 1-Dec-2026): a user may ask for
    /// a search of a measured win so a shorter proven line replaces its
    /// distance.  Off by default (`av2-server --improve-distance`); off, a
    /// request's `improve` is dropped before the queue sees it.
    pub improve_distance: bool,
    /// The write depth threshold of the landings (`av2_landing::is_shallow`,
    /// owner, 6-Dec-2026): a line searched to fewer plies writes no value.
    /// `av2-server --min-line-depth N` / `AV2_MIN_LINE_DEPTH`; 0 turns it off.
    pub min_line_depth: u32,
    /// The losing side's own mate closes the position (`LandEnv::own_mate`,
    /// the 17-Dec-2026 poll); `AV2_LOSER_OWN_MATE=0` turns it off.
    pub own_mate: bool,
    /// What the written lines added since the start (`/metrics`).
    pub line_counts: Arc<LineCounts>,
    /// Which accounts ask from the same connection (`AV2_CONNECTION_PART=1`).
    pub connections: Option<crate::connections::Connections>,
}

/// Counters of `av2_landing::line`.
#[derive(Debug, Default)]
pub struct LineCounts {
    pub lines: std::sync::atomic::AtomicU64,
    pub created: std::sync::atomic::AtomicU64,
    pub valued: std::sync::atomic::AtomicU64,
}

impl LineCounts {
    pub fn metrics_text(&self) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let row = |name: &str, v: &std::sync::atomic::AtomicU64| {
            format!("# TYPE av2_line_{name}_total counter\nav2_line_{name}_total {}\n", v.load(Relaxed))
        };
        row("searches", &self.lines) + &row("positions_created", &self.created) + &row("positions_valued", &self.valued)
    }
}

/// v1's `root-white-win` ProofCampaign root (`atomicdb_proofcampaign.root_id`):
/// the start position's key.
pub const START_KEY: &str = "b1791d7fc9ae3d38966568c257ffb3a02cbf8394cdb4805bc70f64fc3c0b6879";

/// The id of the start position, the default campaign's root.  It is not
/// always id 0: `av2-load` gives id 0 to the start position only when it has
/// no parent, and production's has four (30-Nov), so id 0 is another orphan.
/// `PosId(0)` only for a graph without the start position (tests, benches).
pub fn start_root(g: &dyn GraphRead) -> PosId {
    crate::people::position_of(g, START_KEY).unwrap_or(PosId(0))
}

/// See `PipelineRules::publish`.
pub type QueuePublisher = Box<dyn FnMut(&QueueState, u64) + Send>;

impl PipelineRules {
    pub fn new(cfg: RulesConfig, queue: QueueState, proofs: SharedProofs) -> PipelineRules {
        PipelineRules {
            cfg,
            loops: V1Loops::default(),
            queue,
            proofs,
            pending: VecDeque::new(),
            finished: Vec::new(),
            bell: None,
            publish: None,
            tables: None,
            people: Default::default(),
            claim_book: av2_closure::claims::ClaimBook::new(),
            selector: false,
            v1prio: None,
            rebuild: None,
            improve_distance: false,
            min_line_depth: av2_landing::apply::DEFAULT_MIN_LINE_DEPTH,
            own_mate: true,
            line_counts: Default::default(),
            connections: None,
        }
    }

    /// The default campaign on `root` (the start position), gate-off stored
    /// numbers, an empty queue.
    pub fn with_defaults(root: PosId) -> PipelineRules {
        let proofs = Arc::new(RwLock::new(Proofs::new(vec![Campaign::default_for(1, root)], proof_config())));
        PipelineRules::new(RulesConfig::default(), QueueState::new(av2_queue::QueueConfig::default()), proofs)
    }
}

/// The proof numbers' configuration: `AV2_PN_LOOPS=exact` prices the moves
/// that come back to a position as `av2_proof::exact` does.
fn proof_config() -> RefreshConfig {
    let exact = std::env::var("AV2_PN_LOOPS").is_ok_and(|v| v.trim() == "exact");
    eprintln!("av2-server: proof numbers with the exact loop rule: {exact}");
    RefreshConfig { loops: if exact { av2_proof::refresh::LoopRule::Exact } else { Default::default() }, ..RefreshConfig::default() }
}

fn key_hex(g: &dyn GraphRead) -> impl Fn(PosId) -> String + '_ {
    move |id: PosId| g.fen(id).map(|f| av2_model::Key::of_canonical_fen(&f).to_hex()).unwrap_or_else(|| format!("id:{}", id.0))
}

/// EXP-1.1 (expansion) and EXP-2.2 / EXP-2.6 (the pass's numbers).
fn land(g: &mut dyn GraphWrite, l: &PreparedLanding) -> Result<usize, RulesError> {
    let mut created = 0;
    let mut core = g.core(l.pos);
    if !core.expanded() && !l.children.is_empty() {
        let reachable = core.flag(F_REACHABLE);
        let mut edges: Vec<Edge> = Vec::new();
        g.children(l.pos, &mut edges);
        for c in &l.children {
            let id = match g.lookup(&c.fp) {
                Some(id) => id,
                None => {
                    let mut cc = Core::default();
                    if c.fen.as_deref().and_then(|f| f.split(' ').nth(1)) == Some("b") {
                        cc.flags |= F_BLACK_TO_MOVE;
                    }
                    if let Some(s) = c.terminal {
                        // POS-2.1: born closed, no NODE_CLOSED event.
                        cc.set_status(s, Closure::Terminal, Proof::None);
                        cc.mate_in = 0;
                        cc.clock_slack = if s == Status::Draw { NO_SLACK } else { av2_rules::conv::CLOCK_SLACK_MAX };
                    }
                    created += 1;
                    g.create(c.fp, c.fen.as_deref(), cc)?
                }
            };
            if reachable {
                let mut cc = g.core(id);
                if !cc.flag(F_REACHABLE) {
                    cc.set_flag(F_REACHABLE, true);
                    g.put_core(id, cc)?;
                }
            }
            if !edges.iter().any(|e| e.mv == c.mv) {
                edges.push(Edge { child: id, mv: c.mv });
            }
        }
        g.set_children(l.pos, &edges)?;
        core = g.core(l.pos);
        core.set_flag(F_EXPANDED, true);
    }
    if !l.best_move.is_none() {
        core.best_move = l.best_move;
    }
    if let Some(e) = l.eval_cp {
        core.eval_cp = e;
    }
    g.put_core(l.pos, core)?;
    let mut ext = g.ext(l.pos).unwrap_or_default();
    ext.visits += 1;
    ext.nodes_invested += l.nodes;
    if let Some(a) = &l.analysis {
        ext.analysis = g.put_blob(a)?;
    }
    g.put_ext(l.pos, ext)?;
    Ok(created)
}

fn fen_pool() -> &'static [String] {
    static POOL: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let mut rng = Rng::new(0xFE11);
        (0..4096).map(|_| av2_store::testkit::random_fen(&mut rng)).collect()
    })
}

/// A synthetic prepared landing (benchmarks): `None` on an empty graph.
pub fn synthetic(g: &mut dyn GraphWrite, seed: u64, now: Ms) -> Result<PreparedLanding, RulesError> {
    let mut rng = Rng::new(seed);
    if g.is_empty() {
        let mut c = Core::default();
        c.set_flag(F_REACHABLE, true);
        g.create(av2_store::testkit::random_fp(&mut rng), Some(&fen_pool()[0]), c)?;
    }
    let n = g.len();
    let mut es = Vec::new();
    let mut p = PosId(rng.below(n));
    for _ in 0..64 {
        es.clear();
        g.children(p, &mut es);
        if es.is_empty() && g.core(p).is_open() {
            break;
        }
        p = PosId(rng.below(n));
    }
    let k = 20 + rng.below(19) as usize;
    let pool = fen_pool();
    let children = (0..k)
        .map(|i| PreparedChild {
            mv: Move::new((i / 8) as u8, (i % 8 + 16) as u8, 0),
            fp: av2_store::testkit::random_fp(&mut rng),
            fen: Some(pool[rng.below(pool.len() as u64) as usize].clone()),
            terminal: None,
        })
        .collect::<Vec<_>>();
    let best = children[rng.below(children.len() as u64) as usize].mv;
    // The store benchmark's sizes: a 1.2 kB showcase blob, a 1.3 kB search fact.
    let mut blob = vec![0u8; 1200];
    rng.fill(&mut blob);
    let fact = av2_facts::SearchLanded {
        task: seed,
        position: format!("{:x}", p.0),
        budget_nodes: 128_000_000,
        payload: av2_facts::RawJson(format!(
            "{{\"seed\":{seed},\"lines\":[{}]}}",
            "\"e2e4 e7e5 g1f3 b8c6\",".repeat(40).trim_end_matches(',')
        )),
        ..Default::default()
    };
    Ok(PreparedLanding {
        pos: p,
        children,
        eval_cp: Some(rng.below(600) as i16 - 300),
        best_move: best,
        nodes: 128_000_000,
        task: None,
        arbiter: 128_000_000,
        now,
        analysis: Some(blob),
        fact: Some(Box::new(fact)),
    })
}

/// The ladders the queue folded out of the rows it pruned (`Applied::ladder`),
/// into those positions' ext records before the next input: once the rows
/// are gone this is all `searched_budget` and `completed_max_budget` read
/// (the explorer's depth column, `only_if_missing`, the next rung).  The
/// queue seeds each ladder from the ext record, so storing it never shrinks.
fn store_ladders(g: &mut dyn GraphWrite, ladders: &[(u64, av2_queue::Ladder)]) {
    for (pos, l) in ladders {
        let id = PosId(*pos);
        let mut e = g.ext(id).unwrap_or_default();
        l.store_in(&mut e);
        if let Err(err) = g.put_ext(id, e) {
            eprintln!("queue: ladder of position {pos} not stored: {err}");
        }
    }
}

impl PipelineRules {
    pub(crate) fn queue_apply(&mut self, g: &mut dyn GraphWrite, input: &av2_queue::Input, facts: &mut Vec<Fact>) -> av2_queue::Output {
        let applied = self.queue_apply_raw(g, input);
        if !applied.deltas.is_empty() || !applied.events.is_empty() {
            facts.push(av2_queue::fact::record(input, &applied));
        }
        store_ladders(g, &applied.ladder);
        applied.output
    }

    /// Apply a queue input with the writer's environment: the graph, v1's
    /// stored priorities, the trusted accounts (their larger request cap),
    /// and (selector on) the pn selector as the refill.
    pub(crate) fn queue_apply_raw(&mut self, g: &dyn GraphRead, input: &av2_queue::Input) -> av2_queue::Applied {
        let prio = self.v1prio.clone();
        // A copy (a dozen names), so no people lock is held while the queue
        // runs.  The cap it decides lands in the deltas like any env read.
        let trusted = self.people.read().unwrap_or_else(|e| e.into_inner()).trusted.clone();
        let env = GraphEnv { graph: g, priority: prio.as_deref().map(|p| p as &dyn av2_queue::StoredPriority), trusted: Some(&trusted) };
        if !self.selector {
            return self.queue.apply(input, &env, &mut NoRefill);
        }
        let proofs = self.proofs.read().unwrap_or_else(|e| e.into_inner());
        // Campaign descent (v1 `ATOMICDB_CAMPAIGN_DESCENT`, default on): the
        // community campaigns, roots by key (`campaign_roots` keeps the
        // ACTIVE ones with an open root, weighted by votes).
        let community: Vec<av2_proof::descent::CommunityCampaign> = self
            .people
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .campaigns
            .iter()
            .filter_map(|(&id, c)| {
                let root = crate::people::position_of(g, &c.root)?;
                Some(av2_proof::descent::CommunityCampaign { id, root, active: c.state == "ACTIVE", votes: c.voters.len() as i64 })
            })
            .collect();
        let descent = av2_queue::ProofDescent::new(g, &proofs, &community);
        let mut sel = av2_queue::PnSelector { descent: &descent };
        self.queue.apply(input, &env, &mut sel)
    }

    fn landing(
        &mut self,
        g: &mut dyn GraphWrite,
        l: &PreparedLanding,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PipelineOutput, RulesError> {
        if l.pos.0 >= g.len() {
            return Err(RulesError::Rejected(format!("no position {}", l.pos)));
        }
        if !g.core(l.pos).is_open() {
            // EXP-2.7: nothing is written to the graph; the requests it covers are
            // still absorbed.  The search is still logged: the facts are the record
            // of every payload v2 accepted (v1 enqueues and applies this submit too:
            // task COMPLETED, credit, nodes), and the rollback replays them
            // (docs/ops.md 10).
            if let Some(f) = &l.fact {
                facts.push(Fact::SearchLanded((**f).clone()));
            }
            self.queue_apply(
                g,
                &av2_queue::Input::Landed { now: l.now, pos: l.pos.0, task: l.task, arbiter: l.arbiter, trusted: false },
                facts,
            );
            return Ok(PipelineOutput::AlreadyClosed);
        }
        let created = land(g, l)?;
        if let Some(f) = &l.fact {
            facts.push(Fact::SearchLanded((**f).clone()));
        }
        // EXP-6.1 (no line closed anything here): cascade from the position,
        // ascent from it and its parents.
        let mut backed = vec![l.pos];
        g.parents(l.pos, &mut backed);
        let mut rec = Recorder::default();
        let (report, purchases) = {
            let mut pc = ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(l.now);
            let mut z = BoardZeroing;
            let attribution = Attribution::default();
            let r = {
                let mut env = ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &attribution,
                };
                climb(g, &[l.pos], &backed, &mut env)?
            };
            pc.landing(l.pos);
            calls.extend(pc.calls);
            (r, buyer.finish_fact())
        };
        facts.extend(purchases);
        {
            let key = key_hex(g);
            for c in &rec.closed {
                facts.push(crate::projection::closure_fact(c, &key));
            }
            facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        }
        // CAS-7.1: every closure absorbs the position's PENDING tasks.
        let mut absorbed = self.closures(g, &rec, l.now, facts);
        // EXP-5.2: the landing absorbs the requests it covers.
        if let av2_queue::Output::Absorbed { count } = self.queue_apply(
            g,
            &av2_queue::Input::Landed { now: l.now, pos: l.pos.0, task: l.task, arbiter: l.arbiter, trusted: false },
            facts,
        ) {
            absorbed += count;
        }
        Ok(PipelineOutput::Landed(LandingSummary {
            pos: l.pos,
            created,
            closed: rec.closed.len(),
            cascade_writes: report.cascade.changed.len(),
            backed_writes: report.ascent.changed,
            bought: report.ascent.bought,
            absorbed,
        }))
    }
}

impl PipelineRules {
    /// Stage (b) from seed lists, with the closures and events it reports
    /// turned into facts and queue inputs.  Returns (cascade writes, backed
    /// writes, purchases, closures).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn climb_from(
        &mut self,
        g: &mut dyn GraphWrite,
        cascade: &[PosId],
        backed: &[PosId],
        attribution: &Attribution,
        landed: Option<PosId>,
        now: Ms,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<(usize, u64, u64, usize), RulesError> {
        let mut rec = Recorder::default();
        let (report, purchases) = {
            let mut pc = ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let r = {
                let mut env =
                    ClimbEnv { cfg: &self.cfg, effects: &mut pc, zeroing: &mut z, tasks: &mut buyer, loops: &mut self.loops, attribution };
                climb(g, cascade, backed, &mut env)?
            };
            if let Some(p) = landed {
                pc.landing(p);
            }
            calls.extend(pc.calls);
            (r, buyer.finish_fact())
        };
        facts.extend(purchases);
        let closed: Vec<PosId> = rec.closed.iter().map(|c| c.pos).collect();
        {
            let key = key_hex(g);
            for c in &rec.closed {
                facts.push(crate::projection::closure_fact(c, &key));
            }
            facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        }
        self.closures(g, &rec, now, facts);
        Ok((report.cascade.changed.len(), report.ascent.changed, report.ascent.bought, closed.len()))
    }

    /// The v1 reconcile (crate::reconcile): each row decided on the graph
    /// as it stands, the writes, the queue's side of every position they
    /// close, one fact naming what was written, then the climb from every
    /// position written (status cascade, distances, backed ascent).
    fn reconcile(
        &mut self,
        g: &mut dyn GraphWrite,
        r: &crate::reconcile::ReconcileInput,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<crate::reconcile::ReconcileOutput, RulesError> {
        use crate::reconcile::Decision;
        let mut out = crate::reconcile::ReconcileOutput { rows: r.rows.len() as u64, ..Default::default() };
        let mut written: Vec<PosId> = Vec::new();
        let mut logged: Vec<serde_json::Value> = Vec::new();
        for row in &r.rows {
            let d = crate::reconcile::decide_in(&*g, row, r.mark, r.closure_only);
            *out.outcome.entry(d.name().into()).or_default() += 1;
            let Decision::Write { id, core, mut ext, gaps, blobs } = d else { continue };
            if written.contains(&id) {
                continue;
            }
            let was_open = g.core(id).is_open();
            let refs = [&mut ext.analysis, &mut ext.passes, &mut ext.won_line];
            for ((b, rf), take) in row.data.blobs.iter().zip(refs).zip(blobs) {
                if let (Some(bytes), true) = (b, take) {
                    *rf = g.put_blob(bytes)?;
                }
            }
            g.put_core(id, core)?;
            g.put_ext(id, ext)?;
            for gp in &gaps {
                *out.gaps.entry((*gp).into()).or_default() += 1;
            }
            if out.sample.len() < 50 {
                out.sample.push(row.key.clone());
            }
            if was_open && !core.is_open() {
                self.queue_apply(g, &av2_queue::Input::PositionClosed { now: r.now, pos: id.0 }, facts);
                self.claim_book.resolve(id, core.status(), r.now);
            }
            logged.push(serde_json::json!({"key": row.key, "gaps": gaps}));
            written.push(id);
        }
        self.claim_facts(&*g, r.now, facts);
        if !logged.is_empty() {
            facts.push(Fact::Opaque(av2_facts::Opaque {
                kind: crate::reconcile::FACT_KIND.into(),
                data: av2_facts::RawJson(
                    serde_json::json!({"mark": r.mark, "closure_only": r.closure_only, "written": logged, "outcome": out.outcome})
                        .to_string(),
                ),
            }));
            let (_, _, _, closed) = self.climb_from(g, &written, &written, &Attribution::default(), None, r.now, facts, calls)?;
            out.climb_closed = closed as u64;
        }
        Ok(out)
    }

    /// v1's drainer on one seed (Q-4.7..Q-4.9 for a single landing, EXP-6):
    /// the climb from the landing's seeds under its closure source (no
    /// provenance: the seed does not store it), then the producers riding on
    /// the landing in EXP-6 order, as `search` runs them after its climb.
    fn deferred_climb(
        &mut self,
        g: &mut dyn GraphWrite,
        d: &DeferredClimb,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PipelineOutput, RulesError> {
        let l = &d.landing;
        let n = g.len();
        if l.pos.0 >= n {
            return Ok(PipelineOutput::Done);
        }
        let keep = |v: &[PosId]| v.iter().copied().filter(|p| p.0 < n).collect::<Vec<_>>();
        let l = av2_landing::Landing {
            pos: l.pos,
            closed: keep(&l.closed),
            others: keep(&l.others),
            parents: keep(&l.parents),
            audience: keep(&l.audience),
            source: l.source,
        };
        let attribution = Attribution { source: l.source, provenance: None };
        let open_before = g.core(l.pos).is_open();
        let interior = !g.core(l.pos).backed_move.is_none();
        self.climb_from(g, &l.cascade_seeds(), &l.backed_seeds(), &attribution, Some(l.pos), d.now, facts, calls)?;
        let pos = l.pos.0;
        let parents: Vec<u64> = l.parents.iter().map(|q| q.0).collect();
        let mut keys = vec![pos];
        keys.extend(&parents);
        let now = d.now;
        self.queue_apply(g, &av2_queue::Input::UncertaintyExpand { now, keys }, facts);
        self.queue_apply(g, &av2_queue::Input::WitnessRefuted { now, pos, parents: parents.clone() }, facts);
        self.queue_apply(g, &av2_queue::Input::Cascade { now, pos, open_before }, facts);
        self.queue_apply(g, &av2_queue::Input::LandingArms { now, pos, parents, interior: Some(interior) }, facts);
        Ok(PipelineOutput::Done)
    }

    /// A search lands (spec section 2.1): stage (a) (`av2_landing::land`),
    /// the climb from its seeds, the queue's side.
    fn search(
        &mut self,
        g: &mut dyn GraphWrite,
        p: &av2_landing::PreparedLanding,
        now: Ms,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PipelineOutput, RulesError> {
        // What the search changes on its position, for the bell.
        let old = g.core(p.pos);
        let news = p.task.filter(|_| p.attribution.source == ClosureSource::User && old.is_open()).map(|task| {
            let before = self.bell.as_ref().map_or_else(|| crate::bell::value(&old), |b| b.shown(p.pos, old));
            crate::bell::Finished { task, pos: p.pos, before }
        });
        // Stage (a): the landing, with the closure doors (`av2-closure`)
        // reporting their closures through a climb environment of their own.
        let mut rec_a = Recorder::default();
        let o = {
            let mut pc = ProofCalls::new(&mut rec_a);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let tables = self.tables.clone();
            let mut env = av2_landing::LandEnv {
                claims: av2_landing::ClaimMode::of(&*g),
                min_line_depth: self.min_line_depth,
                tables: tables.as_deref(),
                races: Default::default(),
                own_mate: self.own_mate,
            };
            let o = {
                let mut cenv = ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &p.attribution,
                };
                av2_landing::land(g, p, &mut env, &mut cenv)?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            o
        };
        let mut o = o;
        // The landing record of the log (the search as accepted, with the
        // landing's clock).
        facts.push(Fact::Opaque(av2_facts::Opaque {
            kind: "SEARCH_LANDED".into(),
            data: av2_facts::RawJson(
                serde_json::json!({"position": p.key.to_hex(), "task": p.task, "now_us": p.now, "nodes": p.nodes,
                                   "arbiter": p.arbiter, "elapsed": p.elapsed, "machine": p.machine, "restricted": p.restricted,
                                   "lines": p.lines, "trusted": p.trusted, "proof_steps": p.proof_steps,
                                   "proof_budget_exhausted": p.proof_budget_exhausted})
                .to_string(),
            ),
        }));
        let opaque = |kind: &str, data: serde_json::Value| {
            Fact::Opaque(av2_facts::Opaque { kind: kind.into(), data: av2_facts::RawJson(data.to_string()) })
        };
        // Revival (stage-a.md section 2): every child the expansion reached
        // (the expansion runs before the lines).
        let mut revive: Vec<u64> = o.expansion.children.iter().map(|c| c.0).collect();
        if !revive.is_empty() {
            revive.sort_unstable();
            revive.dedup();
            self.queue_apply(g, &av2_queue::Input::Revive { now, positions: revive }, facts);
        }
        // The doors' intents, in order, before the next input (stage-a.md
        // section 0b): revivals (with the count `CLOSURE_REVOKED` reports),
        // reanalyses, pending claims.
        let provenance = p.attribution.provenance.clone();
        self.apply_intents(g, &mut o.out, provenance.as_ref(), now, facts);
        {
            let key = key_hex(g);
            for e in &o.prepare_events {
                facts.push(opaque(e.kind, serde_json::Value::Object(e.payload.clone())));
            }
            for c in &rec_a.closed {
                facts.push(crate::projection::closure_fact(c, &key));
            }
            for e in &o.out.events {
                facts.push(opaque(e.kind, e.payload.clone()));
            }
            facts.extend(rec_a.events.iter().map(|e| e.to_fact(&key)));
        }
        // CAS-7.1: the closures of stage (a) absorb their positions' tasks
        // and resolve the pending claims on them (CLM-4.1).
        self.closures(g, &rec_a, now, facts);
        let (mut cascade_writes, mut backed_writes, mut bought, mut closed) = (0, 0, 0, rec_a.closed.len());
        let open_before = g.core(p.pos).is_open();
        // The landed row as stage (a) left it, for the idle repair's interior
        // cap (v1 passes that row to `queue_from_landing`).
        let interior_a = !g.core(p.pos).backed_move.is_none();
        if let Some(l) = &o.landing {
            let (c, b, p2, n) =
                self.climb_from(g, &l.cascade_seeds(), &l.backed_seeds(), &p.attribution, Some(p.pos), now, facts, calls)?;
            (cascade_writes, backed_writes, bought) = (c, b, p2);
            closed += n;
        }
        // EXP-5.2: the landing absorbs the requests it covers (also when
        // skipped; not on the TB path, as v1's `apply_job`).
        let mut absorbed = 0;
        if !o.tb_rejected
            && !o.tb_closed
            && let av2_queue::Output::Absorbed { count } = self.queue_apply(
                g,
                &av2_queue::Input::Landed { now, pos: p.pos.0, task: p.task, arbiter: p.arbiter, trusted: p.trusted },
                facts,
            )
        {
            absorbed = count;
        }
        // Q-8.23: the producers riding on the landing, for a landing that
        // ran (not skipped, not a TB result), in v1's order after the climb:
        // uncertainty expansion (Q-7.11), the refuted-witness revisit
        // (Q-7.12), the value cascade (PRI-4.9), then idle repair and
        // autosolve (Q-10.26, SOL-4.7).
        if let Some(l) = &o.landing {
            let pos = p.pos.0;
            let parents: Vec<u64> = l.parents.iter().map(|q| q.0).collect();
            let mut keys = vec![pos];
            keys.extend(&parents);
            self.queue_apply(g, &av2_queue::Input::UncertaintyExpand { now, keys }, facts);
            self.queue_apply(g, &av2_queue::Input::WitnessRefuted { now, pos, parents: parents.clone() }, facts);
            self.queue_apply(g, &av2_queue::Input::Cascade { now, pos, open_before }, facts);
            self.queue_apply(g, &av2_queue::Input::LandingArms { now, pos, parents, interior: Some(interior_a) }, facts);
        }
        if let Some(f) = news {
            let c = g.core(p.pos);
            if self.bell.is_some() && c.is_open() {
                self.finished.push(f);
            } else {
                let (after, status) = (crate::bell::value(&c), c.status().v1().to_string());
                facts.push(
                    Meta::new(now, MetaOp::AnalysisNews { task: f.task, before: f.before, after, status, mate: crate::bell::mate(&c) })
                        .to_fact(),
                );
            }
        }
        // The positions of the best line (`av2_landing::line`), below the
        // position the operator chose: the preparer put the line here.
        if let Some(line) = p.line.as_ref().filter(|_| o.landing.is_some()) {
            let mut line = (**line).clone();
            let w = {
                let mut env = VerifyWalk { rules: self, facts, calls, now, account: String::new(), one: false };
                av2_landing::line::write_line(g, p.pos, &mut line, &mut |g, step| {
                    av2_landing::verify::WalkEnv::after_step(&mut env, g, step)
                })?
            };
            use std::sync::atomic::Ordering::Relaxed;
            self.line_counts.lines.fetch_add(1, Relaxed);
            self.line_counts.created.fetch_add(w.created as u64, Relaxed);
            self.line_counts.valued.fetch_add(w.valued as u64, Relaxed);
        }
        // "Request ... then verify its line" (`ingest_queue._verify_after`,
        // MPV-6.6): once the search has landed and climbed, the Verify-PV
        // walk of the line it found, for the requester and under their queue
        // cap, on a position still open; not on a refused tablebase result.
        if p.then_verify
            && !o.tb_rejected
            && o.landing.is_some()
            && g.core(p.pos).is_open()
            && !self.cap_reached(g, now, &p.verify_by, facts)
        {
            let mut prepared = av2_landing::verify::PreparedWalk::default();
            let v = {
                let mut env = VerifyWalk { rules: self, facts, calls, now, account: p.verify_by.clone(), one: false };
                av2_landing::verify::enqueue_pv_verification(g, &mut env, &mut prepared, p.pos, "", 0)?
            };
            facts.push(opaque(
                "THEN_VERIFY",
                serde_json::json!({"position": p.key.to_hex(), "task": p.task, "account": p.verify_by, "queued": v.queued, "line": v.line}),
            ));
        }
        Ok(PipelineOutput::Searched(SearchSummary {
            pos: p.pos,
            summary: av2_landing::apply::summary(&o, absorbed),
            created: o.expansion.created.len(),
            closed,
            cascade_writes,
            backed_writes,
            bought,
        }))
    }

    /// A click or a page view that writes (POS-3), then its climb.
    pub(crate) fn door(
        &mut self,
        g: &mut dyn GraphWrite,
        d: &crate::landing::Door,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PipelineOutput, RulesError> {
        use crate::landing::Door;
        if let Door::VerifyPv { now, pos, account, route, line, one, prepared } = d {
            let mut prepared = (**prepared).clone();
            let mut env = VerifyWalk { rules: self, facts, calls, now: *now, account: account.clone(), one: *one };
            let out = av2_landing::verify::enqueue_pv_verification(g, &mut env, &mut prepared, *pos, route, *line)?;
            return Ok(PipelineOutput::Verified(out));
        }
        let cfg = crate::landing::link_config();
        let out = match d {
            Door::Click { parent, mv, child, child_moves, parent_moves, .. } => {
                av2_landing::link::materialise_child(g, cfg, *parent, *mv, child, child_moves, parent_moves.as_ref())?
            }
            Door::Relink { pos, moves, .. } => av2_landing::link::relink_on_view(g, cfg, *pos, moves)?,
            Door::Complete { pos, moves, .. } => av2_landing::link::complete_parent(g, *pos, moves)?,
            Door::VerifyPv { .. } => unreachable!("handled above"),
            Door::Create { new, campaign, moves, .. } => {
                let mut o = av2_landing::link::create_linked(g, cfg, new, *campaign, moves)?;
                if let (Some(id), false) = (o.pos, o.linked.closed.is_empty()) {
                    o.climb = av2_landing::link::settle(id, &[]);
                }
                o
            }
        };
        let now = d.now();
        if !out.linked.reached.is_empty() {
            let mut positions: Vec<u64> = out.linked.reached.iter().map(|c| c.0).collect();
            positions.sort_unstable();
            positions.dedup();
            self.queue_apply(g, &av2_queue::Input::Revive { now, positions }, facts);
        }
        let mut closed = 0;
        if !out.climb.is_empty() {
            let (_, _, _, n) =
                self.climb_from(g, &out.climb.cascade, &out.climb.backed, &Attribution::default(), None, now, facts, calls)?;
            closed = n;
        }
        Ok(PipelineOutput::Door(DoorSummary { pos: out.pos, created: out.created, edges: out.linked.edges, closed }))
    }
}

/// The `DBEvent` kind of a campaign whose root closed (CAS-7.1).
pub const CAMPAIGN_CLOSED: &str = "CAMPAIGN_CLOSED";

impl PipelineRules {
    /// What every `NODE_CLOSED` an input made carries besides the doors'
    /// payload, once the input is done (`facts[from..]`):
    ///
    /// - `mate_in`: the position's `mate_in` as the input left it (`null`
    ///   when it has none), unless the door already put one in.  v1's
    ///   payload did not carry it; v1's events feed read `Position.mate_in`
    ///   of every closed key for its "longest proven mate" record, which v2
    ///   readers cannot do per closure.  Additive: every other field is as
    ///   before.
    /// - CAS-7.1's campaign end (`_emit_closure_events`): every ACTIVE
    ///   campaign rooted at the closed position logs `CAMPAIGN_CLOSED`
    ///   `{campaign, status}` and becomes DONE (`apply_state`), right after
    ///   the closure, as v1 does.  The state change is a `CampaignState`
    ///   meta fact, so the projection and recovery see it like the
    ///   rotation's (`campaign_rotation.rs`).
    pub(crate) fn after_closures(&mut self, g: &dyn GraphRead, facts: &mut Vec<Fact>, from: usize, now: Ms) {
        if !facts[from..].iter().any(|f| matches!(f, Fact::Closure(_))) {
            return;
        }
        let tail = facts.split_off(from);
        for f in tail {
            let Fact::Closure(mut c) = f else {
                facts.push(f);
                continue;
            };
            if !c.extra.iter().any(|(k, _)| k == "mate_in") {
                let id = av2_model::Key::from_hex(&c.key).ok().and_then(|k| g.lookup(&k.fingerprint()));
                let mate = id.and_then(|id| g.core(id).mate());
                c.extra.push(("mate_in".into(), serde_json::json!(mate)));
            }
            let ended = self.end_campaigns(&c.key, &c.status, now);
            facts.push(Fact::Closure(c));
            facts.extend(ended);
        }
    }

    /// CAS-7.1: the ACTIVE campaigns rooted at `key` end with its closure:
    /// `CAMPAIGN_CLOSED` then `apply_state(DONE)`, in id order.
    fn end_campaigns(&mut self, key: &str, status: &str, now: Ms) -> Vec<Fact> {
        use av2_facts::meta::{Meta, MetaOp};
        let mut people = self.people.write().unwrap();
        let ids: Vec<u64> =
            people.campaigns.iter().filter(|(_, c)| c.state == "ACTIVE" && c.root.eq_ignore_ascii_case(key)).map(|(id, _)| *id).collect();
        let mut out = Vec::new();
        for id in ids {
            let name = people.campaigns[&id].name.clone();
            out.push(Fact::Opaque(av2_facts::Opaque {
                kind: CAMPAIGN_CLOSED.into(),
                data: av2_facts::RawJson(serde_json::json!({"campaign": name, "status": status}).to_string()),
            }));
            let op = MetaOp::CampaignState { id, state: "DONE".into() };
            people.change(now, &op);
            out.push(Meta::new(now, op).to_fact());
        }
        out
    }

    /// Every closure of a door or a climb (CAS-7.1): the queue absorbs the
    /// position's tasks, the pending claims on it are resolved (CLM-4.1).
    /// Returns how many tasks were absorbed.
    pub(crate) fn closures(&mut self, g: &mut dyn GraphWrite, rec: &Recorder, now: Ms, facts: &mut Vec<Fact>) -> usize {
        let mut absorbed = 0;
        for c in &rec.closed {
            if let av2_queue::Output::Absorbed { count } =
                self.queue_apply(g, &av2_queue::Input::PositionClosed { now, pos: c.pos.0 }, facts)
            {
                absorbed += count;
            }
            self.claim_book.resolve(c.pos, c.status, now);
        }
        self.claim_facts(g, now, facts);
        absorbed
    }

    /// The claim book's changes since the last call, as the projection's own
    /// ops (one source for `PendingClaim`): a claim recorded is `claim_stored`
    /// (with the book's id), a line refuted is `claim_refuted` (every open
    /// claim on that position and line, as v1's `_refute_pending_claims`).
    /// `CONFIRMED` / `CONTRADICTED` are not logged here: the projection
    /// derives them from the closure's `NODE_CLOSED` event (CAS-7.1), as v1's
    /// `_emit_closure_events` resolves them.
    fn claim_facts(&mut self, g: &dyn GraphRead, now: Ms, facts: &mut Vec<Fact>) {
        use av2_closure::claims::{ClaimChange, ClaimKind, Resolution, Winner};
        use av2_facts::meta::{Meta, MetaOp};
        let key = key_hex(g);
        let mut refuted: Vec<(PosId, String)> = Vec::new();
        for ch in self.claim_book.take_changes() {
            let op = match ch {
                ClaimChange::Created(c) => MetaOp::ClaimStored {
                    id: Some(c.id),
                    position_key: key(c.position),
                    parent_key: key(c.parent),
                    task: c.task,
                    account: c.account,
                    engine_sha: c.engine_sha,
                    kind: match c.kind {
                        ClaimKind::Mate => "MATE",
                        ClaimKind::Tb => "TB",
                    }
                    .into(),
                    winner: match c.winner {
                        Winner::White => "WHITE",
                        Winner::Black => "BLACK",
                    }
                    .into(),
                    pv: c.pv,
                },
                ClaimChange::Resolved { id, resolution: Resolution::Refuted, .. } => {
                    let Some(c) = self.claim_book.claims.get(&id) else { continue };
                    let line = (c.position, c.pv.clone());
                    if refuted.contains(&line) {
                        continue;
                    }
                    refuted.push(line);
                    MetaOp::ClaimRefuted { position_key: key(c.position), pv: c.pv.clone(), parent_key: None }
                }
                ClaimChange::Resolved { .. } => continue,
            };
            facts.push(Meta::new(now, op).to_fact());
        }
    }

    /// The writer's half of a door's intents (stage-a.md section 0b), in
    /// order: `Revive` -> `Input::Revive` (counting the tombstones it lifts),
    /// `DisputedReanalysis` -> the queue's `Input::DisputedReanalysis`
    /// (REV-3.1), the claim intents -> the claim book under the
    /// closure provenance of the input.  Each revocation is one `Revive`
    /// (and its own `DisputedReanalysis` right after it) followed by its
    /// `CLOSURE_REVOKED` event: the k-th revocation's numbers go into the k-th
    /// event (`revoke::settle_revocation_event` on the events up to it).
    pub(crate) fn apply_intents(
        &mut self,
        g: &mut dyn GraphWrite,
        out: &mut av2_closure::Out,
        provenance: Option<&av2_rules::effects::Provenance>,
        now: Ms,
        facts: &mut Vec<Fact>,
    ) {
        let intents = out.intents.clone();
        // (revived, requeued task) per revocation, in order.
        let mut settled: Vec<(u64, Option<u64>)> = Vec::new();
        let mut i = 0;
        while i < intents.len() {
            match &intents[i] {
                av2_closure::Intent::Revive { positions } => {
                    let mut ps: Vec<u64> = positions.iter().map(|p| p.0).collect();
                    let revived = ps.iter().filter(|&&p| self.queue.is_dead(p)).count() as u64;
                    ps.sort_unstable();
                    ps.dedup();
                    if !ps.is_empty() {
                        self.queue_apply(g, &av2_queue::Input::Revive { now, positions: ps }, facts);
                    }
                    let mut requeued = None;
                    if let Some(av2_closure::Intent::DisputedReanalysis { pos }) = intents.get(i + 1) {
                        requeued = self.disputed_reanalysis(g, *pos, now, facts);
                        i += 1;
                    }
                    settled.push((revived, requeued));
                }
                av2_closure::Intent::DisputedReanalysis { pos } => {
                    self.disputed_reanalysis(g, *pos, now, facts);
                }
                claim @ av2_closure::Intent::RecordPendingClaim { parent, .. } => {
                    // Eclipsia, 7-Dec-2026: a new claim sends its searched
                    // position back to the queue for a trusted worker only
                    // (routing, not a closure rule: the trusted search lands
                    // through the same doors as any other).
                    if self.claim_book.apply_intent(claim, provenance, now) > 0 {
                        let task = provenance.and_then(|p| p.task);
                        self.queue_apply(g, &av2_queue::Input::ClaimReanalysis { now, pos: parent.0, task }, facts);
                    }
                }
                claim @ av2_closure::Intent::RefutePendingClaims { .. } => {
                    self.claim_book.apply_intent(claim, provenance, now);
                }
            }
            i += 1;
        }
        self.claim_facts(g, now, facts);
        let at: Vec<usize> = out.events.iter().enumerate().filter(|(_, e)| e.kind == "CLOSURE_REVOKED").map(|(k, _)| k).collect();
        for (k, (revived, requeued)) in settled.into_iter().enumerate() {
            let Some(&idx) = at.get(k) else { break };
            let tail = out.events.split_off(idx + 1);
            av2_closure::revoke::settle_revocation_event(out, revived, requeued);
            out.events.extend(tail);
        }
    }

    /// REV-3.1 `_queue_disputed_reanalysis`: the queue's
    /// `Input::DisputedReanalysis` raises the position's newest PENDING task
    /// to 2,000,000,000 nodes / multipv 2 or creates one; its task id is what
    /// `CLOSURE_REVOKED.requeued` reports.
    fn disputed_reanalysis(&mut self, g: &mut dyn GraphWrite, pos: PosId, now: Ms, facts: &mut Vec<Fact>) -> Option<u64> {
        match self.queue_apply(g, &av2_queue::Input::DisputedReanalysis { now, pos: pos.0 }, facts) {
            av2_queue::Output::Reanalysis { task, .. } => Some(task),
            _ => None,
        }
    }
    /// A solver submission: the queue decides (dup, lease, FAILED or
    /// COMPLETED, Q-2.59..2.61); only a COMPLETED one reaches the tree half
    /// (v1 returns early otherwise, and the queue writes `SOLVE_REJECTED`).
    fn solve(
        &mut self,
        g: &mut dyn GraphWrite,
        s: &SolveSubmission,
        facts: &mut Vec<Fact>,
        calls: &mut Vec<Vec<PosId>>,
    ) -> Result<PipelineOutput, RulesError> {
        let now = s.req.now;
        let q = self.queue_apply(g, &av2_queue::Input::SolveSubmit(s.req.clone()), facts);
        let av2_queue::Output::SolveSubmit(av2_queue::SolveSubmitOut::Completed { pos, goal, outcome, .. }) = &q else {
            return Ok(PipelineOutput::Queue(q));
        };
        let pos = PosId(*pos);
        if pos.0 >= g.len() {
            return Err(RulesError::Rejected(format!("no position {pos}")));
        }
        let goal = Status::from_v1(goal).ok_or_else(|| RulesError::Rejected(format!("solve goal {goal}")))?;
        let attribution = Attribution {
            source: av2_rules::effects::ClosureSource::Solve,
            provenance: Some(av2_rules::effects::Provenance::clean(Some(s.req.task), &s.req.account, "")),
        };
        let r = av2_closure::solve::SolveResult {
            task: s.req.task,
            pos,
            goal,
            outcome,
            verification: s.verification.clone(),
            // SOL-2.6, from the people tables' trust state (one source).
            trusted_submitter: self.people.read().unwrap().trust_set().trusted_submitter(&s.req.account),
            machine: &s.req.machine,
            certificate_bytes: s.certificate_bytes,
            budget_stage: s.budget_stage.clone(),
            solver_seconds: s.req.elapsed.clamp(0.0, 86_400.0),
            verify_seconds: s.verify_seconds,
        };
        let mut rec = Recorder::default();
        let mut out = av2_closure::Out::default();
        let summary = {
            let mut pc = ProofCalls::new(&mut rec);
            let mut buyer = self.queue.quality_buyer(now);
            let mut z = av2_prepare::FsfZeroing;
            let summary = {
                let mut env = ClimbEnv {
                    cfg: &self.cfg,
                    effects: &mut pc,
                    zeroing: &mut z,
                    tasks: &mut buyer,
                    loops: &mut self.loops,
                    attribution: &attribution,
                };
                av2_closure::solve::apply_solve_result(g, &mut env, &mut out, &r).map_err(|e| match e {
                    av2_closure::DoorError::Graph(g) => RulesError::Graph(g),
                    other => RulesError::Rejected(other.to_string()),
                })?
            };
            calls.extend(pc.calls);
            facts.extend(buyer.finish_fact());
            summary
        };
        self.apply_intents(g, &mut out, attribution.provenance.as_ref(), now, facts);
        {
            let key = key_hex(g);
            for c in &rec.closed {
                facts.push(Fact::Opaque(av2_facts::Opaque {
                    kind: "NODE_CLOSED".into(),
                    data: av2_facts::RawJson(c.payload(&key).to_string()),
                }));
            }
            for e in &out.events {
                facts.push(Fact::Opaque(av2_facts::Opaque { kind: e.kind.into(), data: av2_facts::RawJson(e.payload.to_string()) }));
            }
            facts.extend(rec.events.iter().map(|e| e.to_fact(&key)));
        }
        self.closures(g, &rec, now, facts);
        Ok(PipelineOutput::Solved { queue: q, summary })
    }
}

/// The kind of the fact an accepted submit leaves (the `Claim` JSON): with
/// `SEARCH_LANDED` and `LANDING_FAILED` it rebuilds the claims accepted and
/// not landed after a restart (`recovery`).
pub const LANDING_ACCEPTED_FACT: &str = "landing_accepted.v1";
pub const LANDING_FAILED_FACT: &str = "LANDING_FAILED";

/// The [`LANDING_ACCEPTED_FACT`] of an accepted submit.  Every path that
/// accepts a submit must log it in the same frame as the COMPLETED row:
/// the frame that makes the task COMPLETED is then also the one that makes
/// its landing replayable (`recovery::PendingLandings`), so a stop between
/// the acknowledgement and the landing never leaves a COMPLETED task with
/// nothing landed.
pub fn landing_accepted_fact(claim: &av2_queue::Claim, now: Ms) -> Fact {
    Fact::Opaque(av2_facts::Opaque {
        kind: LANDING_ACCEPTED_FACT.into(),
        data: av2_facts::RawJson(serde_json::json!({"claim": claim, "now": now}).to_string()),
    })
}

impl Rules for PipelineRules {
    type Input = PipelineInput;
    type Output = PipelineOutput;

    fn apply(
        &mut self,
        g: &mut dyn GraphWrite,
        inputs: &[PipelineInput],
        facts: &mut Vec<Fact>,
    ) -> Result<Vec<PipelineOutput>, RulesError> {
        let mut calls: Vec<Vec<PosId>> = Vec::new();
        let mut now: Ms = 0;
        let mut out = Vec::with_capacity(inputs.len());
        // Records the writes the entropy reads but the proof calls do not
        // carry (backed values, analyses, claims), for `touch_entropy`.
        let mut touch = crate::entropy_touch::Touch::new(g);
        let g: &mut dyn GraphWrite = &mut touch;
        for input in inputs {
            let from = facts.len();
            let o = match input {
                PipelineInput::Landing(l) => {
                    now = now.max(l.now);
                    self.landing(g, l, facts, &mut calls)?
                }
                PipelineInput::Synthetic { seed, now: at } => {
                    now = now.max(*at);
                    let l = synthetic(g, *seed, *at)?;
                    self.landing(g, &l, facts, &mut calls)?
                }
                PipelineInput::Search(p) => {
                    let at = p.now / 1000;
                    now = now.max(at);
                    self.search(g, p, at, facts, &mut calls)?
                }
                PipelineInput::Door(d) => {
                    now = now.max(d.now());
                    self.door(g, d, facts, &mut calls)?
                }
                PipelineInput::Queue(q) => {
                    now = now.max(q.now());
                    if let av2_queue::Input::Request(r) = &**q {
                        self.note_asker(&r.account, &r.ip, r.now);
                    }
                    let o = self.queue_apply(g, q, facts);
                    // An accepted submit: what recovery re-lands if the
                    // process stops before the landing commits.
                    if let av2_queue::Output::Submit(av2_queue::SubmitOut::Accepted { claim }) = &o {
                        facts.push(landing_accepted_fact(claim, q.now()));
                    }
                    PipelineOutput::Queue(o)
                }
                PipelineInput::Solve(s) => {
                    now = now.max(s.req.now);
                    self.solve(g, s, facts, &mut calls)?
                }
                PipelineInput::Mirror(m) => {
                    let mut o = crate::mirror::MirrorRules.apply(g, std::slice::from_ref(&**m), facts)?;
                    PipelineOutput::Mirrored(o.pop().unwrap_or_default())
                }
                PipelineInput::Facts(fs) => {
                    facts.extend(fs.iter().cloned());
                    PipelineOutput::Done
                }
                PipelineInput::Climb(d) => {
                    now = now.max(d.now);
                    self.deferred_climb(g, d, facts, &mut calls)?
                }
                PipelineInput::Reconcile(r) => {
                    now = now.max(r.now);
                    PipelineOutput::Reconciled(self.reconcile(g, r, facts, &mut calls)?)
                }
                PipelineInput::NewNet(of) => PipelineOutput::NewNet(crate::new_net::apply(g, of)?),
                PipelineInput::Ladder(l) => {
                    now = now.max(l.now);
                    PipelineOutput::Laddered(crate::ladder_backfill::apply(g, l, facts)?)
                }
                PipelineInput::LandingFailed { now: at, task, pos, error } => {
                    now = now.max(*at);
                    let key = key_hex(g);
                    facts.push(Fact::Opaque(av2_facts::Opaque {
                        kind: LANDING_FAILED_FACT.into(),
                        data: av2_facts::RawJson(
                            serde_json::json!({"task": task, "position": key(*pos), "error": error.chars().take(2000).collect::<String>()})
                                .to_string(),
                        ),
                    }));
                    PipelineOutput::Done
                }
                PipelineInput::Api(d) => {
                    now = now.max(d.now());
                    PipelineOutput::Api(Box::new(self.api_door(g, d, facts, &mut calls)?))
                }
                PipelineInput::People(p) => {
                    now = now.max(p.now());
                    PipelineOutput::People(self.people_step(g, p, facts, &mut calls)?)
                }
                PipelineInput::Maint(m) => {
                    now = now.max(m.now());
                    PipelineOutput::Maint(self.maint_step(g, m, facts, &mut calls)?)
                }
            };
            // The closures this input made (not facts relayed as given).
            if !matches!(input, PipelineInput::Facts(_) | PipelineInput::Mirror(_)) {
                self.after_closures(&*g, facts, from, now);
            }
            out.push(o);
        }
        // The frame's clock, for the projection's stamps (kind 14).
        facts.extend(crate::projection::clock_fact(now));
        let touched = std::mem::take(&mut touch.touched);
        self.pending.push_back((calls, now, touched, std::mem::take(&mut self.finished)));
        Ok(out)
    }

    fn after_commit(&mut self, committed: &dyn GraphRead, seq: u64) {
        if let Some(publish) = self.publish.as_mut() {
            publish(&self.queue, seq);
        }
        let Some((calls, now, touched, finished)) = self.pending.pop_front() else { return };
        if let Some(b) = &self.bell {
            b.committed(seq, finished);
        }
        if !calls.is_empty() || !touched.is_empty() {
            let mut p = self.proofs.write().unwrap();
            p.after_batch(committed, &calls, seq, now as f64 / 1000.0);
            p.touch_entropy(committed, &touched);
        }
        if let Some(slot) = &self.rebuild {
            crate::proof_rebuild::on_commit(slot, &self.proofs, committed, &calls, &touched, seq, now as f64 / 1000.0);
        }
    }

    fn abandoned(&mut self) {
        self.pending.pop_front();
    }
}

/// MPV-6: the writer around the Verify-PV walk.  After each step's door:
/// the revival of the children it reached and its climb, as for a click;
/// each purchase is a queue input (`av2_queue::Input::VerifyBuy`), logged
/// with the batch like any other.
struct VerifyWalk<'a> {
    rules: &'a mut PipelineRules,
    facts: &'a mut Vec<Fact>,
    calls: &'a mut Vec<Vec<PosId>>,
    now: Ms,
    account: String,
    one: bool,
}

impl av2_landing::verify::WalkEnv for VerifyWalk<'_> {
    fn one_at_a_time(&self) -> bool {
        self.one
    }

    fn after_step(&mut self, g: &mut dyn GraphWrite, out: &av2_landing::link::DoorOutcome) -> Result<(), RulesError> {
        if !out.linked.reached.is_empty() {
            let mut positions: Vec<u64> = out.linked.reached.iter().map(|c| c.0).collect();
            positions.sort_unstable();
            positions.dedup();
            self.rules.queue_apply(g, &av2_queue::Input::Revive { now: self.now, positions }, self.facts);
        }
        if !out.climb.is_empty() {
            self.rules.climb_from(
                g,
                &out.climb.cascade,
                &out.climb.backed,
                &Attribution::default(),
                None,
                self.now,
                self.facts,
                self.calls,
            )?;
        }
        Ok(())
    }

    fn buy(&mut self, g: &dyn GraphRead, child: PosId, route: &str) -> (av2_landing::verify::Buy, u64) {
        use av2_landing::verify::Buy;
        use av2_queue::VerifyState;
        let input = av2_queue::Input::VerifyBuy { now: self.now, account: self.account.clone(), pos: child.0, route: route.to_string() };
        let applied = self.rules.queue_apply_raw(g, &input);
        if !applied.deltas.is_empty() || !applied.events.is_empty() {
            self.facts.push(av2_queue::fact::record(&input, &applied));
        }
        match applied.output {
            av2_queue::Output::VerifyBuy { state, budget } => (
                match state {
                    VerifyState::Covered => Buy::Covered,
                    VerifyState::InFlight => Buy::InFlight,
                    VerifyState::Queued => Buy::Queued,
                },
                budget,
            ),
            // Not an answer the input has: buy nothing, walk on.
            _ => (Buy::InFlight, 0),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_landing_expands_climbs_and_absorbs() {
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        // First synthetic landing creates the root and expands it.
        let out = rules.apply(&mut g, &[PipelineInput::Synthetic { seed: 1, now: 1_000 }], &mut facts).unwrap();
        let PipelineOutput::Landed(s) = &out[0] else { panic!("{out:?}") };
        assert!(s.created >= 20);
        assert!(g.core(PosId(0)).expanded());
        // A second landing on a child climbs to the root.
        let child = PosId(1);
        let l = PreparedLanding {
            pos: child,
            children: Vec::new(),
            eval_cp: Some(42),
            best_move: Move::NONE,
            nodes: 8_000_000,
            task: None,
            arbiter: 8_000_000,
            now: 2_000,
            analysis: None,
            fact: None,
        };
        rules.apply(&mut g, &[PipelineInput::Landing(Box::new(l))], &mut facts).unwrap();
        assert_eq!(g.ext(child).unwrap().visits, 1);
        // Proof calls are kept per batch until the commit.
        assert_eq!(rules.pending.len(), 2);
        rules.after_commit(&g, 1);
        rules.after_commit(&g, 2);
        assert!(rules.pending.is_empty());
        assert!(!rules.proofs.read().unwrap().table(1).unwrap().is_empty());
    }

    /// A v1 seed owed at the archive (`PipelineInput::Climb`): the parent's
    /// backed value the archive did not have yet is climbed back from its
    /// landed child; a seed on a position the store lacks does nothing.
    #[test]
    fn a_deferred_climb_from_the_archive_updates_the_ancestors() {
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        rules.apply(&mut g, &[PipelineInput::Synthetic { seed: 1, now: 1_000 }], &mut facts).unwrap();
        let child = PosId(1);
        let l = PreparedLanding {
            pos: child,
            children: Vec::new(),
            eval_cp: Some(-300),
            best_move: Move::NONE,
            nodes: 8_000_000,
            task: None,
            arbiter: 8_000_000,
            now: 2_000,
            analysis: None,
            fact: None,
        };
        rules.apply(&mut g, &[PipelineInput::Landing(Box::new(l))], &mut facts).unwrap();
        let climbed = g.core(PosId(0));
        // The archive: the child landed, the root not climbed yet.
        let mut stale = climbed;
        stale.backed_eval = av2_model::Core::default().backed_eval;
        stale.backed_move = av2_model::Core::default().backed_move;
        g.put_core(PosId(0), stale).unwrap();
        assert_ne!(g.core(PosId(0)), climbed);
        let seed = DeferredClimb {
            now: 3_000,
            landing: av2_landing::Landing { pos: child, parents: vec![PosId(0)], source: ClosureSourceAlias::Auto, ..Default::default() },
        };
        let out = rules.apply(&mut g, &[PipelineInput::Climb(Box::new(seed))], &mut facts).unwrap();
        assert!(matches!(out[0], PipelineOutput::Done));
        assert_eq!((g.core(PosId(0)).backed_eval, g.core(PosId(0)).backed_move), (climbed.backed_eval, climbed.backed_move));
        let missing = DeferredClimb { now: 3_000, landing: av2_landing::Landing { pos: PosId(1 << 40), ..Default::default() } };
        assert!(matches!(rules.apply(&mut g, &[PipelineInput::Climb(Box::new(missing))], &mut facts).unwrap()[0], PipelineOutput::Done));
    }
    use av2_rules::effects::ClosureSource as ClosureSourceAlias;

    /// A real search through the pipeline: the start position, a search of
    /// it (expansion, claims, own eval), the climb, the queue's side.
    #[test]
    fn a_search_lands_through_the_pipeline() {
        use crate::landing::Door;
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        let start = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&start).unwrap();
        let out = rules
            .apply(&mut g, &[PipelineInput::Door(Box::new(Door::Create { now: 1, new, campaign: None, moves: Vec::new() }))], &mut facts)
            .unwrap();
        assert!(matches!(&out[0], PipelineOutput::Door(d) if d.created));
        let search = av2_landing::Search {
            lines: vec![
                serde_json::json!({"move": "e2e4", "eval_cp": 40, "mate": null, "pv": ["e2e4", "e7e5"]}),
                serde_json::json!({"move": "d2d4", "eval_cp": 30, "mate": null, "pv": ["d2d4"]}),
            ],
            nodes: 128_000_000,
            elapsed: 10.0,
            ..Default::default()
        };
        let ctx = av2_landing::PrepareCtx {
            tables: None,
            trusted: true,
            submitter_trusted_beyond_tables: false,
            budget: av2_landing::ProofBudget::Default,
            recorded_tb: None,
            now: 2_000_000,
        };
        let p = av2_landing::prepare(&g, PosId(0), &search, &av2_landing::TaskContext::default(), &ctx).unwrap();
        let out = rules.apply(&mut g, &[PipelineInput::Search(Box::new(p.clone()))], &mut facts).unwrap();
        let PipelineOutput::Searched(s) = &out[0] else { panic!("{out:?}") };
        assert_eq!(s.created, 20);
        assert_eq!(s.summary, serde_json::json!({"closed_children": 0, "propagation": "deferred"}));
        let root = g.core(PosId(0));
        assert!(root.expanded());
        assert_eq!((root.eval(), root.best_move.to_uci()), (Some(40), "e2e4".to_string()));
        assert_eq!(root.backed(), Some(40));
        assert_eq!(g.ext(PosId(0)).unwrap().time_invested, 10.0);
        assert!(facts.iter().any(|f| matches!(f, Fact::Opaque(o) if o.kind == "SEARCH_LANDED")));
        // The same prepared landing again: the expansion is a no-op now.
        let out = rules.apply(&mut g, &[PipelineInput::Search(Box::new(p))], &mut facts).unwrap();
        let PipelineOutput::Searched(s) = &out[0] else { panic!() };
        assert_eq!(s.created, 0);
        assert_eq!(g.ext(PosId(0)).unwrap().visits, 2);
    }

    /// Stage-a.md section 0b: each revocation's numbers go into its own
    /// `CLOSURE_REVOKED` (the k-th), the claim intents feed the claim book,
    /// and a closure resolves the claims on its position.
    #[test]
    fn intents_settle_each_revocation_and_feed_the_claim_book() {
        use av2_closure::{DbEvent, Intent, Out};
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        let start = av2_chess::start_fen();
        let new = av2_expand::NewPosition::from_fen(&start).unwrap();
        rules
            .apply(
                &mut g,
                &[PipelineInput::Door(Box::new(crate::landing::Door::Create { now: 1, new, campaign: None, moves: Vec::new() }))],
                &mut facts,
            )
            .unwrap();
        let ev = |requeued: bool| DbEvent { kind: "CLOSURE_REVOKED", payload: serde_json::json!({"revived": null, "requeued": requeued}) };
        let mut out = Out {
            events: vec![ev(true), DbEvent { kind: "MATE_PROOF_DISPUTED", payload: serde_json::json!({}) }, ev(false)],
            intents: vec![
                Intent::Revive { positions: vec![PosId(0)] },
                Intent::DisputedReanalysis { pos: PosId(0) },
                Intent::RecordPendingClaim {
                    child: PosId(0),
                    parent: PosId(0),
                    winner_white: true,
                    pv: vec!["e2e4".into()],
                    tb_line: false,
                },
                Intent::Revive { positions: vec![] },
            ],
        };
        let prov = av2_rules::effects::Provenance::clean(Some(7), "mallory", "");
        let mut facts = Vec::new();
        rules.apply_intents(&mut g, &mut out, Some(&prov), 5_000, &mut facts);
        for k in [0, 2] {
            assert_eq!(out.events[k].payload["revived"], serde_json::json!(0), "{k}");
        }
        // The first revocation asked for its reanalysis (REV-3.1): the task
        // the queue created; the second did not.
        assert!(out.events[0].payload["requeued"].is_u64(), "{:?}", out.events[0].payload);
        assert_eq!(out.events[2].payload["requeued"], serde_json::Value::Null);
        assert_eq!(out.events[1].payload, serde_json::json!({}));
        assert_eq!(rules.claim_book.open_on(PosId(0)).len(), 1);
        assert_eq!(rules.claim_book.open_on(PosId(0))[0].account, "mallory");
        // Logged as the projection's own op.
        let stored: Vec<av2_facts::meta::MetaOp> = facts
            .iter()
            .filter_map(|f| if let Fact::Meta(raw) = f { av2_facts::meta::Meta::parse(raw).ok().map(|m| m.op) } else { None })
            .collect();
        assert!(
            matches!(&stored[..], [av2_facts::meta::MetaOp::ClaimStored { account, kind, winner, pv, task: Some(7), .. }]
                if account == "mallory" && kind == "MATE" && winner == "WHITE" && pv == "e2e4"),
            "{stored:?}"
        );
        let mut log = facts.clone();
        // A closure resolves it (CONFIRMED: the winner is the claim's).
        let mut rec = Recorder::default();
        rec.closed.push(av2_rules::effects::NodeClosed {
            pos: PosId(0),
            status: Status::WhiteWin,
            closure: Closure::MatePv,
            proof: Proof::AndOr,
            source: av2_rules::effects::ClosureSource::None,
            provenance: None,
            extra: Vec::new(),
        });
        let mut facts = Vec::new();
        rules.closures(&mut g, &rec, 6_000, &mut facts);
        assert!(rules.claim_book.open_on(PosId(0)).is_empty());
        assert!(!facts.iter().any(|f| matches!(f, Fact::Meta(_))), "the resolution is the NODE_CLOSED event's, not a claim op");
        // Recovery: the claim op plus the closure's NODE_CLOSED rebuild the book.
        let key = key_hex(&g)(PosId(0));
        log.push(Fact::Opaque(av2_facts::Opaque {
            kind: "NODE_CLOSED".into(),
            data: av2_facts::RawJson(rec.closed[0].payload(&|_| key.clone()).to_string()),
        }));
        let book = crate::recovery::replay_claim_book(av2_closure::claims::ClaimBook::new(), &log, |k| (k == key).then_some(PosId(0)));
        assert_eq!(book.claims.len(), 1);
        let c = book.claims.values().next().unwrap();
        assert_eq!((c.account.as_str(), c.resolution), ("mallory", Some(av2_closure::claims::Resolution::Confirmed)));
        assert!(book.open_on(PosId(0)).is_empty());
    }
    #[test]
    fn a_landing_on_a_closed_position_changes_nothing() {
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let mut facts = Vec::new();
        rules.apply(&mut g, &[PipelineInput::Synthetic { seed: 1, now: 1_000 }], &mut facts).unwrap();
        let mut c = g.core(PosId(1));
        c.set_status(Status::WhiteWin, Closure::Terminal, Proof::None);
        g.put_core(PosId(1), c).unwrap();
        let before = g.core(PosId(1));
        let l = PreparedLanding {
            pos: PosId(1),
            children: Vec::new(),
            eval_cp: Some(1),
            best_move: Move::NONE,
            nodes: 1,
            task: None,
            arbiter: 1,
            now: 3_000,
            analysis: None,
            fact: Some(Box::new(av2_facts::SearchLanded { task: 77, position: "k".into(), ..Default::default() })),
        };
        facts.clear();
        let out = rules.apply(&mut g, &[PipelineInput::Landing(Box::new(l))], &mut facts).unwrap();
        assert_eq!(out[0], PipelineOutput::AlreadyClosed);
        assert_eq!(g.core(PosId(1)), before);
        assert!(g.ext(PosId(1)).is_none());
        // The accepted payload is still on record (the rollback replays it).
        assert!(facts.iter().any(|f| matches!(f, Fact::SearchLanded(s) if s.task == 77)));
    }

    /// The start position, with one move to a child born WHITE_WIN: landing
    /// it closes the root by MINIMAX (a `NODE_CLOSED`).
    fn closing_landing(g: &mut av2_rules::testkit::TestGraph) -> (PreparedLanding, String) {
        let fen = av2_chess::start_fen();
        let key = av2_model::Key::of_canonical_fen(&fen);
        let root = g.create(key.fingerprint(), Some(&fen), Core::default()).unwrap();
        let child_fen = av2_chess::apply_move(&fen, "e2e4").unwrap();
        let child = PreparedChild {
            mv: Move::parse("e2e4").unwrap(),
            fp: av2_model::Key::of_canonical_fen(&child_fen).fingerprint(),
            fen: Some(child_fen),
            terminal: Some(Status::WhiteWin),
        };
        let l = PreparedLanding {
            pos: root,
            children: vec![child],
            eval_cp: Some(900),
            best_move: Move::parse("e2e4").unwrap(),
            nodes: 10,
            task: None,
            arbiter: 1,
            now: 5_000,
            analysis: None,
            fact: None,
        };
        (l, key.to_hex())
    }

    fn campaign(rules: &PipelineRules, id: u64, root: &str, state: &str) {
        let row = crate::people::CampaignRow { name: format!("c{id}"), root: root.into(), state: state.into(), ..Default::default() };
        rules.people.write().unwrap().campaigns.insert(id, row);
    }

    fn closures_of(facts: &[Fact]) -> Vec<&av2_facts::Closure> {
        facts.iter().filter_map(|f| if let Fact::Closure(c) = f { Some(c) } else { None }).collect()
    }

    #[test]
    fn a_closure_carries_mate_in_and_ends_the_active_campaign_on_its_root() {
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let (l, key) = closing_landing(&mut g);
        campaign(&rules, 1, &key, "ACTIVE");
        campaign(&rules, 2, &key, "PAUSED");
        campaign(&rules, 3, &"e".repeat(64), "ACTIVE");
        let mut facts = Vec::new();
        rules.apply(&mut g, &[PipelineInput::Landing(Box::new(l))], &mut facts).unwrap();
        assert_eq!(g.core(PosId(0)).status(), Status::WhiteWin, "the landing closed the root");
        let closed = closures_of(&facts);
        assert_eq!(closed.len(), 1, "{facts:?}");
        let c = closed[0];
        assert_eq!(c.key, key);
        // mate_in: the root's, as the input left it, after the doors' fields.
        let mate = g.core(PosId(0)).mate();
        assert_eq!(c.extra.last(), Some(&("mate_in".to_string(), serde_json::json!(mate))));
        // CAS-7.1: CAMPAIGN_CLOSED right after the closure, then DONE.
        let at = facts.iter().position(|f| matches!(f, Fact::Closure(_))).unwrap();
        let Fact::Opaque(o) = &facts[at + 1] else { panic!("{:?}", facts[at + 1]) };
        assert_eq!(o.kind, CAMPAIGN_CLOSED);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&o.data.0).unwrap(),
            serde_json::json!({"campaign": "c1", "status": "WHITE_WIN"})
        );
        let Fact::Meta(raw) = &facts[at + 2] else { panic!("{:?}", facts[at + 2]) };
        let m = av2_facts::meta::Meta::parse(raw).unwrap();
        assert_eq!(m.op, av2_facts::meta::MetaOp::CampaignState { id: 1, state: "DONE".into() });
        let people = rules.people.read().unwrap();
        assert_eq!(people.campaigns[&1].state, "DONE");
        assert_eq!(people.campaigns[&2].state, "PAUSED", "only ACTIVE campaigns end (v1's filter)");
        assert_eq!(people.campaigns[&3].state, "ACTIVE", "another root");
        // Replaying the logged facts gives the same campaign states.
        let mut replayed = crate::people::PeopleState::default();
        for (id, root, state) in [(1, key.as_str(), "ACTIVE"), (2, key.as_str(), "PAUSED")] {
            replayed.campaigns.insert(
                id,
                crate::people::CampaignRow { name: format!("c{id}"), root: root.into(), state: state.into(), ..Default::default() },
            );
        }
        for f in &facts {
            replayed.replay(f);
        }
        assert_eq!(replayed.campaigns[&1].state, "DONE");
    }

    #[test]
    fn a_door_mate_in_is_kept_and_relayed_facts_are_left_alone() {
        let mut g = av2_rules::testkit::TestGraph::new();
        let mut rules = PipelineRules::with_defaults(PosId(0));
        let (_, key) = closing_landing(&mut g);
        let mut core = g.core(PosId(0));
        core.set_status(Status::WhiteWin, Closure::MatePv, Proof::Engine);
        core.mate_in = 7;
        g.put_core(PosId(0), core).unwrap();
        campaign(&rules, 1, &key, "ACTIVE");
        let closure = |extra: Vec<(String, serde_json::Value)>| {
            Fact::Closure(av2_facts::Closure {
                key: key.clone(),
                status: "WHITE_WIN".into(),
                closure: "MATE_PV".into(),
                extra,
                ..Default::default()
            })
        };
        // Relayed facts (`PipelineInput::Facts`): as given, no campaign end.
        let mut facts = Vec::new();
        rules.apply(&mut g, &[PipelineInput::Facts(vec![closure(vec![])])], &mut facts).unwrap();
        assert!(closures_of(&facts)[0].extra.is_empty());
        assert_eq!(rules.people.read().unwrap().campaigns[&1].state, "ACTIVE");
        // A door that knows its mate_in keeps it; otherwise the graph's.
        let mut facts = vec![closure(vec![("mate_in".into(), serde_json::json!(3))])];
        rules.after_closures(&g, &mut facts, 0, 9_000);
        assert_eq!(closures_of(&facts)[0].extra, vec![("mate_in".to_string(), serde_json::json!(3))]);
        assert_eq!(facts.len(), 3, "the campaign ended once: {facts:?}");
        let mut facts = vec![closure(vec![("dtz".into(), serde_json::Value::Null)])];
        rules.after_closures(&g, &mut facts, 0, 9_000);
        assert_eq!(closures_of(&facts)[0].extra[1], ("mate_in".to_string(), serde_json::json!(7)));
        assert_eq!(facts.len(), 1, "a DONE campaign does not end twice");
        // An unknown key: mate_in null.
        let mut facts = vec![Fact::Closure(av2_facts::Closure { key: "f".repeat(64), status: "DRAW".into(), ..Default::default() })];
        rules.after_closures(&g, &mut facts, 0, 9_000);
        assert_eq!(closures_of(&facts)[0].extra, vec![("mate_in".to_string(), serde_json::Value::Null)]);
    }
}
