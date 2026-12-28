//! The quick look (Max, 28-Dec-2026): after a search with Black to move the
//! worker gives each reply it did not list a few nodes and sends the mates,
//! marked `look`.  Such a line closes its reply when it checks, and is no
//! line of the search: no eval, no claim, no showcase, no pass summary.

mod v1_common;

use av2_chess as chess;
use av2_model::{GraphRead, PosId, Status};
use av2_store::mem::MemGraph;
use serde_json::{Value, json};
use v1_common::*;

/// 1.Nf3 a6 2.Ng5: after 2...a5 the knight takes f7 and White has won.
const LOST: [&str; 3] = ["g1f3", "a7a6", "f3g5"];
const LOOK: [&str; 2] = ["a6a5", "g5f7"];

fn graph() -> (MemGraph, PosId) {
    let mut g = MemGraph::new();
    let p = expanded(&mut g, &after(&LOST));
    (g, p)
}

/// The search itself: one defence, 3 pawns for White.
fn searched(g: &MemGraph, p: PosId) -> Value {
    let legal = chess::legal_moves(&g.fen(p).unwrap()).unwrap();
    let m = legal.into_iter().find(|m| m != LOOK[0]).unwrap();
    json!({"move": m, "eval_cp": 300, "mate": null, "pv": [m]})
}

fn look_line() -> Value {
    json!({"move": LOOK[0], "eval_cp": 9999, "mate": 1, "pv": LOOK, "raw": "", "look": true})
}

fn proofs(index: usize) -> Option<Value> {
    let mut m = serde_json::Map::new();
    m.insert(index.to_string(), json!([true, &LOOK[1..], "INCONCLUSIVE", null]));
    Some(Value::Object(m))
}

fn text(g: &MemGraph, r: av2_model::BlobRef) -> Vec<u8> {
    if r.is_none() { Vec::new() } else { g.blob(r).unwrap().to_vec() }
}

#[test]
fn a_look_mate_closes_its_reply_and_nothing_else_changes() {
    let (mut a, pa) = graph();
    let line = searched(&a, pa);
    ingest_with(&mut a, pa, vec![line.clone()], 1_000_000, Opts { own_mate: true, ..Opts::default() });
    let (mut b, pb) = graph();
    let o = Opts { own_mate: true, proofs: proofs(1), ..Opts::default() };
    let (out, _) = ingest_with(&mut b, pb, vec![line, look_line()], 1_000_000, o);

    assert_eq!(out.closed_children, 1);
    assert!(!out.closed_own, "a look says nothing about the other replies");
    assert_eq!(b.core(child(&b, pb, LOOK[0])).status(), Status::WhiteWin);
    assert_eq!(a.core(child(&a, pa, LOOK[0])).status(), Status::Unknown);

    let (ca, cb) = (a.core(pa), b.core(pb));
    assert_eq!((cb.status(), cb.eval(), cb.best_move), (Status::Unknown, ca.eval(), ca.best_move));
    let (ea, eb) = (ext(&a, pa), ext(&b, pb));
    assert_eq!((eb.visits, eb.nodes_invested), (ea.visits, ea.nodes_invested));
    assert_eq!(text(&b, eb.analysis), text(&a, ea.analysis), "the showcase is the search's");
    assert_eq!(text(&b, eb.passes), text(&a, ea.passes), "and so is the summary of the pass");
}

#[test]
fn a_look_mate_that_does_not_check_does_nothing() {
    let (mut g, p) = graph();
    let line = searched(&g, p);
    // Cut one move short: the game is not over at its end.
    let cut = json!({"move": LOOK[0], "eval_cp": 9999, "mate": 1, "pv": [LOOK[0]], "raw": "", "look": true});
    let (out, _) = ingest_with(&mut g, p, vec![line, cut], 1_000_000, Opts { own_mate: true, ..Opts::default() });
    assert_eq!(out.closed_children, 0);
    let c = g.core(child(&g, p, LOOK[0]));
    assert_eq!((c.status(), c.eval()), (Status::Unknown, None), "no claim either");
}
