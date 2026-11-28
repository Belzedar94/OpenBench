//! v1 tests of the mate-line doors as the landing drives them (MPV-1, MPV-2,
//! MPV-4, MPV-5, with DTM-1/DTM-5 and REV-2/CLM-4 where the test checks
//! them), ported by rules-core.  Each test names the v1 test it ports
//! (`docs/test-map.csv`); `ingest(...)` is `ingest.ingest_analysis`.

mod v1_common;

use av2_chess as chess;
use av2_closure::Intent;
use av2_model::{Closure, GraphRead, Move, Proof, Status};
use av2_store::mem::MemGraph;
use serde_json::{Value, json};
use v1_common::*;

/// `test_proofs.FORCED_MATE_FEN` / `FORCED_MATE_PV`: a forced mate in 2
/// the prover proves (ANDOR).
const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const FORCED_MATE_PV: [&str; 3] = ["b1g6", "h5h4", "g6g4"];
const TRANSPOSED_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/2Qp4/8 w - - 0 1";
const TRANSPOSED_MOVE: &str = "c2g6";
const FORK_FEN: &str = "4p3/8/6Q1/6k1/n7/Kp2n3/3p4/8 b - - 0 1";
const FORK_LINK_MOVE: &str = "g5h4";
const FORK_OTHER_MOVE: &str = "g5f4";

fn mate_lines() -> Vec<Value> {
    vec![json!({"move": FORCED_MATE_PV[0], "eval_cp": 9_998, "mate": 2, "pv": FORCED_MATE_PV})]
}

/// v1's `mate_proofs={0: (winner_white, pv_rest, verdict, extra)}`.
fn proofs(winner_white: bool, pv_rest: &[&str], verdict: &str, extra: Option<i64>) -> Value {
    json!({"0": [winner_white, pv_rest, verdict, extra]})
}

// ------------------------------------------------------------ test_mate_distance.py::CertifiedLineAdoptionTests (MPV-4)
//
// v1's fixture is `7k/6p1/8/8/8/8/8/3QK3 w` with a line its prover finds;
// here the forced mate of `test_proofs` (the same shape: a mate in 2 the
// prover certifies) stands in for it.

/// `CertifiedLineAdoptionTests._graph`: the child of the line's first move
/// closed by an engine witness SHORTER than the truth (mate in 1).
fn certified_graph() -> (MemGraph, av2_model::PosId, av2_model::PosId, Vec<Value>) {
    let mut g = MemGraph::new();
    let parent = expanded(&mut g, FORCED_MATE_FEN);
    let c = child(&g, parent, FORCED_MATE_PV[0]);
    let stale = chess::legal_moves(&g.fen(c).unwrap()).unwrap()[0].clone();
    close_by_hand(&mut g, c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(&stale), Some(1), Some(&stale), 99);
    let lines = vec![json!({"move": FORCED_MATE_PV[0], "eval_cp": 9999, "mate": 2, "pv": FORCED_MATE_PV})];
    (g, parent, c, lines)
}

/// test_mate_distance.py::CertifiedLineAdoptionTests::test_a_certificate_replaces_the_uncertified_witness
#[test]
fn a_certificate_replaces_the_uncertified_witness() {
    let (mut g, parent, c, lines) = certified_graph();
    let out = ingest(&mut g, parent, lines, 1_000_000);
    assert_eq!(out.certified, 1);
    assert_eq!(g.core(c).proof(), Proof::AndOr);
    assert_eq!(g.core(c).mate(), Some(2), "1 -> 2, upwards");
    assert_eq!(won_line_text(&g, c).as_deref(), Some(FORCED_MATE_PV[1..].join(" ").as_str()));
    assert_eq!(g.core(c).best_move, Move::parse(FORCED_MATE_PV[1]).unwrap());
    assert!(out.out.events.iter().any(|e| e.kind == "MATE_WITNESS_CERTIFIED" && e.payload["was_mate_in"] == json!(1)));
}

