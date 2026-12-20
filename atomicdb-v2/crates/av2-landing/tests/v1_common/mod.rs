//! Helpers shared by the `v1_*.rs` ports (rules-core): v1's fixtures over
//! the in-memory graph, `ingest_analysis` as prepare + land + inline climb.
#![allow(dead_code)]

use av2_chess as chess;
use av2_expand::{self as ex, NewPosition};
use av2_landing::prepare::{PrepareCtx, ProofBudget};
use av2_landing::{ClaimMode, LandEnv, LandOutcome, Search, TaskContext, land, prepare};
use av2_model::{Closure, Ext, GraphRead, GraphWrite, Move, PosId, Proof, Status};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::NoPurchases;
use av2_store::mem::MemGraph;
use serde_json::Value;

/// `ingest.get_or_create_position(fen)`.
pub fn pos(g: &mut MemGraph, fen: &str) -> PosId {
    ex::get_or_create_position(g, &NewPosition::from_fen(fen).unwrap(), None).unwrap().0
}

/// `ingest.expand(pos)`.
pub fn expand(g: &mut MemGraph, id: PosId) {
    let p = ex::prepare(&g.fen(id).unwrap()).unwrap();
    ex::expand(g, id, &p).unwrap();
}

/// `_expanded(fen)`.
pub fn expanded(g: &mut MemGraph, fen: &str) -> PosId {
    let p = pos(g, fen);
    expand(g, p);
    p
}

/// The canonical FEN after `moves` from `fen`.
pub fn after_from(fen: &str, moves: &[&str]) -> String {
    let mut f = chess::canonical_fen(fen);
    for m in moves {
        f = chess::apply_move(&f, m).unwrap();
    }
    f
}

/// `_after(*moves)` from the start position.
pub fn after(moves: &[&str]) -> String {
    after_from(&chess::start_fen(), moves)
}

pub fn lookup(g: &MemGraph, fen: &str) -> Option<PosId> {
    g.lookup(&av2_model::key::Key::of_canonical_fen(&chess::canonical_fen(fen)).fingerprint())
}

/// `Edge.objects.get(parent=parent, move_uci=uci).child`.
pub fn child(g: &MemGraph, p: PosId, uci: &str) -> PosId {
    try_child(g, p, uci).unwrap_or_else(|| panic!("no edge {uci}"))
}

pub fn try_child(g: &MemGraph, p: PosId, uci: &str) -> Option<PosId> {
    let mut e = Vec::new();
    g.children(p, &mut e);
    e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).map(|e| e.child)
}

/// `Edge.objects.get_or_create(parent, move, child)`.
pub fn edge(g: &mut MemGraph, parent: PosId, uci: &str, c: PosId) {
    let mut e = Vec::new();
    g.children(parent, &mut e);
    let m = Move::parse(uci).unwrap();
    if !e.iter().any(|x| x.mv == m) {
        e.push(av2_model::Edge { child: c, mv: m });
        g.set_children(parent, &e).unwrap();
    }
}

pub fn ext(g: &MemGraph, id: PosId) -> Ext {
    g.ext(id).unwrap_or_default()
}

pub fn set_core(g: &mut MemGraph, id: PosId, f: impl FnOnce(&mut av2_model::Core)) {
    let mut c = g.core(id);
    f(&mut c);
    g.put_core(id, c).unwrap();
}

pub fn set_ext(g: &mut MemGraph, id: PosId, f: impl FnOnce(&mut Ext)) {
    let mut e = ext(g, id);
    f(&mut e);
    g.put_ext(id, e).unwrap();
}

pub fn set_won_line(g: &mut MemGraph, id: PosId, line: &str) {
    let r = g.put_blob(line.as_bytes()).unwrap();
    set_ext(g, id, |e| e.won_line = r);
}

pub fn won_line_text(g: &MemGraph, id: PosId) -> Option<String> {
    let t = av2_closure::won_line_text(g, id);
    (!t.is_empty()).then_some(t)
}

