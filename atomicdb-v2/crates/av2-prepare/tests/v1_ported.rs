//! v1 tests ported to av2-prepare (MPV-2.4, TB-2.2, TB-2.3, TB-3.1): the
//! preparation half of each.  v1's tests patch `tb.probe_wdl`; here the
//! prober is a closure.  The landing half (closing the child, events of the
//! closure, cascade) is the landing port's.

use av2_chess::{self as chess, mate::Verdict};
use av2_prepare::mate::{PreparedLine, prepare_mate_proofs};
use av2_prepare::tb::{ServerTables, Submitter};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const WHITE_FORCED_FEN: &str = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
const WHITE_FORCED_PV: &[&str] = &["b1g6", "h5h4", "g6g4"];
const BLACK_FORCED_FEN: &str = "6q1/4P3/3N2Pk/7N/K7/8/8/3P4 b - - 0 1";
const BLACK_FORCED_PV: &[&str] = &["g8b3", "a4a5", "b3b5"];

fn mate_line(pv: &[&str], mate: i64) -> Value {
    json!({"move": pv[0], "eval_cp": if mate > 0 { 9999 } else { -9999 }, "mate": mate, "pv": pv})
}

fn proven(parent: &str, pv: &[&str], mate: i64) -> PreparedLine {
    let p = prepare_mate_proofs(parent, &[mate_line(pv, mate)], 200_000, None, None).unwrap();
    p.lines.get(&0).cloned().expect("prepared")
}

