//! A checked provari proof on the tree (docs/specs/provari-certificates.md,
//! "What the tree gets"): the writer half, on the store's in-memory graph.
//! The check itself is `av2_prepare::provari_check` (its own tests).

use av2_closure::Out;
use av2_closure::provari::{ProvariProof, apply_provari};
use av2_expand::NewPosition;
use av2_model::record::{F_EXPANDED, NO_MATE};
use av2_model::{BlobRef, Closure, Edge, GraphRead, GraphWrite, Move, PosId, Proof, Status};
use av2_prepare::provari_check::{PROVARI_COMMIT, PROVARI_VERSION, Report};
use av2_rules::climb::ClimbEnv;
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, ClosureSource, Recorder};
use av2_rules::loops::NoLoops;
use av2_rules::purchase::NoPurchases;
use av2_rules::read::{proof_length, set_proof_length};
use av2_store::mem::MemGraph;

/// jean's M<=16 (white to move).
const FEN: &str = "rnb1kbnr/pppp1ppp/5q2/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R w KQkq - 1 3";

fn report(attacker_white: bool, moves: u32, tablebases: u32) -> Report {
    Report {
        root: FEN.into(),
        attacker_white,
        moves,
        tablebases,
        positions: 1_383,
        won_positions: 19_000,
        highest_counter: Some(99),
        version: PROVARI_VERSION.into(),
        commit: PROVARI_COMMIT.into(),
        sha256: "ab".repeat(32),
        seconds: 0.2,
        bytes: 908,
    }
}

struct H {
    cfg: RulesConfig,
    rec: Recorder,
    z: av2_prepare::FsfZeroing,
    tasks: NoPurchases,
    loops: NoLoops,
    attr: Attribution,
    out: Out,
    account: &'static str,
    worker: bool,
}

impl H {
    fn new() -> H {
        H {
            cfg: RulesConfig::default(),
            rec: Recorder::default(),
            z: av2_prepare::FsfZeroing,
            tasks: NoPurchases,
            loops: NoLoops,
            attr: Attribution { source: ClosureSource::Solve, provenance: None },
            out: Out::default(),
            account: "jean",
            worker: false,
        }
    }

    fn apply(&mut self, g: &mut MemGraph, pos: PosId, r: &Report) -> av2_closure::provari::ProvariSummary {
        let mut env = ClimbEnv {
            cfg: &self.cfg,
            effects: &mut self.rec,
            zeroing: &mut self.z,
            tasks: &mut self.tasks,
            loops: &mut self.loops,
            attribution: &self.attr,
        };
        let p = ProvariProof { pos, report: r, blob: BlobRef(42), account: self.account, worker: self.worker };
        apply_provari(g, &mut env, &mut self.out, &p).unwrap()
    }

    fn events(&self, kind: &str) -> Vec<serde_json::Value> {
        self.out.events.iter().filter(|e| e.kind == kind).map(|e| e.payload.clone()).collect()
    }
}

fn position(g: &mut MemGraph) -> PosId {
    av2_expand::get_or_create_position(g, &NewPosition::from_fen(FEN).unwrap(), None).unwrap().0
}

fn set(g: &mut MemGraph, p: PosId, s: Status, c: Closure, proof: Proof, mate: Option<u16>) {
    let mut core = g.core(p);
    core.set_status(s, c, proof);
    core.mate_in = mate.unwrap_or(NO_MATE);
    g.put_core(p, core).unwrap();
}

#[test]
fn an_open_position_closes_with_the_bound() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(true, 16, 0));
    assert!(s.closed && !s.improved && s.rejected.is_none());
    let c = g.core(p);
    assert_eq!((c.status(), c.closure(), c.proof()), (Status::WhiteWin, Closure::Solve, Proof::Provari));
    // M<=16 for the side to move: 31 plies, shown as M<=16.
    assert_eq!(c.mate(), Some(31));
    assert_eq!(s.mate_in, Some(31));
    let closed: Vec<_> = h.rec.closed.iter().filter(|n| n.pos == p).collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].source, ClosureSource::Solve);
    let extra: std::collections::HashMap<_, _> = closed[0].extra.iter().cloned().collect();
    assert_eq!(extra["provari_version"], PROVARI_VERSION);
    assert_eq!(extra["provari_commit"], PROVARI_COMMIT);
    assert_eq!(extra["proof_blob"], 42);
    let ev = h.events("PROVARI_ACCEPTED");
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["outcome"], "closed");
    assert_eq!(ev[0]["provari_sha256"], "ab".repeat(32));
    // A provari closure is a verified, independent proof, and its bound is
    // its own witness: the climb keeps it.
    assert!(av2_rules::conv::is_verified(&c) && av2_rules::conv::closure_is_independent(&c));
    assert_eq!(av2_rules::read::own_witness(&g, p, &c).plies, Some(31));
}

/// The last reply to be proven closes the position above with it, not when
/// the proof's rows are written (math_god, 2-Jan-2027), unless the proof has
/// no margin left for a quiet move.
#[test]
fn the_position_above_closes_with_the_proof() {
    for (counter, closes) in [(Some(99), true), (Some(0), false), (None, false)] {
        let mut g = MemGraph::new();
        let p = position(&mut g);
        // Before 2...Qf6, with that reply alone.
        let before = NewPosition::from_fen("rnbqkbnr/pppp1ppp/8/4p3/3P4/5N2/PPP1PPPP/RNBQKB1R b KQkq - 0 2").unwrap();
        let above = av2_expand::get_or_create_position(&mut g, &before, None).unwrap().0;
        g.set_children(above, &[Edge { child: p, mv: Move::parse("d8f6").unwrap() }]).unwrap();
        let mut c = g.core(above);
        c.set_flag(F_EXPANDED, true);
        g.put_core(above, c).unwrap();
        let mut h = H::new();
        h.apply(&mut g, p, &Report { highest_counter: counter, ..report(true, 16, 0) });
        assert_eq!(g.core(p).slack(), counter.map(|n| n as u8));
        let c = g.core(above);
        assert_eq!(c.is_open(), !closes, "{counter:?}");
        if closes {
            assert_eq!((c.status(), c.closure(), c.mate(), c.slack()), (Status::WhiteWin, Closure::Minimax, Some(32), Some(98)));
            assert!(h.rec.closed.iter().any(|n| n.pos == above));
        }
    }
}