/// A closure written straight into the row (`_close`, `_close_by_hand`):
/// no cascade runs.
#[allow(clippy::too_many_arguments)]
pub fn close_by_hand(
    g: &mut MemGraph,
    id: PosId,
    status: Status,
    closure: Closure,
    proof: Proof,
    won_line: Option<&str>,
    mate_in: Option<u16>,
    best: Option<&str>,
    slack: u8,
) {
    set_core(g, id, |c| {
        c.set_status(status, closure, proof);
        c.mate_in = mate_in.unwrap_or(av2_model::record::NO_MATE);
        c.clock_slack = slack;
        if let Some(b) = best.or_else(|| won_line.and_then(|w| w.split_whitespace().next())) {
            c.best_move = Move::parse(b).unwrap();
        }
    });
    if let Some(w) = won_line {
        set_won_line(g, id, w);
    }
}

pub fn status(g: &MemGraph, id: PosId) -> (Status, Closure, Proof) {
    let c = g.core(id);
    (c.status(), c.closure(), c.proof())
}

/// How one `ingest_analysis` call runs.
#[derive(Clone)]
pub struct Opts {
    pub trusted: bool,
    pub climb: bool,
    /// `mate_proofs=` of the call: `None` = the real prover, unlimited
    /// (`deadline_seconds=None`); `Some(json)` = v1's dict as given.
    pub proofs: Option<Value>,
    /// `LandEnv::own_mate` (off: v1).
    pub own_mate: bool,
    /// `Search::restricted` (searched with `searchmoves`).
    pub restricted: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { trusted: true, climb: true, proofs: None, own_mate: false, restricted: false }
    }
}

/// `ingest.ingest_analysis(key, lines, nodes, ...)`: prepare, land, then
/// the inline climb from the landing's seeds.  Returns the outcome and the
/// closures the landing and the climb reported.
pub fn ingest_with(g: &mut MemGraph, p: PosId, lines: Vec<Value>, nodes: u64, o: Opts) -> (LandOutcome, Recorder) {
    let search = Search { lines, nodes, restricted: o.restricted, ..Search::default() };
    let budget = match &o.proofs {
        None => ProofBudget::Steps(None),
        Some(v) => ProofBudget::Recorded(av2_landing::prepare::proofs_from_v1(v)),
    };
    let ctx = PrepareCtx {
        tables: None,
        trusted: o.trusted,
        submitter_trusted_beyond_tables: false,
        budget,
        recorded_tb: None,
        now: 1_795_851_829_000_000,
    };
    let prep = prepare(&*g, p, &search, &TaskContext::default(), &ctx).unwrap();
    let mut env = LandEnv { claims: ClaimMode::Child, min_line_depth: 0, tables: None, races: Default::default(), own_mate: o.own_mate };
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let mut z = BoardZeroing;
    let mut t = NoPurchases;
    let mut loops = V1Loops::default();
    let a = prep.attribution.clone();
    let out = {
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        land(g, &prep, &mut env, &mut cenv).unwrap()
    };
    if o.climb
        && let Some(l) = &out.landing
    {
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        climb(g, &l.cascade_seeds(), &l.backed_seeds(), &mut cenv).unwrap();
    }
    (out, rec)
}

pub fn ingest(g: &mut MemGraph, p: PosId, lines: Vec<Value>, nodes: u64) -> LandOutcome {
    ingest_with(g, p, lines, nodes, Opts::default()).0
}

/// `ingest.backup_cascade(seeds)` (+ the backed climb), as the writer runs it.
pub fn run_climb(g: &mut MemGraph, cascade: &[PosId], backed: &[PosId]) -> Recorder {
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let mut z = BoardZeroing;
    let mut t = NoPurchases;
    let mut loops = V1Loops::default();
    let a = Attribution::default();
    let mut env = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
    climb(g, cascade, backed, &mut env).unwrap();
    rec
}
