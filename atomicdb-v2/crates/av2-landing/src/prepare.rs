//! The preparers' half of a landing (plan 3.1): everything expensive and
//! pure, done outside the writer on any thread, from the committed graph.
//! `ingest_queue.apply_job` steps 1 to 4 (spec section 2.1) and the parts of
//! `ingest_analysis` that need the movegen.
//!
//! The writer re-checks what may have changed in between (the position may
//! have closed or been expanded by an earlier input of the same or an earlier
//! batch): a prepared expansion of an already expanded position is ignored,
//! a landing on a closed position is skipped (EXP-2.7), as v1's lock does.

use crate::payload::{Search, TaskContext, arbiter_budget};
use crate::time::Micros;
use av2_expand::PreparedExpansion;
use av2_model::{GraphRead, Key, PosId};
use av2_prepare::Event;
use av2_prepare::mate::PreparedLine;
use av2_prepare::route::{Routed, route_landing};
use av2_prepare::tb::{PreparedTb, ServerTables, Submitter};
use av2_rules::effects::Attribution;
use serde_json::Value;
use std::collections::BTreeMap;

/// What the tablebase preparers decided (TB-2.2, TB-2.3).  Stage (a)'s TB
/// door applies it (TB-2.4); a landing with a TB result runs no line.
#[derive(Clone, Debug, PartialEq)]
pub enum TbPlan {
    /// No TB result: the lines land.
    None,
    /// The worker sent a WDL the server refused (`tb_rejected`): the tree
    /// does not move, `time_invested` does not grow.
    Rejected,
    /// A WDL (the worker's, validated, or the server's own) to close on.
    Closure(PreparedTb),
}

/// A landing as the writer applies it.
#[derive(Clone, Debug)]
pub struct PreparedLanding {
    pub pos: PosId,
    /// Key and canonical FEN of the position (checked by the writer).
    pub key: Key,
    pub fen: String,
    /// The lines on the stored scale (SB-6 `normalize_lines`), in MultiPV order.
    pub lines: Vec<Value>,
    /// Nodes the worker searched (`nodes_invested`, the pass history).
    pub nodes: u64,
    /// EXP-5.1: the budget the pass arbitrates and absorbs with.
    pub arbiter: u64,
    pub elapsed: f64,
    pub restricted: bool,
    pub machine: String,
    /// The legal moves with their children (EXP-1.1); `None` when the
    /// position was already expanded when it was prepared.
    pub expansion: Option<PreparedExpansion>,
    /// MPV-2.4 / TB-3.1, by line index.
    pub proofs: BTreeMap<usize, PreparedLine>,
    pub tb: TbPlan,
    /// REV-2: the delivering account may close on lines the server could
    /// not prove.
    pub trusted: bool,
    /// CAS-4.1 / CAS-4.2.
    pub attribution: Attribution,
    pub task: Option<u64>,
    /// The task's `then_verify` (MPV-6.6 rides with the climb).
    pub then_verify: bool,
    /// The task's `requested_by`: whose line verification `then_verify`
    /// buys, under whose queue cap (`ingest_queue._verify_after`).
    pub verify_by: String,
    /// The best line with its movegen, when the landing also writes its
    /// positions ([`crate::line`]); the preparer decides ([`prepare_from`]
    /// leaves it `None`).
    pub line: Option<Box<crate::line::PreparedSpine>>,
    /// The task's `improve` (the "improve distance" request): on a measured
    /// or unmeasured win the landing lets a shorter proven line replace a
    /// distance (an unmeasured win is measured by any proven line anyway).
    pub improve: bool,
    /// The landing's logical time (the pass history's `at`).
    pub now: Micros,
    /// Events the preparers would have written (`TB_REJECTED`, `TB_LINE_REJECTED`).
    pub events: Vec<Event>,
    /// D1 accounting: steps the mate checks spent, and whether the budget ran out.
    pub proof_steps: u64,
    pub proof_budget_exhausted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareError {
    /// No such position in the committed graph.
    NoPosition(PosId),
    /// The position has no stored FEN.
    NoFen(PosId),
    /// `pf::validate_fen` refused the stored FEN (never for a FEN the server
    /// wrote; the movegen trusts its input, so it is checked first).
    InvalidFen(String),
    Chess(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrepareError::NoPosition(p) => write!(f, "no position {p}"),
            PrepareError::NoFen(p) => write!(f, "position {p} has no FEN"),
            PrepareError::InvalidFen(s) => write!(f, "invalid FEN {s:?}"),
            PrepareError::Chess(s) => write!(f, "chess: {s}"),
        }
    }
}
impl std::error::Error for PrepareError {}

