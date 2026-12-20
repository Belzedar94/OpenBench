//! D4, claims on the edge (`docs/landing.md` section 5): the same landings
//! in v1's mode (`ClaimMode::Child`) and in D4's (`ClaimMode::Edge`), and
//! every behavioural difference the section lists, one test each.

use av2_chess as chess;
use av2_expand::{self as ex, NewPosition};
use av2_landing::prepare::{PrepareCtx, ProofBudget};
use av2_landing::{ClaimMode, LandEnv, LandOutcome, Search, TaskContext, land, prepare};
use av2_model::{Edge, GraphRead, GraphWrite, Move, PosId};
use av2_rules::climb::{ClimbEnv, climb};
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Attribution, Recorder};
use av2_rules::exact::BoardZeroing;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::NoPurchases;
use av2_store::mem::MemGraph;
use serde_json::{Value, json};

fn graph(mode: ClaimMode) -> MemGraph {
    let mut g = MemGraph::new();
    g.set_claims_on_edges(mode == ClaimMode::Edge).unwrap();
    g
}

fn pos(g: &mut MemGraph, fen: &str) -> PosId {
    ex::get_or_create_position(g, &NewPosition::from_fen(fen).unwrap(), None).unwrap().0
}

fn expand(g: &mut MemGraph, id: PosId) {
    let p = ex::prepare(&g.fen(id).unwrap()).unwrap();
    ex::expand(g, id, &p).unwrap();
}

fn child(g: &MemGraph, p: PosId, uci: &str) -> PosId {
    let mut e = Vec::new();
    g.children(p, &mut e);
    e.iter().find(|e| e.mv == Move::parse(uci).unwrap()).unwrap().child
}

fn edge(g: &MemGraph, p: PosId, uci: &str) -> Edge {
    Edge { child: child(g, p, uci), mv: Move::parse(uci).unwrap() }
}

fn lines(s: &[(&str, i64)]) -> Vec<Value> {
    s.iter().map(|(m, v)| json!({"move": m, "eval_cp": v, "pv": [m]})).collect()
}

fn ingest(g: &mut MemGraph, p: PosId, ls: Vec<Value>, nodes: u64) -> LandOutcome {
    let search = Search { lines: ls, nodes, ..Search::default() };
    let ctx = PrepareCtx {
        tables: None,
        trusted: true,
        submitter_trusted_beyond_tables: false,
        budget: ProofBudget::Steps(None),
        recorded_tb: None,
        now: 1_795_851_829_000_000,
    };
    let prep = prepare(&*g, p, &search, &TaskContext::default(), &ctx).unwrap();
    let mut env = LandEnv { claims: ClaimMode::of(&*g), min_line_depth: 0, tables: None, races: Default::default(), own_mate: false };
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let (mut z, mut t, mut loops) = (BoardZeroing, NoPurchases, V1Loops::default());
    let a = prep.attribution.clone();
    let out = {
        let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        land(g, &prep, &mut env, &mut cenv).unwrap()
    };
    if let Some(l) = &out.landing {
        let mut rec = Recorder::default();
        let a = Attribution::default();
        let mut env = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        climb(g, &l.cascade_seeds(), &l.backed_seeds(), &mut env).unwrap();
    }
    out
}

/// Two parents of one child (`g1f3 g8f6 b1c3` = `b1c3 g8f6 g1f3`).
fn shared_child(mode: ClaimMode) -> (MemGraph, PosId, PosId, PosId) {
    let mut g = graph(mode);
    let r = pos(&mut g, &chess::start_fen());
    expand(&mut g, r);
    let after = |g: &mut MemGraph, p: PosId, uci: &str| {
        let c = child(g, p, uci);
        expand(g, c);
        c
    };
    let a = after(&mut g, r, "g1f3");
    let first = after(&mut g, a, "g8f6");
    let b = after(&mut g, r, "b1c3");
    let second = after(&mut g, b, "g8f6");
    let shared = child(&g, first, "b1c3");
    assert_eq!(shared, child(&g, second, "g1f3"));
    (g, first, second, shared)
}

