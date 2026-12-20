//! The losing side's own mate (the 17-Dec-2026 poll jean asked for, closed
//! 19-Dec: 6 of 8 for "Yes, any PV-verified mate"): a position's own search
//! that mates its mover, on a line that verifies, closes the position on that
//! line (`LandEnv::own_mate`, `av2_closure::mate::close_by_own_line`).

mod v1_common;

use av2_chess as chess;
use av2_closure::Intent;
use av2_model::{Closure, GraphRead, Move, Proof, Status};
use av2_store::mem::MemGraph;
use serde_json::{Value, json};
use v1_common::*;

/// `test_proofs.FORCED_MATE_FEN`: White mates in 2 with b1g6 (the prover
/// proves it); used for the winner-to-move case.
const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const FIRST: &str = "b1g6";
/// `test_closure_trust.COOPERATIVE`: 1.Nf3 a6 2.Ng5, and Black to move has
/// many defences; the engine's line a5 Nxf7 explodes the king on e8.
const BEFORE: [&str; 2] = ["g1f3", "a7a6"];
const INTO: &str = "f3g5";
const LOSER_LINE: [&str; 2] = ["a6a5", "g5f7"];

/// The position before 2.Ng5, expanded, and the position after it (Black
/// to move), expanded.
fn graph() -> (MemGraph, av2_model::PosId, av2_model::PosId) {
    let mut g = MemGraph::new();
    let top = expanded(&mut g, &after(&BEFORE));
    let lost = child(&g, top, INTO);
    expand(&mut g, lost);
    (g, top, lost)
}

/// The engine's line for Black: White mates in 1 (White's view).
fn mate_line() -> Value {
    json!({"move": LOSER_LINE[0], "eval_cp": 9999, "mate": 1, "pv": LOSER_LINE})
}

/// The line verifies; the prover could not settle it (v1's
/// `mate_proofs={0: (True, pv_rest, 'INCONCLUSIVE', None)}`).
fn inconclusive() -> Value {
    json!({"0": [true, &LOSER_LINE[1..], "INCONCLUSIVE", null]})
}
fn on() -> Opts {
    Opts { own_mate: true, proofs: Some(inconclusive()), ..Opts::default() }
}

fn other_move(g: &MemGraph, lost: av2_model::PosId) -> String {
    let legal = chess::legal_moves(&g.fen(lost).unwrap()).unwrap();
    assert!(legal.len() > 1, "the fixture needs a second defence");
    legal.into_iter().find(|m| m != LOSER_LINE[0]).unwrap()
}

#[test]
fn the_losing_sides_own_mate_closes_the_position() {
    let (mut g, _top, lost) = graph();
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, on());
    assert!(out.closed_own);
    assert_eq!(status(&g, lost), (Status::WhiteWin, Closure::MatePv, Proof::Engine));
    assert_eq!(g.core(lost).mate(), Some(2));
    assert_eq!(won_line_text(&g, lost).as_deref(), Some(LOSER_LINE.join(" ").as_str()));
    assert_eq!(g.core(lost).best_move, Move::parse(LOSER_LINE[0]).unwrap());
    let c = child(&g, lost, LOSER_LINE[0]);
    assert_eq!(g.core(c).status(), Status::WhiteWin);
    assert!(out.out.events.iter().any(|e| e.kind == "OWN_MATE_CLOSED" && e.payload["mate_in"] == json!(2)));
    assert_eq!(av2_landing::apply::summary(&out, 0)["closed_own"], json!(true));
}

#[test]
fn without_the_rule_the_position_waits_for_every_defence() {
    let (mut g, _top, lost) = graph();
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, Opts { proofs: Some(inconclusive()), ..Opts::default() });
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
    assert_eq!(g.core(child(&g, lost, LOSER_LINE[0])).status(), Status::WhiteWin, "the child still closes");
}

#[test]
fn the_closure_climbs_to_the_parent() {
    let (mut g, top, lost) = graph();
    ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, on());
    assert_eq!((g.core(top).status(), g.core(top).closure()), (Status::WhiteWin, Closure::Minimax));
    assert_eq!(g.core(top).mate(), Some(3));
    assert_eq!(g.core(top).best_move, Move::parse(INTO).unwrap());
}

#[test]
fn a_restricted_search_closes_nothing_of_its_own() {
    let (mut g, _top, lost) = graph();
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, Opts { restricted: true, ..on() });
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
}

#[test]
fn the_best_line_must_be_the_mate() {
    let (mut g, _top, lost) = graph();
    let other = other_move(&g, lost);
    // A defence the engine scores better than the mate: no claim that every
    // move loses.
    let lines = vec![json!({"move": other, "eval_cp": 300, "pv": [other]}), mate_line()];
    let proofs = json!({"1": [true, &LOSER_LINE[1..], "INCONCLUSIVE", null]});
    let (out, _) = ingest_with(&mut g, lost, lines, 1_000_000, Opts { proofs: Some(proofs), ..on() });
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
    assert_eq!(g.core(child(&g, lost, LOSER_LINE[0])).status(), Status::WhiteWin);
}

#[test]
fn an_untrusted_unproven_line_closes_nothing() {
    let (mut g, _top, lost) = graph();
    let o = Opts { trusted: false, ..on() };
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, o);
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
    assert!(out.out.intents.iter().any(|i| matches!(i, Intent::RecordPendingClaim { .. })));
}

#[test]
fn an_untrusted_unproven_line_does_not_close_through_a_closed_child() {
    let (mut g, _top, lost) = graph();
    let c = child(&g, lost, LOSER_LINE[0]);
    close_by_hand(&mut g, c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(LOSER_LINE[1]), Some(1), Some(LOSER_LINE[1]), 99);
    let o = Opts { trusted: false, ..on() };
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, o);
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
}

#[test]
fn a_disputed_line_closes_nothing() {
    let (mut g, _top, lost) = graph();
    let proofs = json!({"0": [true, &LOSER_LINE[1..], "NO_MATE", null]});
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000_000, Opts { proofs: Some(proofs), ..on() });
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
}

#[test]
fn a_shallower_search_closes_nothing_of_its_own() {
    let (mut g, _top, lost) = graph();
    let other = other_move(&g, lost);
    // A deep search first, which did not see the mate...
    let deep = vec![json!({"move": other, "eval_cp": 300, "pv": [other]})];
    ingest_with(&mut g, lost, deep, 1_000_000_000, Opts { own_mate: true, ..Opts::default() });
    // ...then a much smaller one that does: it decides no value.
    let (out, _) = ingest_with(&mut g, lost, vec![mate_line()], 1_000, on());
    assert!(!out.closed_own);
    assert_eq!(g.core(lost).status(), Status::Unknown);
}

#[test]
fn the_winner_to_move_is_unchanged() {
    // White to move with its own mate: the child closes and the climb closes
    // the position by MINIMAX, as before; the new door does not touch it.
    let mut g = MemGraph::new();
    let top = expanded(&mut g, FORCED_MATE_FEN);
    let line = json!({"move": FIRST, "eval_cp": 9998, "mate": 2, "pv": ["b1g6", "h5h4", "g6g4"]});
    let (out, _) = ingest_with(&mut g, top, vec![line], 1_000_000, Opts { own_mate: true, ..Opts::default() });
    assert!(!out.closed_own);
    assert_eq!((g.core(top).status(), g.core(top).closure()), (Status::WhiteWin, Closure::Minimax));
}