/// How the mate checks are budgeted.
#[derive(Clone, Debug, PartialEq)]
pub enum ProofBudget {
    /// D1: [`av2_prepare::mate::ONLINE_MATE_PROOF_STEPS`] for the landing.
    Default,
    /// A given step budget (`None` = unlimited, v1 with `deadline_seconds=None`).
    Steps(Option<u64>),
    /// Answers recorded elsewhere (a golden case: v1's own mate_proofs,
    /// which a replay of the writer must take as they were, D1).
    Recorded(BTreeMap<usize, PreparedLine>),
}

/// The context of one preparation.
pub struct PrepareCtx<'a> {
    pub tables: Option<&'a ServerTables>,
    /// `ingest.account_trusted(account)` (REV-2.1), answered by the caller
    /// from the trust facts.
    pub trusted: bool,
    /// For a worker WDL beyond the server's tables (TB-2.2).
    pub submitter_trusted_beyond_tables: bool,
    pub budget: ProofBudget,
    /// A recorded TB decision (golden cases) instead of the tables.
    pub recorded_tb: Option<TbPlan>,
    pub now: Micros,
}

/// v1's `mate_proofs` dict as JSON (`{"index": [winner_white, pv_rest,
/// verdict, worst_run_or_slack]}`, what the golden recorder keeps in
/// `notes.mate_proofs`) as prepared lines.  Entries that do not have that
/// shape are skipped.
pub fn proofs_from_v1(v: &Value) -> BTreeMap<usize, PreparedLine> {
    use av2_chess::mate::Verdict;
    let mut out = BTreeMap::new();
    let Some(m) = v.as_object() else { return out };
    for (k, t) in m {
        let (Ok(index), Some(t)) = (k.parse::<usize>(), t.as_array()) else { continue };
        if t.len() < 3 {
            continue;
        }
        let winner_white = crate::showcase::truthy(t.first());
        let pv_rest: Vec<String> =
            t[1].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let extra = t.get(3).and_then(Value::as_i64);
        let line = match t[2].as_str() {
            Some("TB_LINE") => PreparedLine::TbLine { winner_white, pv_rest, slack: extra.unwrap_or(0).clamp(0, 255) as u8 },
            Some(v) => {
                let verdict = match v {
                    "PROVEN" => Verdict::Proven,
                    "NO_MATE" => Verdict::NoMate,
                    _ => Verdict::Inconclusive,
                };
                PreparedLine::Mate { winner_white, pv_rest, verdict, worst_run: extra.map(|r| r.clamp(0, u32::MAX as i64) as u32) }
            }
            None => continue,
        };
        out.insert(index, line);
    }
    out
}

/// `apply_job` steps 1 to 4 plus the movegen of `expand`, for `pos` as the
/// committed graph `g` has it.
pub fn prepare(
    g: &dyn GraphRead,
    pos: PosId,
    search: &Search,
    task: &TaskContext,
    ctx: &PrepareCtx,
) -> Result<PreparedLanding, PrepareError> {
    prepare_from(&Snapshot::read(g, pos)?, search, task, ctx)
}

/// What a preparation reads of the committed graph: one position.  Taken
/// in a short read (a `Reader::read` closure retries when a batch applies,
/// so nothing expensive should run inside it), then [`prepare_from`] does
/// the work outside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub pos: PosId,
    pub fen: String,
    pub open: bool,
    pub expanded: bool,
    /// An unmeasured win (owner, 1-Dec-2026): expanded and searched like an
    /// open position, its mate lines applied to the children.
    pub unmeasured: bool,
    /// A measured win (the "improve distance" request may search it).
    pub measured: bool,
}