#[test]
fn a_tablebase_assisted_proof_closes_without_a_distance() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(true, 7, 5));
    assert!(s.closed);
    let c = g.core(p);
    assert_eq!((c.status(), c.closure(), c.proof(), c.mate()), (Status::WhiteWin, Closure::Solve, Proof::Provari, None));
    assert!(c.unmeasured());
}

#[test]
fn a_proof_with_the_loser_to_move_closes_an_open_position() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(false, 16, 0));
    assert!(s.closed && s.rejected.is_none());
    let c = g.core(p);
    // The loser moves first: 2 x 16 plies.
    assert_eq!((c.status(), c.closure(), c.proof(), c.mate()), (Status::BlackWin, Closure::Solve, Proof::Provari, Some(32)));
    assert_eq!(h.events("PROVARI_ACCEPTED")[0]["outcome"], "closed");
    // Its replies need not be in the tree.
    assert!(!c.expanded());
}

/// Those of the operator and of the workers say so; an upload has no source.
#[test]
fn the_event_says_where_the_proof_came_from() {
    for (account, worker, source) in [("jean", false, None), ("jean", true, Some("worker")), ("AtomicDB", false, Some("operator"))] {
        let mut g = MemGraph::new();
        let p = position(&mut g);
        let mut h = H { account, worker, ..H::new() };
        h.apply(&mut g, p, &report(true, 16, 0));
        assert_eq!(h.events("PROVARI_ACCEPTED")[0].get("source").and_then(|s| s.as_str()), source);
    }
}

#[test]
fn a_position_closed_otherwise_is_not_changed() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    set(&mut g, p, Status::Draw, Closure::Minimax, Proof::AndOr, None);
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(true, 16, 0));
    assert!(s.rejected.as_deref().unwrap().contains("closed as DRAW"));
    assert_eq!(g.core(p).status(), Status::Draw);
    assert_eq!(h.events("PROVARI_REJECTED")[0]["stage"], "tree");
}

#[test]
fn a_lower_bound_replaces_a_higher_one_and_never_the_reverse() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    set(&mut g, p, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(41));
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(true, 16, 0));
    assert!(s.improved && !s.closed);
    let c = g.core(p);
    assert_eq!((c.status(), c.closure(), c.proof(), c.mate()), (Status::WhiteWin, Closure::Solve, Proof::Provari, Some(31)));
    // A later, longer proof is recorded and changes nothing.
    let mut h = H::new();
    let s = h.apply(&mut g, p, &report(true, 20, 0));
    assert!(!s.improved && !s.closed && s.rejected.is_none());
    assert_eq!(g.core(p).mate(), Some(31));
    assert_eq!(h.events("PROVARI_ACCEPTED")[0]["outcome"], "unchanged");
    // A tablebase-assisted proof gives no bound: nothing changes either.
    let s = H::new().apply(&mut g, p, &report(true, 3, 5));
    assert!(!s.improved);
    assert_eq!(g.core(p).mate(), Some(31));
}

#[test]
fn the_side_not_to_move_proves_a_position_already_won_for_it() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    set(&mut g, p, Status::BlackWin, Closure::Minimax, Proof::AndOr, None);
    let s = H::new().apply(&mut g, p, &report(false, 5, 0));
    assert!(s.improved);
    // The defender moves first: 2 x 5 plies.
    assert_eq!(g.core(p).mate(), Some(10));
}

#[test]
fn terminal_and_tablebase_closures_are_never_touched() {
    for closure in [Closure::Terminal, Closure::Tb] {
        let mut g = MemGraph::new();
        let p = position(&mut g);
        set(&mut g, p, Status::WhiteWin, closure, Proof::None, None);
        let s = H::new().apply(&mut g, p, &report(true, 16, 0));
        assert!(!s.improved && s.rejected.is_none());
        assert_eq!(g.core(p).closure(), closure);
    }
}

/// The position shows a mate shorter than its proof (seaside_cliff,
/// 29-Dec-2026): a new proof counts against the length kept, and is shown
/// when it is shorter than both.
#[test]
fn a_new_proof_shortens_the_length_kept() {
    let mut g = MemGraph::new();
    let p = position(&mut g);
    H::new().apply(&mut g, p, &report(true, 16, 0));
    let mut c = g.core(p);
    c.mate_in = 17;
    g.put_core(p, c).unwrap();
    set_proof_length(&mut g, p, Some(31)).unwrap();
    let both = |g: &MemGraph| (g.core(p).mate(), proof_length(g, p, &g.core(p)));
    assert_eq!(both(&g), (Some(17), Some(31)));
    for (moves, improved, now) in [(20, false, (17, 31)), (12, false, (17, 23)), (5, true, (9, 9))] {
        let s = H::new().apply(&mut g, p, &report(true, moves, 0));
        assert_eq!((s.improved, s.rejected.is_none()), (improved, true), "M<={moves}");
        assert_eq!(both(&g), (Some(now.0), Some(now.1)), "M<={moves}");
    }
    assert_eq!(g.ext(p).unwrap_or_default().witness_word, 0, "nothing kept apart");
}