/// test_mate_distance.py::CertifiedLineAdoptionTests::test_a_certificate_does_not_touch_an_already_certified_witness
#[test]
fn a_certificate_does_not_touch_an_already_certified_witness() {
    let (mut g, parent, c, lines) = certified_graph();
    set_core(&mut g, c, |core| core.set_status(Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    let out = ingest(&mut g, parent, lines, 1_000_000);
    assert_eq!(out.certified, 0);
    assert_eq!(g.core(c).mate(), Some(1));
}

/// test_mate_distance.py::CertifiedLineAdoptionTests::test_an_uncertified_longer_line_leaves_the_witness_alone
#[test]
fn an_uncertified_longer_line_leaves_the_witness_alone() {
    let (mut g, parent, c, lines) = certified_graph();
    let (stale_line, stale_mate) = (won_line_text(&g, c), g.core(c).mate());
    let o = Opts { proofs: Some(proofs(true, &FORCED_MATE_PV[1..], "INCONCLUSIVE", None)), ..Opts::default() };
    let (out, _) = ingest_with(&mut g, parent, lines, 1_000_000, o);
    assert_eq!(out.certified, 0);
    assert_eq!((won_line_text(&g, c), g.core(c).mate()), (stale_line, stale_mate));
    assert_eq!(g.core(c).proof(), Proof::Engine);
}

/// test_mate_distance.py::CertifiedLineAdoptionTests::test_the_corrected_child_carries_the_parent_with_it
#[test]
fn the_corrected_child_carries_the_parent_with_it() {
    let (mut g, parent, _c, lines) = certified_graph();
    ingest(&mut g, parent, lines, 1_000_000);
    assert_eq!(g.core(parent).status(), Status::WhiteWin);
    assert_eq!(g.core(parent).mate(), Some(3));
}

// ------------------------------------------------------------ test_chain_link_distance.py::NewClosureTests (DTM-1, MPV-5)

const LINE: [&str; 6] = ["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "d7d6"];

/// test_chain_link_distance.py::NewClosureTests::test_a_chain_link_takes_a_faster_child_it_already_had
#[test]
fn a_chain_link_takes_a_faster_child_it_already_had() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let link = pos(&mut g, &after(&LINE[..2]));
    let faster = pos(&mut g, &after(&[LINE[0], LINE[1], "d2d4"]));
    close_by_hand(&mut g, faster, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("a7a6"), Some(1), Some("a7a6"), 90);
    edge(&mut g, link, "d2d4", faster);
    let lines = vec![json!({"move": LINE[0], "eval_cp": 9990, "mate": 3, "pv": LINE})];
    let o = Opts { proofs: Some(proofs(true, &LINE[1..], "INCONCLUSIVE", None)), ..Opts::default() };
    ingest_with(&mut g, root, lines, 1_000_000, o);
    let top = child(&g, root, LINE[0]);
    assert_eq!((g.core(link).status(), g.core(link).closure()), (Status::WhiteWin, Closure::MatePv));
    assert_eq!(won_line_text(&g, link).as_deref(), Some(LINE[2..].join(" ").as_str()));
    assert_eq!((g.core(link).mate(), g.core(link).best_move), (Some(2), Move::parse("d2d4").unwrap()));
    assert_eq!(g.core(top).mate(), Some(3));
    assert_eq!((g.core(root).status(), g.core(root).closure()), (Status::WhiteWin, Closure::Minimax));
    assert_eq!(g.core(root).mate(), Some(4));
}

/// test_chain_link_distance.py::NewClosureTests::test_the_closed_child_itself_takes_a_faster_child
#[test]
fn the_closed_child_itself_takes_a_faster_child() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, &after(&["g1f3"]));
    let line = ["b8c6", "e2e4", "g8f6", "d2d4"];
    let top = pos(&mut g, &after(&["g1f3", "b8c6"]));
    let faster = pos(&mut g, &after(&["g1f3", "b8c6", "a2a3"]));
    close_by_hand(&mut g, faster, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some("a7a6"), Some(1), Some("a7a6"), 90);
    edge(&mut g, top, "a2a3", faster);
    let lines = vec![json!({"move": line[0], "eval_cp": 9990, "mate": 2, "pv": line})];
    let o = Opts { proofs: Some(proofs(true, &line[1..], "INCONCLUSIVE", None)), ..Opts::default() };
    ingest_with(&mut g, parent, lines, 1_000_000, o);
    assert_eq!((g.core(top).status(), g.core(top).closure()), (Status::WhiteWin, Closure::MatePv));
    assert_eq!(won_line_text(&g, top).as_deref(), Some(line[1..].join(" ").as_str()));
    assert_eq!((g.core(top).mate(), g.core(top).best_move), (Some(2), Move::parse("a2a3").unwrap()));
}