impl Snapshot {
    pub fn read(g: &dyn GraphRead, pos: PosId) -> Result<Snapshot, PrepareError> {
        if pos.0 >= g.len() {
            return Err(PrepareError::NoPosition(pos));
        }
        let fen = g.fen(pos).ok_or(PrepareError::NoFen(pos))?;
        let core = g.core(pos);
        Ok(Snapshot {
            pos,
            fen,
            open: core.is_open(),
            expanded: core.expanded(),
            unmeasured: core.unmeasured(),
            measured: core.measured_win(),
        })
    }
}

/// [`prepare`] from a snapshot of the position: TB-2.5 routing
/// (`av2_prepare::route::route_landing`: a worker WDL, the server's own
/// tables, or the lines with their mate proofs), then the expansion's
/// movegen.  With [`ProofBudget::Recorded`] (golden cases) the recorded TB
/// decision and mate proofs are taken as they were and only the lines are
/// normalised.
pub fn prepare_from(snap: &Snapshot, search: &Search, task: &TaskContext, ctx: &PrepareCtx) -> Result<PreparedLanding, PrepareError> {
    let (pos, fen, open) = (snap.pos, snap.fen.clone(), snap.open);
    if av2_chess::pf::validate_fen(&fen) != 1 {
        return Err(PrepareError::InvalidFen(fen));
    }
    let key = Key::of_canonical_fen(&fen);
    let stm_white = fen.split_whitespace().nth(1) == Some("w");
    let mut events = Vec::new();
    let mut tb = TbPlan::None;
    let mut proofs = BTreeMap::new();
    let (mut steps, mut exhausted) = (0, false);
    let lines;
    if let ProofBudget::Recorded(r) = &ctx.budget {
        tb = ctx.recorded_tb.clone().unwrap_or(TbPlan::None);
        lines = match av2_rules::bands::normalize_lines(&Value::Array(search.lines.clone()), stm_white) {
            Value::Array(a) => a,
            _ => unreachable!("normalize_lines keeps a list a list"),
        };
        proofs = r.clone();
    } else {
        let budget = match ctx.budget {
            ProofBudget::Steps(s) => s,
            _ => Some(av2_prepare::mate::ONLINE_MATE_PROOF_STEPS),
        };
        let submitter = Submitter { username: search.username.clone(), trusted_beyond_tables: ctx.submitter_trusted_beyond_tables };
        let routed = route_landing(
            &fen,
            open,
            search.tb_wdl.as_ref(),
            search.tb_dtz.as_ref(),
            Some(&submitter),
            &search.lines,
            ctx.tables,
            budget,
            &mut events,
        )
        .map_err(|e| PrepareError::Chess(e.to_string()))?;
        match routed {
            Routed::WorkerTb(None) => {
                tb = TbPlan::Rejected;
                lines = search.lines.clone();
            }
            Routed::WorkerTb(Some(p)) | Routed::ServerTb(p) => {
                tb = TbPlan::Closure(p);
                lines = search.lines.clone();
            }
            Routed::Lines { lines: l, prepared } => {
                lines = l;
                proofs = prepared.lines;
                steps = prepared.steps_spent;
                exhausted = prepared.exhausted;
            }
        }
    }
    let expansion = if (open || snap.unmeasured || (task.improve && snap.measured)) && !snap.expanded && tb == TbPlan::None {
        Some(av2_expand::prepare(&fen).map_err(|e| PrepareError::Chess(e.to_string()))?)
    } else {
        None
    };
    let arbiter = arbiter_budget(&lines, search.nodes, task.budget_nodes);
    Ok(PreparedLanding {
        pos,
        key,
        fen,
        lines,
        nodes: search.nodes,
        arbiter,
        elapsed: search.elapsed,
        restricted: search.restricted,
        machine: search.machine.clone(),
        expansion,
        proofs,
        tb,
        trusted: ctx.trusted,
        attribution: task.attribution(search),
        task: task.task,
        then_verify: task.then_verify,
        verify_by: task.requested_by.clone(),
        line: None,
        improve: task.improve,
        now: ctx.now,
        events,
        proof_steps: steps,
        proof_budget_exhausted: exhausted,
    })
}