fn assert_proven(p: PreparedLine, white: bool, pv: &[&str]) {
    match p {
        PreparedLine::Mate { winner_white, pv_rest, verdict, .. } => {
            assert_eq!(verdict, Verdict::Proven);
            assert_eq!(winner_white, white);
            assert_eq!(pv_rest, pv[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>());
        }
        other => panic!("{other:?}"),
    }
}

/// test_mate_sign.py::MateWinnerPerspectiveTests (the four quadrants; the
/// closure they then write is the landing's)
#[test]
fn every_parent_turn_and_winner_quadrant() {
    assert_proven(proven(WHITE_FORCED_FEN, WHITE_FORCED_PV, 2), true, WHITE_FORCED_PV);
    assert_proven(proven(BLACK_FORCED_FEN, BLACK_FORCED_PV, -2), false, BLACK_FORCED_PV);
    let pre_black = "6q1/4P3/3N2Pk/7N/8/K7/8/3P4 w - - 0 1";
    let pv: Vec<&str> = std::iter::once("a3a4").chain(BLACK_FORCED_PV.iter().copied()).collect();
    assert_eq!(chess::canonical_fen(&chess::apply_move(pre_black, "a3a4").unwrap()), chess::canonical_fen(BLACK_FORCED_FEN));
    assert_proven(proven(pre_black, &pv, -2), false, &pv);
    let pre_white = "4p3/8/7k/8/n7/Kp2n3/3p4/1Q6 b - - 0 1";
    let pv: Vec<&str> = std::iter::once("h6h5").chain(WHITE_FORCED_PV.iter().copied()).collect();
    assert_proven(proven(pre_white, &pv, 2), true, &pv);
}

/// test_proofs.py::ForcedMateProofTests::test_online_proof_deadline_is_shared_and_fail_safe:
/// once the shared budget is spent the proof is not tried and the verified
/// line is INCONCLUSIVE (never a dispute, never ANDOR).
#[test]
fn the_shared_budget_is_fail_safe() {
    // The child's witness has 2 plies: verifying it costs 3 steps.
    let p = prepare_mate_proofs(WHITE_FORCED_FEN, &[mate_line(WHITE_FORCED_PV, 2)], 200_000, Some(3), None).unwrap();
    match &p.lines[&0] {
        PreparedLine::Mate { verdict, worst_run, .. } => {
            assert_eq!(*verdict, Verdict::Inconclusive);
            assert_eq!(*worst_run, None);
        }
        other => panic!("{other:?}"),
    }
    assert!(p.exhausted);
    // With less, the line does not even verify and is dropped (v1: a
    // deadline hit inside verify_mate_pv).
    let p = prepare_mate_proofs(WHITE_FORCED_FEN, &[mate_line(WHITE_FORCED_PV, 2)], 200_000, Some(2), None).unwrap();
    assert!(p.lines.is_empty());
}

/// Lines that are not mate candidates: no mate score, an empty PV, an illegal
/// move, a PV that does not start with the move, a wrong-sign mate.
#[test]
fn what_is_not_a_candidate() {
    let lines = vec![
        json!({"move": "b1g6", "eval_cp": 500, "mate": null, "pv": WHITE_FORCED_PV}),
        json!({"move": "b1g6", "eval_cp": 9999, "mate": 2, "pv": []}),
        json!({"move": "a1a1", "eval_cp": 9999, "mate": 2, "pv": ["a1a1"]}),
        json!({"move": "b1b2", "eval_cp": 9999, "mate": 2, "pv": WHITE_FORCED_PV}),
        json!({"move": "b1g6", "eval_cp": -9999, "mate": -2, "pv": WHITE_FORCED_PV}),
        mate_line(WHITE_FORCED_PV, 2),
    ];
    let p = prepare_mate_proofs(WHITE_FORCED_FEN, &lines, 200_000, None, None).unwrap();
    assert_eq!(p.lines.keys().copied().collect::<Vec<_>>(), vec![5]);
}

/// The cooperative line of test_closure_trust.py from the start position:
/// it verifies, and refuting it does not fit a budget, so it is INCONCLUSIVE
/// (v1's CooperativeMateTests patch the proof to that answer).
#[test]
fn a_cooperative_line_from_the_start_is_inconclusive() {
    let parent = chess::start_fen();
    let coop = ["g1f3", "a7a6", "f3g5", "a6a5", "g5f7"];
    let p = prepare_mate_proofs(&parent, &[mate_line(&coop, 3)], 5_000, None, None).unwrap();
    match &p.lines[&0] {
        PreparedLine::Mate { verdict, winner_white, .. } => {
            assert_eq!(*verdict, Verdict::Inconclusive);
            assert!(*winner_white);
        }
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------- TB-2

const FIVE_MEN: &str = "4k3/8/8/8/8/8/8/QK6 w - - 0 1";
const SIX_MEN: &str = "4k3/8/8/8/8/8/PPP5/KQ6 w - - 0 1";

fn tables(answer: Option<i32>, max: usize) -> (ServerTables, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let t = ServerTables::new(
        move |_fen: &str, m: usize| {
            assert_eq!(m, max, "probed with the server's horizon");
            c.fetch_add(1, Ordering::SeqCst);
            answer
        },
        max,
    );
    (t, calls)
}

fn canon(f: &str) -> String {
    chess::canonical_fen(f)
}

/// test_tb_integration.py::TablebaseClosureTrustTests::test_five_piece_result_is_reprobed_and_accepted
#[test]
fn five_piece_result_is_reprobed_and_accepted() {
    let (t, calls) = tables(Some(2), 5);
    let mut ev = vec![];
    let p = t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!(2), None, None, &mut ev).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(p.wdl, 2);
    assert!(ev.is_empty());
}

/// ...::test_false_five_piece_result_is_rejected
#[test]
fn false_five_piece_result_is_rejected() {
    let (t, _) = tables(Some(-2), 5);
    let mut ev = vec![];
    assert!(t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!(2), None, None, &mut ev).is_none());
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].kind, "TB_REJECTED");
    assert_eq!(ev[0].payload["reason"], "wdl-mismatch");
    assert_eq!(ev[0].payload["server_wdl"], -2);
    assert_eq!(ev[0].payload["worker_wdl"], 2);
}