/// test_chain_link_distance.py::NewClosureTests::test_without_a_faster_child_the_line_keeps_its_length
#[test]
fn without_a_faster_child_the_line_keeps_its_length() {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let lines = vec![json!({"move": LINE[0], "eval_cp": 9990, "mate": 3, "pv": LINE})];
    let o = Opts { proofs: Some(proofs(true, &LINE[1..], "INCONCLUSIVE", None)), ..Opts::default() };
    ingest_with(&mut g, root, lines, 1_000_000, o);
    let link = lookup(&g, &after(&LINE[..2])).expect("the link exists");
    assert_eq!((g.core(link).mate(), g.core(link).best_move), (Some(4), Move::parse(LINE[2]).unwrap()));
}

// ------------------------------------------------------------ test_closure_reaches_all_parents.py::IngestClosureReachesEveryParentTests

/// test_closure_reaches_all_parents.py::IngestClosureReachesEveryParentTests::test_a_certified_line_upgrades_every_parent_standing_on_it
#[test]
fn a_certified_line_upgrades_every_parent_standing_on_it() {
    let mut g = MemGraph::new();
    let other = expanded(&mut g, TRANSPOSED_FEN);
    let c = child(&g, other, TRANSPOSED_MOVE);
    close_by_hand(&mut g, c, Status::WhiteWin, Closure::MatePv, Proof::Engine, Some(&FORCED_MATE_PV[1..].join(" ")), Some(2), None, 90);
    run_climb(&mut g, &[c], &[]);
    assert_eq!((g.core(other).status(), g.core(other).proof()), (Status::WhiteWin, Proof::Engine));
    // The certificate arrives through a parent that is still open.
    let analysed = expanded(&mut g, FORCED_MATE_FEN);
    ingest(&mut g, analysed, mate_lines(), 1_000);
    assert_eq!(g.core(c).proof(), Proof::AndOr);
    assert_eq!(g.core(other).proof(), Proof::AndOr);
}

/// test_closure_reaches_all_parents.py::IngestClosureReachesEveryParentTests::test_a_closed_link_of_the_won_line_reaches_its_other_parents
#[test]
fn a_closed_link_of_the_won_line_reaches_its_other_parents() {
    let mut g = MemGraph::new();
    let fork = expanded(&mut g, FORK_FEN);
    let other = child(&g, fork, FORK_OTHER_MOVE);
    close_by_hand(&mut g, other, Status::WhiteWin, Closure::MatePv, Proof::Engine, None, Some(3), None, 90);
    let link = child(&g, fork, FORK_LINK_MOVE);
    let analysed = pos(&mut g, FORCED_MATE_FEN);
    ingest(&mut g, analysed, mate_lines(), 1_000);
    assert_eq!((g.core(link).status(), g.core(link).closure()), (Status::WhiteWin, Closure::MatePv));
    assert_eq!((g.core(fork).status(), g.core(fork).closure()), (Status::WhiteWin, Closure::Minimax));
}

// ------------------------------------------------------------ test_clock_slack.py::ClosureSlackTests (DTM-5)

/// test_clock_slack.py::ClosureSlackTests::test_a_proven_mate_uses_the_run_and_an_engine_one_uses_the_bound
/// (v1 patches the verifier and the prover; here their verdicts are the
/// prepared proofs the landing takes).
#[test]
fn a_proven_mate_uses_the_run_and_an_engine_one_uses_the_bound() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, &chess::start_fen());
    let lines = vec![json!({"move": "e2e4", "eval_cp": 9999, "mate": 3, "pv": ["e2e4", "a7a6", "d1h5"]})];
    let o = Opts { proofs: Some(proofs(true, &["a7a6", "d1h5"], "PROVEN", Some(4))), ..Opts::default() };
    ingest_with(&mut g, parent, lines, 1_000, o);
    let c = child(&g, parent, "e2e4");
    assert_eq!(g.core(c).slack(), Some(96));

    let other = pos(&mut g, &after(&["d2d4"]));
    let lines = vec![json!({"move": "a7a6", "eval_cp": 9999, "mate": 2, "pv": ["a7a6", "d1d3"]})];
    let o = Opts { proofs: Some(proofs(true, &["d1d3"], "INCONCLUSIVE", None)), ..Opts::default() };
    ingest_with(&mut g, other, lines, 1_000, o);
    let grand = child(&g, other, "a7a6");
    assert_eq!(g.core(grand).slack(), Some(99));
}

