//! v1 tests of the landing (EXP-2, EXP-6) and the climb it seeds, ported
//! by rules-core.  Each test names the v1 test it ports.

mod v1_common;

use av2_chess as chess;
use av2_model::{GraphRead, Move, PosId};
use av2_store::mem::MemGraph;
use serde_json::{Value, json};
use v1_common::*;

/// `Edge.objects.filter(parent=pos).order_by('move_uci')`.
fn edges_by_move(g: &MemGraph, p: PosId) -> Vec<(String, PosId)> {
    let mut e = Vec::new();
    g.children(p, &mut e);
    let mut v: Vec<(String, PosId)> = e.iter().map(|e| (e.mv.to_uci(), e.child)).collect();
    v.sort();
    v
}

/// `BackedIngestTests._lines(pos, values)`: the first edges by move name.
fn lines_by_edge(g: &MemGraph, p: PosId, values: &[i64]) -> Vec<Value> {
    edges_by_move(g, p).iter().zip(values).map(|((mv, _), v)| json!({"move": mv, "eval_cp": v, "pv": [mv]})).collect()
}

/// `test_lost_wake._lines(values)`.
fn lines(values: &[(&str, i64)]) -> Vec<Value> {
    values.iter().map(|(mv, v)| json!({"move": mv, "eval_cp": v, "pv": [mv]})).collect()
}

fn backed(g: &MemGraph, id: PosId) -> (Option<i16>, String) {
    let c = g.core(id);
    (c.backed(), c.backed_move.to_uci())
}

/// test_backed_eval.py::BackedIngestTests::test_a_shallow_pass_displaces_and_the_delivery_confirms_it
#[test]
fn a_shallow_pass_displaces_and_the_delivery_confirms_it() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, &chess::start_fen());
    expand(&mut g, parent);
    set_core(&mut g, parent, |c| c.eval_cp = 369);
    set_ext(&mut g, parent, |e| e.nodes_invested = 2_000_000_000);
    let (mv, c) = edges_by_move(&g, parent)[0].clone();
    expand(&mut g, c);

    // A shallow pass over the child, mover-favourable at the parent (416 >
    // 369 for White), 8M against 2B: it displaces now.
    let ls = lines_by_edge(&g, c, &[416; 5]);
    ingest(&mut g, c, ls, 8_000_000);
    assert_eq!(backed(&g, parent), (Some(416), mv.clone()));

    // The convergence purchase lands: same values, real depth.
    let ls = lines_by_edge(&g, c, &[416; 5]);
    ingest(&mut g, c, ls, 2_000_000_000);
    assert_eq!(backed(&g, parent), (Some(416), mv));
    assert!(ext(&g, parent).backed_nodes >= 2_000_000_000);
}

/// test_lost_wake.py::MeetingClimbTests::test_one_climb_after_the_other_needs_no_repair
/// (v2 has no deferred climb to choose: one writer, one climb per batch).
///
/// v1 ends at 30 on e7e5.  v2 holds it at 15 (BKD-4.4, math_god's
/// leftover-replies rule): P is Black to move with three of its replies
/// searched, and its last line (c7c5, 15; the lines are listed out of
/// order) is where the unsearched replies count.  The move stays e7e5.
#[test]
fn one_climb_after_the_other_needs_no_repair() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    expand(&mut g, root);
    let step = |g: &mut MemGraph, p: PosId, uci: &str| -> PosId {
        let c = child(g, p, uci);
        expand(g, c);
        c
    };
    let p = step(&mut g, root, "g1f3");
    ingest(&mut g, p, lines(&[("d7d5", 20), ("e7e5", 30), ("c7c5", 15)]), 128_000_000);
    let b = step(&mut g, p, "d7d5");
    ingest(&mut g, b, lines(&[("e2e3", 20), ("b1c3", 10)]), 128_000_000);
    let c = step(&mut g, p, "c7c5");
    ingest(&mut g, c, lines(&[("e2e3", 15), ("b1c3", 5)]), 128_000_000);
    let d = step(&mut g, b, "e2e3");
    let e = step(&mut g, c, "e2e3");
    assert_eq!(backed(&g, p), (Some(15), "c7c5".to_string()));
    // The search under B: B rises to 50; under C: C rises to 40.
    ingest(&mut g, d, lines(&[("g8f6", 50), ("b8c6", 60)]), 128_000_000);
    ingest(&mut g, e, lines(&[("g8f6", 40), ("b8c6", 45)]), 128_000_000);
    assert_eq!(backed(&g, p), (Some(15), "e7e5".to_string()));
    let _ = Move::NONE;
}