/// Difference 1 (and 4): a second parent no longer sees another parent's
/// claim, and there is no audience to climb.  v1: the first parent follows
/// the second parent's 100 (`test_the_other_parent_follows_a_seed_it_did_not_write`);
/// D4: it keeps its own 500 via b1c3.
#[test]
fn a_second_parent_does_not_read_another_parents_claim() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let (mut g, first, second, shared) = shared_child(mode);
        ingest(&mut g, first, lines(&[("b1c3", 500), ("e2e4", 400)]), 128_000_000);
        assert_eq!((g.core(first).backed(), g.core(first).backed_move.to_uci()), (Some(500), "b1c3".to_string()), "{mode:?}");
        let o = ingest(&mut g, second, lines(&[("g1f3", 100), ("e2e4", 50)]), 128_000_000);
        let audience = o.landing.unwrap().audience;
        match mode {
            ClaimMode::Child => {
                assert_eq!(g.core(shared).eval(), Some(100));
                assert!(audience.contains(&first));
                assert_eq!((g.core(first).backed(), g.core(first).backed_move.to_uci()), (Some(400), "e2e4".to_string()));
            }
            ClaimMode::Edge => {
                // The child's own record holds no claim; each parent reads its edge.
                assert_eq!(g.core(shared).eval(), None);
                assert!(audience.is_empty(), "CLM-3 disappears: {audience:?}");
                assert_eq!(g.edge_core(first, &edge(&g, first, "b1c3")).eval(), Some(500));
                assert_eq!(g.edge_core(second, &edge(&g, second, "g1f3")).eval(), Some(100));
                assert_eq!((g.core(first).backed(), g.core(first).backed_move.to_uci()), (Some(500), "b1c3".to_string()));
                assert_eq!((g.core(second).backed(), g.core(second).backed_move.to_uci()), (Some(100), "g1f3".to_string()));
            }
        }
    }
}

/// Difference 2: the child's own value is only its own search.  A child
/// searched later shows its measurement through every edge; its claims stay
/// on the edges, unread.
#[test]
fn a_search_of_the_child_wins_over_the_claims_on_its_edges() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let (mut g, first, _second, shared) = shared_child(mode);
        ingest(&mut g, first, lines(&[("b1c3", 500), ("e2e4", 400)]), 128_000_000);
        // The shared child's own search (Black to move: -120 is good for Black).
        expand(&mut g, shared);
        let mut kids = Vec::new();
        g.children(shared, &mut kids);
        let m = kids[0].mv.to_uci();
        ingest(&mut g, shared, lines(&[(m.as_str(), -120)]), 8_000_000);
        assert_eq!(g.core(shared).eval(), Some(-120), "{mode:?}");
        assert_eq!(g.edge_core(first, &edge(&g, first, "b1c3")).eval(), Some(-120), "{mode:?}");
        if mode == ClaimMode::Edge {
            assert_eq!(g.claim(first, Move::parse("b1c3").unwrap()), Some(500), "the claim stays on the edge");
        }
    }
}

/// Difference 3: CLM-2 per edge.  Only an arbitrating pass refreshes a
/// claim; a deeper pass of the same parent does, a shallower one does not
/// (in both modes); in D4 the claim is the edge's.
#[test]
fn only_an_arbitrating_pass_refreshes_a_claim_per_edge() {
    for mode in [ClaimMode::Child, ClaimMode::Edge] {
        let (mut g, first, _second, shared) = shared_child(mode);
        let read = |g: &MemGraph| g.edge_core(first, &edge(g, first, "b1c3")).eval();
        ingest(&mut g, first, lines(&[("b1c3", 500), ("e2e4", 400)]), 128_000_000);
        assert_eq!(read(&g), Some(500), "{mode:?}");
        // A shallower pass does not arbitrate the showcase: no refresh.
        ingest(&mut g, first, lines(&[("b1c3", 300), ("e2e4", 200)]), 8_000_000);
        assert_eq!(read(&g), Some(500), "{mode:?}");
        // A deeper one does.
        ingest(&mut g, first, lines(&[("b1c3", 250), ("e2e4", 200)]), 512_000_000);
        assert_eq!(read(&g), Some(250), "{mode:?}");
        assert_eq!(g.core(shared).eval(), if mode == ClaimMode::Edge { None } else { Some(250) });
    }
}

/// The mode is the graph's: a landing that disagrees with it is refused.
#[test]
fn the_landing_refuses_a_mode_the_graph_does_not_keep() {
    let mut g = graph(ClaimMode::Child);
    let r = pos(&mut g, &chess::start_fen());
    let search = Search { lines: lines(&[("e2e4", 10)]), nodes: 1_000, ..Search::default() };
    let ctx = PrepareCtx {
        tables: None,
        trusted: true,
        submitter_trusted_beyond_tables: false,
        budget: ProofBudget::Steps(None),
        recorded_tb: None,
        now: 0,
    };
    let prep = prepare(&g, r, &search, &TaskContext::default(), &ctx).unwrap();
    let mut env = LandEnv { claims: ClaimMode::Edge, min_line_depth: 0, tables: None, races: Default::default(), own_mate: false };
    let cfg = RulesConfig::default();
    let mut rec = Recorder::default();
    let (mut z, mut t, mut loops) = (BoardZeroing, NoPurchases, V1Loops::default());
    let a = Attribution::default();
    let mut cenv = ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
    assert!(land(&mut g, &prep, &mut env, &mut cenv).is_err());
}