// ------------------------------------------------------------ test_closure_trust.py (REV-2, CLM-4)

const COOPERATIVE: [&str; 5] = ["g1f3", "a7a6", "f3g5", "a6a5", "g5f7"];

fn cooperative(trusted: bool) -> (MemGraph, av2_model::PosId, av2_landing::LandOutcome) {
    let mut g = MemGraph::new();
    let root = pos(&mut g, &chess::start_fen());
    let line = json!({"move": COOPERATIVE[0], "eval_cp": 9995, "mate": 3, "pv": COOPERATIVE});
    // v1 patches the prover to INCONCLUSIVE; the line itself verifies.
    let o = Opts { trusted, proofs: Some(proofs(true, &COOPERATIVE[1..], "INCONCLUSIVE", None)), ..Opts::default() };
    let (out, _) = ingest_with(&mut g, root, vec![line], 1_000_000, o);
    (g, root, out)
}

/// test_closure_trust.py::CooperativeMateTests::test_a_trusted_account_closes_as_before
#[test]
fn a_trusted_account_closes_as_before() {
    let (g, root, out) = cooperative(true);
    let c = lookup(&g, &after(&[COOPERATIVE[0]])).unwrap();
    assert_eq!(status(&g, c), (Status::WhiteWin, Closure::MatePv, Proof::Engine));
    assert_eq!(g.core(root).status(), Status::WhiteWin);
    assert!(!out.out.intents.iter().any(|i| matches!(i, Intent::RecordPendingClaim { .. })));
}

/// test_closure_trust.py::CooperativeMateTests::test_an_untrusted_account_does_not_close_the_start_position
#[test]
fn an_untrusted_account_does_not_close_the_start_position() {
    let (g, root, out) = cooperative(false);
    assert_eq!(g.core(root).status(), Status::Unknown);
    let c = lookup(&g, &after(&[COOPERATIVE[0]])).unwrap();
    assert_eq!((g.core(c).status(), g.core(c).closure()), (Status::Unknown, Closure::None));
    assert_eq!(out.closed_children, 0);
    // Nothing but terminal positions is closed.
    for id in 0..g.len() {
        let core = g.core(av2_model::PosId(id));
        assert!(core.status() == Status::Unknown || core.closure() == Closure::Terminal, "position {id} closed");
    }
    let claims: Vec<&Intent> = out.out.intents.iter().filter(|i| matches!(i, Intent::RecordPendingClaim { .. })).collect();
    assert_eq!(claims.len(), 1);
    let Intent::RecordPendingClaim { child: ch, parent, winner_white, pv, tb_line } = claims[0] else { unreachable!() };
    assert_eq!((*ch, *parent, *winner_white, *tb_line), (c, root, true, false));
    assert_eq!(pv.join(" "), COOPERATIVE[1..].join(" "));
    // The search itself still counts: the position keeps its numbers.
    assert_eq!(ext(&g, root).visits, 1);
}

/// test_closure_trust.py::ProvenClosuresTests::test_a_proven_mate_closes_for_any_account
/// (the closure's provenance account is the writer's attribution, not checked here)
#[test]
fn a_proven_mate_closes_for_any_account() {
    let mut g = MemGraph::new();
    let parent = pos(&mut g, FORCED_MATE_FEN);
    let line = json!({"move": FORCED_MATE_PV[0], "eval_cp": 9997, "mate": 2, "pv": FORCED_MATE_PV});
    let (out, _) = ingest_with(&mut g, parent, vec![line], 1_000_000, Opts { trusted: false, ..Opts::default() });
    let c = child(&g, parent, FORCED_MATE_PV[0]);
    assert_eq!(status(&g, c), (Status::WhiteWin, Closure::MatePv, Proof::AndOr));
    assert!(!out.out.intents.iter().any(|i| matches!(i, Intent::RecordPendingClaim { .. })));
}

// ------------------------------------------------------------ test_won_line_chain.py::MaterialiseWonLineTests (MPV-5)