/// ...::test_untrusted_six_piece_result_is_rejected
#[test]
fn untrusted_six_piece_result_is_rejected() {
    let (t, calls) = tables(Some(2), 5);
    let mut ev = vec![];
    let visitor = Submitter { username: "visitor".into(), trusted_beyond_tables: false };
    assert!(t.prepare_tb_closure(&canon(SIX_MEN), true, &json!(2), Some(&visitor), None, &mut ev).is_none());
    assert_eq!(ev[0].payload["reason"], "untrusted-six-piece");
    assert_eq!(ev[0].payload["username"], "visitor");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// ...::test_six_piece_result_is_reprobed_with_six_piece_tables
#[test]
fn six_piece_result_is_reprobed_with_six_piece_tables() {
    let (t, calls) = tables(Some(2), 6);
    let mut ev = vec![];
    let visitor = Submitter { username: "visitor".into(), trusted_beyond_tables: false };
    assert!(t.prepare_tb_closure(&canon(SIX_MEN), true, &json!(2), Some(&visitor), None, &mut ev).is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// ...::test_server_tables_settle_a_searched_six_piece_position
#[test]
fn server_tables_settle_a_searched_six_piece_position() {
    let (t, _) = tables(Some(2), 6);
    let mut ev = vec![];
    let p = t.prepare_server_tb_closure(&canon(SIX_MEN), true, &mut ev).unwrap();
    assert_eq!(p.wdl, 2);
}

/// ...::test_server_tables_leave_positions_beyond_them_alone
#[test]
fn server_tables_leave_positions_beyond_them_alone() {
    let (t, calls) = tables(Some(2), 5);
    let mut ev = vec![];
    assert!(t.prepare_server_tb_closure(&canon(SIX_MEN), true, &mut ev).is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// ...::test_trusted_six_piece_result_is_accepted
#[test]
fn trusted_six_piece_result_is_accepted() {
    let (t, _) = tables(Some(2), 5);
    let mut ev = vec![];
    let owner = Submitter { username: "belzedar".into(), trusted_beyond_tables: true };
    assert!(t.prepare_tb_closure(&canon(SIX_MEN), true, &json!(2), Some(&owner), None, &mut ev).is_some());
}

/// tests.py::TablebaseTests::test_close_by_tb_rejects_castling (and closed
/// positions are left alone silently), plus the TB-2.2 gaps: an invalid WDL
/// and an unavailable probe.
#[test]
fn shapes_and_invalid_values() {
    let (t, _) = tables(None, 5);
    let mut ev = vec![];
    assert!(t.prepare_tb_closure(&canon("r3k3/8/8/8/8/8/8/4K3 b q - 0 1"), true, &json!(2), None, None, &mut ev).is_none());
    assert!(t.prepare_tb_closure(&canon(FIVE_MEN), false, &json!(2), None, None, &mut ev).is_none());
    assert!(ev.is_empty());
    assert!(t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!("x"), None, None, &mut ev).is_none());
    assert_eq!(ev[0].payload["reason"], "invalid-wdl");
    assert_eq!(ev[0].payload["worker_wdl"], 99);
    assert!(t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!(1), None, None, &mut ev).is_none());
    assert_eq!(ev[1].payload["reason"], "server-probe-unavailable");
    assert_eq!(ev[1].payload["server_wdl"], Value::Null);
    // dtz is additive and optional (v1's rule: the worker's DTZ as sent).
    let (t, _) = tables(Some(2), 5);
    let t = t.with_worker_dtz();
    let p = t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!("2"), None, Some(&json!(7)), &mut ev).unwrap();
    assert_eq!((p.wdl, p.dtz, p.dtz_verified), (2, Some(7), false));
    // v2's default (finding 2(a)): the margin is the server's own DTZ, and
    // these tables answer WDL only, so the worker's 7 buys nothing.
    let (t, _) = tables(Some(2), 5);
    let p = t.prepare_tb_closure(&canon(FIVE_MEN), true, &json!("2"), None, Some(&json!(7)), &mut ev).unwrap();
    assert_eq!((p.wdl, p.dtz, p.dtz_verified), (2, None, true));
}

// ---------------------------------------------------------------- TB-3.1

const TB_PARENT: &str = "4k3/8/8/n6b/8/8/8/R2QK3 w - - 0 1";
const TB_LINE: &[&str] = &["d1d2", "e8f7", "a1a5"];
const QUIET_PARENT: &str = "4k3/8/8/7b/8/8/8/3QK3 w - - 0 1";
const QUIET_LINE: &[&str] = &["d1d2", "e8f7", "d2d3"];

fn after(fen: &str, moves: &[&str]) -> String {
    let mut f = fen.to_string();
    for m in moves {
        f = chess::apply_move(&f, m).unwrap();
    }
    f
}

fn tb_line(pv: &[&str], ev: i64) -> Value {
    json!({"move": pv[0], "eval_cp": ev, "mate": null, "pv": pv})
}

/// Tables that answer `wdl` for `end` only.
fn tables_for(end: String, wdl: i32) -> ServerTables {
    ServerTables::new(move |fen: &str, _m: usize| (fen == end).then_some(wdl), 6)
}

/// test_closure_trust.py::TablebaseLineTests::test_a_line_into_a_won_ending_closes_like_a_mate_line (preparation half)
#[test]
fn a_line_into_a_won_ending_is_a_tb_line() {
    let t = tables_for(after(TB_PARENT, TB_LINE), -2);
    let p = prepare_mate_proofs(&canon(TB_PARENT), &[tb_line(TB_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    // Rxa5 resets the clock, Kf7 spends one ply.
    assert_eq!(p.lines[&0], PreparedLine::TbLine { winner_white: true, pv_rest: vec!["e8f7".into(), "a1a5".into()], slack: 99 });
    assert_eq!(p.lines[&0].verdict_v1(), "TB_LINE");
    assert!(p.events.is_empty());
}

/// ...::test_a_wrong_sign_claim_is_refused
#[test]
fn a_wrong_sign_claim_is_refused() {
    let t = tables_for(after(TB_PARENT, TB_LINE), 2);
    let p = prepare_mate_proofs(&canon(TB_PARENT), &[tb_line(TB_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    assert!(p.lines.is_empty());
    assert_eq!(p.events.len(), 1);
    assert_eq!(p.events[0].kind, "TB_LINE_REJECTED");
    assert_eq!(p.events[0].payload["reason"], "wdl-contradicts-claim");
    assert_eq!(p.events[0].payload["claimed"], "WHITE_WIN");
    assert_eq!(p.events[0].payload["key"], chess::key_of(TB_PARENT).to_hex());
}

/// ...::test_a_drawn_ending_is_refused
#[test]
fn a_drawn_ending_is_refused() {
    let t = tables_for(after(TB_PARENT, TB_LINE), 0);
    let p = prepare_mate_proofs(&canon(TB_PARENT), &[tb_line(TB_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    assert!(p.lines.is_empty());
}

/// ...::test_a_score_short_of_a_decided_result_claims_nothing
#[test]
fn a_score_short_of_a_decided_result_claims_nothing() {
    let t = tables_for(after(TB_PARENT, TB_LINE), -2);
    let p = prepare_mate_proofs(&canon(TB_PARENT), &[tb_line(TB_LINE, 350)], 200_000, None, Some(&t)).unwrap();
    assert!(p.lines.is_empty());
    assert!(p.events.is_empty());
}

/// ...::test_a_quiet_move_into_the_ending_is_refused
#[test]
fn a_quiet_move_into_the_ending_is_refused() {
    let t = tables_for(after(QUIET_PARENT, QUIET_LINE), -2);
    let p = prepare_mate_proofs(&canon(QUIET_PARENT), &[tb_line(QUIET_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    assert!(p.lines.is_empty());
    assert_eq!(p.events[0].payload["reason"], "fifty-move-margin");
    assert_eq!(p.events[0].payload["plies"], 3);
    // The child is already in the tables: no entry to check.
    assert!(p.events[0].payload.get("entry_ply").is_none());
}

// Not v1: TB-3.1 at the tables' entry (`AV2_TB_LINE_ENTRY`, jean's
// fifty-move question of 21-Dec-2026).  Seven men; Rxa5 enters the tables
// (five men), then the line ends on two quiet moves.
const ENTRY_PARENT: &str = "4k3/8/8/n6b/8/8/6P1/R2QK3 w - - 0 1";
const ENTRY_LINE: &[&str] = &["d1d2", "e8f7", "a1a5", "f7e6", "d2d3"];

/// Tables that answer `end_wdl` at the line's end and `entry_wdl` where it
/// enters them.
fn entry_tables(end_wdl: i32, entry_wdl: i32) -> ServerTables {
    let (end, entry) = (canon(&after(ENTRY_PARENT, ENTRY_LINE)), canon(&after(ENTRY_PARENT, &ENTRY_LINE[..3])));
    ServerTables::new(
        move |fen: &str, _m: usize| {
            if fen == end {
                Some(end_wdl)
            } else if fen == entry {
                Some(entry_wdl)
            } else {
                None
            }
        },
        6,
    )
}

#[test]
fn a_line_refused_at_its_end_says_what_its_entry_would_give() {
    let t = entry_tables(-2, -2);
    let p = prepare_mate_proofs(&canon(ENTRY_PARENT), &[tb_line(ENTRY_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    assert!(p.lines.is_empty(), "off by default");
    let e = &p.events[0].payload;
    assert_eq!(e["reason"], "fifty-move-margin");
    assert_eq!(e["plies"], 5);
    assert_eq!(e["entry_ply"], 3);
    assert_eq!(e["entry_wdl"], -2);
    assert_eq!(e["entry_would_stand"], true);
}

#[test]
fn with_the_entry_check_the_line_stands_up_to_where_it_enters_the_tables() {
    let t = entry_tables(-2, -2).with_tb_line_entry(true);
    let p = prepare_mate_proofs(&canon(ENTRY_PARENT), &[tb_line(ENTRY_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
    // Rxa5 resets the clock, Kf7 spends one ply; the quiet tail is gone.
    assert_eq!(p.lines[&0], PreparedLine::TbLine { winner_white: true, pv_rest: vec!["e8f7".into(), "a1a5".into()], slack: 99 });
    assert!(p.events.is_empty());
}

#[test]
fn the_entry_check_needs_the_tables_to_agree_where_the_line_enters() {
    for entry_wdl in [0, 1, 2] {
        let t = entry_tables(-2, entry_wdl).with_tb_line_entry(true);
        let p = prepare_mate_proofs(&canon(ENTRY_PARENT), &[tb_line(ENTRY_LINE, 9500)], 200_000, None, Some(&t)).unwrap();
        assert!(p.lines.is_empty(), "entry wdl {entry_wdl}");
        assert_eq!(p.events[0].payload["entry_wdl"], entry_wdl);
        assert_eq!(p.events[0].payload["entry_would_stand"], false);
    }
}

/// The zeroing oracle agrees with v1's `is_zeroing` fixtures
/// (test_clock_slack.py::ZeroingTests through the `Zeroing` trait).
#[test]
fn the_engine_zeroing_oracle() {
    use av2_model::Move;
    use av2_rules::exact::Zeroing;
    let mut z = av2_prepare::FsfZeroing;
    let s = chess::start_fen();
    assert!(z.is_zeroing(&s, Move::parse("e2e4").unwrap()));
    assert!(!z.is_zeroing(&s, Move::parse("g1f3").unwrap()));
    assert!(z.is_zeroing("4k3/8/8/3p4/4P3/8/8/4K3 w - - 0 1", Move::parse("e4d5").unwrap()));
    assert!(!z.is_zeroing("8/8/8/8/8/8/1k6/K6Q w - - 0 1", Move::parse("h1h2").unwrap()));
}

/// The owner's budget (28-Nov): the work of the repository's 2.5 s.
#[test]
fn the_default_budget_is_the_owners() {
    assert_eq!(av2_prepare::mate::ONLINE_MATE_PROOF_STEPS, 140_000);
    let p = av2_prepare::mate::prepare_mate_proofs_default(WHITE_FORCED_FEN, &[mate_line(WHITE_FORCED_PV, 2)], None).unwrap();
    assert_proven(p.lines[&0].clone(), true, WHITE_FORCED_PV);
    assert!(!p.exhausted);
}
