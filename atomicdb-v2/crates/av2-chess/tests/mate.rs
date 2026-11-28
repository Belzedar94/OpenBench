//! v1 tests ported to `av2_chess::mate` (MPV-1.1, MPV-1.2, MPV-2.1, MPV-2.2).
//! The wall-clock deadline of v1 is a step budget here (D1): a test that
//! passed `deadline=0` passes `Steps::new(0)`.

use av2_chess::mate::{PROOF_BUDGET_POSITIONS, Steps, Verdict, prove_forced_mate, verify_mate_pv, walk_pv};
use av2_chess::{self as chess, pf};

// test_proofs.py fixtures.
const FORCED_MATE_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const FORCED_MATE_PV: &[&str] = &["b1g6", "h5h4", "g6g4"];
const COOPERATIVE_FEN: &str = "4p1K1/8/4Q1k1/2p5/8/8/n7/8 b - - 0 1";
const COOPERATIVE_PV: &[&str] = &["g6f7", "e6e8"];

fn prove(fen: &str, white: bool, plies: u32, budget: u64, hint: &[&str]) -> (Verdict, Option<u32>) {
    let p = prove_forced_mate(fen, white, plies, budget, hint, true, &mut Steps::unlimited()).unwrap();
    (p.verdict, p.worst_run)
}

fn verify(fen: &str, pv: &[&str], white: bool) -> bool {
    verify_mate_pv(fen, pv, white, &mut Steps::unlimited()).unwrap()
}

/// test_proofs.py::ForcedMateProofTests::test_proven_real_mate_in_two_uses_hint_first
#[test]
fn proven_real_mate_in_two_uses_hint_first() {
    assert!(verify(FORCED_MATE_FEN, FORCED_MATE_PV, true));
    assert_eq!(prove(FORCED_MATE_FEN, true, 3, 4, FORCED_MATE_PV).0, Verdict::Proven);
    assert_eq!(prove(FORCED_MATE_FEN, true, 3, 4, &[]).0, Verdict::Inconclusive);
}

/// ...::test_inconclusive_when_position_budget_is_exhausted
#[test]
fn inconclusive_when_position_budget_is_exhausted() {
    assert_eq!(prove(FORCED_MATE_FEN, true, 3, 3, FORCED_MATE_PV).0, Verdict::Inconclusive);
}

/// ...::test_inconclusive_when_wall_deadline_has_expired (deadline=0 -> no steps left)
#[test]
fn inconclusive_when_the_step_budget_is_spent() {
    let p = prove_forced_mate(FORCED_MATE_FEN, true, 3, 200_000, FORCED_MATE_PV, false, &mut Steps::new(0)).unwrap();
    assert_eq!(p.verdict, Verdict::Inconclusive);
    // The shared budget is spent by the proof and stops it where it runs out.
    let mut steps = Steps::new(3);
    let p = prove_forced_mate(FORCED_MATE_FEN, true, 3, 200_000, FORCED_MATE_PV, false, &mut steps).unwrap();
    assert_eq!(p.verdict, Verdict::Inconclusive);
    assert!(steps.exhausted());
    let mut steps = Steps::new(4);
    let p = prove_forced_mate(FORCED_MATE_FEN, true, 3, 200_000, FORCED_MATE_PV, false, &mut steps).unwrap();
    assert_eq!(p.verdict, Verdict::Proven);
    assert_eq!(steps.spent(), 4);
}

/// ...::test_no_mate_for_cooperative_but_non_forced_line
#[test]
fn no_mate_for_cooperative_but_non_forced_line() {
    assert!(verify(COOPERATIVE_FEN, COOPERATIVE_PV, true));
    assert_eq!(prove(COOPERATIVE_FEN, true, 2, 50, COOPERATIVE_PV).0, Verdict::NoMate);
}

/// test_proofs.py::MovegenMemoTests::test_no_question_is_asked_twice_in_a_proof (the result half)
#[test]
fn an_unhinted_proof_with_a_spare_ply() {
    assert_eq!(prove(FORCED_MATE_FEN, true, 4, 3_000, &[]), (Verdict::Proven, Some(3)));
}

/// ...::test_the_budget_still_counts_every_visited_node
#[test]
fn the_budget_counts_every_visited_node() {
    for _ in 0..2 {
        assert_eq!(prove(FORCED_MATE_FEN, true, 3, 4, FORCED_MATE_PV).0, Verdict::Proven);
        assert_eq!(prove(FORCED_MATE_FEN, true, 3, 3, FORCED_MATE_PV).0, Verdict::Inconclusive);
    }
}

