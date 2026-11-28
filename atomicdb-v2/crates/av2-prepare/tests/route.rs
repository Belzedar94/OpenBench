//! TB-2.5: routing a delivered search (`apply_job`'s preparation).
//! test_tb_integration.py::TablebaseClosureTrustTests::test_false_five_piece_result_is_rejected
//! (through the job), test_tb_on_pick.py (server tables first).

use av2_chess as chess;
use av2_prepare::mate::PreparedLine;
use av2_prepare::route::{Routed, route_landing};
use av2_prepare::tb::ServerTables;
use serde_json::json;

const FIVE_MEN: &str = "4k3/8/8/8/8/8/8/QK6 w - - 0 1";

#[test]
fn a_worker_wdl_the_server_refutes_rejects_the_whole_job() {
    let t = ServerTables::new(|_: &str, _: usize| Some(-2), 5);
    let mut ev = vec![];
    let lines = vec![json!({"move": "a1a8", "eval_cp": 9999, "mate": 1, "pv": ["a1a8"]})];
    let r = route_landing(&chess::canonical_fen(FIVE_MEN), true, Some(&json!(2)), None, None, &lines, Some(&t), None, &mut ev).unwrap();
    assert_eq!(r, Routed::WorkerTb(None));
    assert_eq!(ev[0].payload["reason"], "wdl-mismatch");
}

#[test]
fn the_server_tables_come_before_the_lines() {
    let t = ServerTables::new(|_: &str, _: usize| Some(2), 5);
    let mut ev = vec![];
    let r = route_landing(&chess::canonical_fen(FIVE_MEN), true, None, None, None, &[], Some(&t), None, &mut ev).unwrap();
    assert!(matches!(r, Routed::ServerTb(p) if p.wdl == 2));
}

#[test]
fn an_ordinary_landing_is_normalised_and_prepared() {
    let fen = "4p3/8/8/7k/n7/Kp2n3/3p4/1Q6 w - - 0 1";
    let lines = vec![json!({"move": "b1g6", "eval_cp": 9999, "mate": 2, "pv": ["b1g6", "h5h4", "g6g4"]})];
    let mut ev = vec![];
    let t = ServerTables::new(|_: &str, _: usize| None, 5);
    let r = route_landing(&chess::canonical_fen(fen), true, None, None, None, &lines, Some(&t), None, &mut ev).unwrap();
    let Routed::Lines { lines, prepared } = r else { panic!("lines expected") };
    assert_eq!(lines.len(), 1);
    assert!(matches!(&prepared.lines[&0], PreparedLine::Mate { verdict: chess::mate::Verdict::Proven, .. }));
}