/// `MaterialiseWonLineTests._line`: a real, verifiable winning line from
/// `7k/6p1/8/8/8/8/8/3QK3 w`.
fn won_line_fixture() -> (String, Vec<String>) {
    let fen = chess::canonical_fen("7k/6p1/8/8/8/8/8/3QK3 w - - 0 1");
    let white_win = |f: &str| chess::terminal_status(f).ok().flatten() == Some(Status::WhiteWin);
    for first in chess::legal_moves(&fen).unwrap() {
        let a = chess::apply_move(&fen, &first).unwrap();
        if white_win(&a) {
            return (fen, vec![first]);
        }
        for second in chess::legal_moves(&a).unwrap_or_default() {
            let mid = chess::apply_move(&a, &second).unwrap();
            for third in chess::legal_moves(&mid).unwrap_or_default() {
                let end = chess::apply_move(&mid, &third).unwrap();
                let pv = [first.as_str(), second.as_str(), third.as_str()];
                if white_win(&end) && chess::mate::verify_mate_pv(&fen, &pv, true, &mut chess::mate::Steps::unlimited()).unwrap_or(false) {
                    return (fen, pv.iter().map(|s| s.to_string()).collect());
                }
            }
        }
    }
    panic!("no winning line in the fixture");
}

/// test_won_line_chain.py::MaterialiseWonLineTests::test_the_cascade_does_not_re_derive_a_partly_materialised_node
#[test]
fn the_cascade_does_not_re_derive_a_partly_materialised_node() {
    let (fen, line) = won_line_fixture();
    let mut g = MemGraph::new();
    let p = pos(&mut g, &fen);
    close_by_hand(&mut g, p, Status::WhiteWin, Closure::MatePv, Proof::AndOr, Some(&line.join(" ")), Some(line.len() as u16), None, 90);
    {
        let cfg = av2_rules::config::RulesConfig::default();
        let mut rec = av2_rules::effects::Recorder::default();
        let mut z = av2_rules::exact::BoardZeroing;
        let mut t = av2_rules::purchase::NoPurchases;
        let mut loops = av2_rules::loops::V1Loops::default();
        let a = av2_rules::effects::Attribution::default();
        let mut env =
            av2_rules::climb::ClimbEnv { cfg: &cfg, effects: &mut rec, zeroing: &mut z, tasks: &mut t, loops: &mut loops, attribution: &a };
        let mut out = av2_closure::Out::default();
        av2_closure::chain::materialise_won_line(&mut g, &mut env, &mut out, p, true, None).unwrap();
    }
    let c = child(&g, p, &line[0]);
    run_climb(&mut g, &[c], &[]);
    assert_eq!(g.core(c).closure(), Closure::MatePv, "not rewritten to MINIMAX");
    assert_eq!(g.core(c).status(), Status::WhiteWin);
}

// ------------------------------------------------------------ tests.py

/// `LogicTests._find_mate_in_1`: a mate in one from a seed position.
fn find_mate_in_1() -> Option<(String, String)> {
    for s in ["6rk/6pp/8/8/8/8/8/QK6 w - - 0 1", "7k/5ppp/8/8/8/8/8/QK6 w - - 0 1", "k7/pp6/8/8/8/8/8/KQ6 w - - 0 1"] {
        let s = chess::canonical_fen(s);
        let Ok(moves) = chess::legal_moves(&s) else { continue };
        for uci in moves {
            let c = chess::apply_move(&s, &uci).unwrap();
            if chess::terminal_status(&c).ok().flatten() == Some(Status::WhiteWin) {
                return Some((s, uci));
            }
        }
    }
    None
}

/// tests.py::IngestTests::test_mate_pv_closure_via_ingest
#[test]
fn mate_pv_closure_via_ingest() {
    let (fen, mating) = find_mate_in_1().expect("a mate in 1");
    let mut g = MemGraph::new();
    let p = pos(&mut g, &fen);
    ingest(&mut g, p, vec![json!({"move": mating, "eval_cp": 9999, "mate": 1, "pv": [mating]})], 1000);
    assert_eq!(g.core(p).status(), Status::WhiteWin);
}

/// tests.py::LogicTests::test_verify_mate_pv_rejects_nonterminal
#[test]
fn verify_mate_pv_rejects_nonterminal() {
    let start = chess::start_fen();
    assert!(!chess::mate::verify_mate_pv(&start, &["e2e4"], true, &mut chess::mate::Steps::unlimited()).unwrap());
}