/// (fen, winner_is_white, max_plies, hint, budget, result)
type RealLine = (&'static str, bool, u32, &'static [&'static str], u64, (Verdict, Option<u32>));

/// ...::test_real_lines_keep_their_verdict_run_and_node_count: real
/// production lines, PROVEN at exactly that node budget and INCONCLUSIVE one
/// below (pins movegen order and node counting).
#[test]
fn real_lines_keep_their_verdict_run_and_node_count() {
    let lines: &[RealLine] = &[
        (
            "5rk1/3b4/p4n2/1p3Ppp/1PN1p1PP/3P4/PBr5/R3KB1R b KQ - 0 1",
            false,
            7,
            &["c2e2", "e1d1", "e2e1", "d1c2", "e4d3"],
            84,
            (Verdict::Proven, Some(4)),
        ),
        ("1r2k3/1P6/3p4/p2P2Nq/P1p1p3/B1P1PP2/8/1R4K1 b - - 0 1", false, 5, &["h5h1", "g1f2", "e4f3"], 4, (Verdict::Proven, Some(2))),
        ("r1bqr2k/pp1pB3/n3p3/4Pp1p/3P4/2P2P2/P2Q4/R3KB1R w KQ - 0 1", true, 5, &["d2h6", "h8g8", "h6g7"], 4, (Verdict::Proven, Some(3))),
    ];
    for (fen, white, plies, hint, budget, result) in lines {
        assert_eq!(prove(fen, *white, *plies, *budget, hint), *result, "{fen}");
        assert_eq!(prove(fen, *white, *plies, budget - 1, hint), (Verdict::Inconclusive, None), "{fen}");
    }
}

/// test_clock_slack.py::ProofRunTests::test_a_proof_reports_its_worst_reversible_run
#[test]
fn a_proof_reports_its_worst_reversible_run() {
    assert_eq!(prove(FORCED_MATE_FEN, true, 3, PROOF_BUDGET_POSITIONS, FORCED_MATE_PV), (Verdict::Proven, Some(3)));
}

/// ...::test_the_old_signature_is_untouched (no run asked)
#[test]
fn without_the_run_the_verdict_is_the_same() {
    let p = prove_forced_mate(FORCED_MATE_FEN, true, 3, PROOF_BUDGET_POSITIONS, FORCED_MATE_PV, false, &mut Steps::unlimited()).unwrap();
    assert_eq!(p.verdict, Verdict::Proven);
    assert_eq!(p.worst_run, None);
}

/// ...::test_a_failed_proof_reports_no_run
#[test]
fn a_failed_proof_reports_no_run() {
    assert_eq!(prove(FORCED_MATE_FEN, true, 1, PROOF_BUDGET_POSITIONS, &[]), (Verdict::NoMate, None));
}

/// test_en_passant_identity.py::RepetitionGuardTests::test_the_witness_verifier_now_rejects_the_repetition
/// and ::test_a_forced_mate_search_treats_it_as_a_dead_branch
#[test]
fn the_repetition_guard() {
    let shuffle = ["h6h7", "b8a8", "h7h6", "a8b8"];
    let fen = pf::get_fen("1k6/6p1/7K/7P/8/8/8/8 b - - 0 1", &["g7g5"]).unwrap();
    assert!(!verify(&fen, &shuffle, true));
    assert_eq!(prove(&fen, true, shuffle.len() as u32, 50_000, &[]).0, Verdict::NoMate);
}

/// tests.py::LogicTests::test_verify_mate_pv_rejects_illegal / _rejects_nonterminal
#[test]
fn verify_rejects_illegal_and_nonterminal() {
    let s = chess::start_fen();
    assert!(!verify(&s, &["e2e5"], true));
    assert!(!verify(&s, &["e2e4"], true));
}

/// tests.py::LogicTests::test_verify_mate_pv_accepts_real_mate (a mate in one
/// found by brute force from its seeds, as v1 does)
#[test]
fn verify_accepts_a_real_mate_in_one() {
    let mut found = None;
    'seeds: for seed in ["6rk/6pp/8/8/8/8/8/QK6 w - - 0 1", "7k/5ppp/8/8/8/8/8/QK6 w - - 0 1"] {
        for m in chess::legal_moves(seed).unwrap() {
            let after = chess::apply_move(seed, &m).unwrap();
            if chess::terminal_status(&after).unwrap() == Some(av2_model::Status::WhiteWin) {
                found = Some((seed, m));
                break 'seeds;
            }
        }
    }
    let (fen, m) = found.expect("a mate in one among the seeds");
    assert!(verify(fen, &[m.as_str()], true));
    assert!(!verify(fen, &[m.as_str()], false));
}

/// A terminal before the end of the line, and an empty PV judging the root.
#[test]
fn verify_edges() {
    let mated = "rnb1kbnr/pppp1ppp/8/4p3/6Pq/5P2/PPPPP2P/RNBQKBNR w KQkq - 0 1";
    assert!(verify(mated, &[], false));
    assert!(!verify(mated, &[], true));
    assert!(!verify(mated, &["a2a3"], false));
    // A deadline hit before the end rejects the line (it is dropped, not degraded).
    // A line of n plies needs n steps plus the judgement of its end.
    assert!(!verify_mate_pv(FORCED_MATE_FEN, FORCED_MATE_PV, true, &mut Steps::new(3)).unwrap());
    assert!(verify_mate_pv(FORCED_MATE_FEN, FORCED_MATE_PV, true, &mut Steps::new(4)).unwrap());
}

/// MPV-1.2 walk_pv: positions, or None on the same faults.
#[test]
fn walk_pv_lists_the_positions() {
    let fens = walk_pv(FORCED_MATE_FEN, FORCED_MATE_PV, &mut Steps::unlimited()).unwrap().unwrap();
    assert_eq!(fens.len(), 4);
    assert_eq!(fens[0], chess::canonical_fen(FORCED_MATE_FEN));
    assert_eq!(fens[3], chess::apply_move(&fens[2], "g6g4").unwrap());
    assert!(walk_pv(&chess::start_fen(), &["e2e5"], &mut Steps::unlimited()).unwrap().is_none());
    // walk_pv does not judge the end: a quiet line is fine.
    assert!(walk_pv(&chess::start_fen(), &["e2e4"], &mut Steps::unlimited()).unwrap().is_some());
}
