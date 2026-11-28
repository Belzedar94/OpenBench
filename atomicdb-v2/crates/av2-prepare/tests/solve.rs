//! `test_solve.py::CertificateVerifierTests` (SOL-1.1..SOL-1.4), all 21,
//! one test each, plus the v2 additions.

mod common;

use av2_prepare::container::{MAX_TEXT_BYTES, compress, decompress};
use av2_prepare::rejection::Rejection;
use av2_prepare::solve::Report;
use common::*;

/// `verify_certificate`'s keyword arguments.
#[derive(Clone, Copy)]
struct SolveLimits {
    max_nodes: u64,
    max_depth: usize,
    max_fanout: usize,
}

impl Default for SolveLimits {
    fn default() -> Self {
        SolveLimits {
            max_nodes: av2_prepare::solve::MAX_NODES,
            max_depth: av2_prepare::solve::MAX_DEPTH,
            max_fanout: av2_prepare::solve::MAX_FANOUT,
        }
    }
}

fn verify_certificate(text: &str, root: Option<&str>, goal: Option<&str>, l: SolveLimits) -> Result<Report, Rejection> {
    av2_prepare::solve::verify(text, root, goal, l.max_nodes, l.max_depth, l.max_fanout)
}

fn verify(text: &str, root: Option<&str>, goal: Option<&str>) -> Result<Report, Rejection> {
    verify_certificate(text, root, goal, SolveLimits::default())
}

fn rejects(r: Result<Report, Rejection>, fragment: &str) {
    match r {
        Ok(rep) => panic!("accepted ({rep:?}), wanted {fragment:?}"),
        Err(e) => assert!(e.message.contains(fragment), "{:?} does not contain {fragment:?}", e.message),
    }
}

#[test]
fn test_a_real_certificate_verifies() {
    let r = verify(MATE_IN_ONE_CERT, Some(MATE_IN_ONE_FEN), Some("WHITE_WIN")).unwrap();
    assert_eq!(r.nodes, 2);
    assert_eq!(r.goal, "WHITE_WIN");
    assert_eq!(r.worst_reversible_run, 0);
    assert_eq!(r.clock_slack, 100);
    assert_eq!(r.depth, 1);
    assert_eq!(r.root, MATE_IN_ONE_FEN);
}

#[test]
fn test_a_deep_certificate_with_real_and_branching_verifies() {
    let r = verify(DEEP_CERT, Some(DEEP_FEN), Some("WHITE_WIN")).unwrap();
    assert_eq!(r.nodes, 40);
    assert!(r.depth > 4);
}

#[test]
fn test_a_certificate_for_another_position_is_rejected() {
    rejects(verify(MATE_IN_ONE_CERT, Some(DEEP_FEN), None), "different position");
}

#[test]
fn test_a_certificate_for_another_goal_is_rejected() {
    rejects(verify(MATE_IN_ONE_CERT, None, Some("BLACK_WIN")), "different goal");
}

#[test]
fn test_a_foreign_ruleset_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace(av2_chess::RULESET_ID, "some-other-rules");
    let e = verify(&text, None, None).unwrap_err();
    assert_eq!(e.message, "certificate ruleset 'some-other-rules' is not 'atomic-fide-claim-v1'");
}

#[test]
fn test_an_illegal_witness_move_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace("O a1g7", "O a1b3");
    let e = verify(&text, None, None).unwrap_err();
    assert_eq!(e.message, "illegal witness move 'a1b3'");
}

#[test]
fn test_an_incomplete_and_node_is_rejected() {
    let text = DEEP_CERT.replace("A 5 g7g6 h7h6 g7g5 h7h5 h8g8", "A 4 g7g6 h7h6 g7g5 h7h5");
    let e = verify(&text, Some(DEEP_FEN), None).unwrap_err();
    assert_eq!(e.message, "AND node does not cover exactly the legal replies (missing=['h8g8'], extra=[])");
}

#[test]
fn test_an_and_node_with_an_extra_move_is_rejected() {
    let text = DEEP_CERT.replace("A 1 a8d8", "A 2 a8d8 a8a1");
    rejects(verify(&text, Some(DEEP_FEN), None), "exactly");
}

#[test]
fn test_a_duplicated_reply_is_rejected() {
    let text = DEEP_CERT.replace("A 1 a8d8", "A 2 a8d8 a8d8");
    rejects(verify(&text, Some(DEEP_FEN), None), "repeats");
}

#[test]
fn test_a_non_terminal_leaf_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace("O a1g7\nT explosion", "O a1a2\nT explosion");
    rejects(verify(&text, None, None), "not terminal");
}

#[test]
fn test_swapping_or_and_and_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace("O a1g7", "A 1 a1g7");
    rejects(verify(&text, None, None), "AND node");
}

#[test]
fn test_a_truncated_certificate_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace("T explosion\n", "");
    rejects(verify(&text, None, None), "ended before");
}

#[test]
fn test_trailing_content_is_rejected() {
    let text = format!("{MATE_IN_ONE_CERT}O a1a2\n");
    rejects(verify(&text, None, None), "trailing");
}

#[test]
fn test_a_wrong_node_count_is_rejected() {
    let text = MATE_IN_ONE_CERT.replace("nodes 2", "nodes 3");
    rejects(verify(&text, None, None), "node count does not match");
}

#[test]
fn test_a_repetition_inside_the_proof_is_rejected() {
    let text = "# atomicdb-proof/1
ruleset atomic-fide-claim-v1
goal WHITE_WIN
root 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1
nodes 4
---
O a1a2
A 2 g7g6 g7g5
O a2a1
T mate
O a2a1
T mate
";
    assert!(verify(text, None, None).is_err());
}

#[test]
fn test_the_node_limit_is_enforced() {
    rejects(verify_certificate(DEEP_CERT, Some(DEEP_FEN), None, SolveLimits { max_nodes: 5, ..Default::default() }), "node limit");
}

#[test]
fn test_the_depth_limit_is_enforced() {
    rejects(verify_certificate(DEEP_CERT, Some(DEEP_FEN), None, SolveLimits { max_depth: 2, ..Default::default() }), "depth limit");
}

#[test]
fn test_the_fanout_limit_is_enforced() {
    rejects(verify_certificate(DEEP_CERT, Some(DEEP_FEN), None, SolveLimits { max_fanout: 2, ..Default::default() }), "fan-out");
}

#[test]
fn test_a_decompression_bomb_is_refused() {
    let bomb = compress(&vec![b'A'; 16 * 1024 * 1024]);
    let e = decompress(Some(&bomb), 1024).unwrap_err();
    assert!(e.message.contains("uncompressed limit"));
}

#[test]
fn test_garbage_is_not_gzip() {
    let e = decompress(Some(b"not actually gzip at all"), MAX_TEXT_BYTES).unwrap_err();
    assert!(e.message.contains("valid gzip"));
}

#[test]
fn test_an_unknown_format_is_refused() {
    rejects(verify("# atomicdb-proof/99\n---\n", None, None), "unknown certificate format");
}

// ---- v2 additions -------------------------------------------------------

#[test]
fn an_invalid_root_never_reaches_the_movegen() {
    let text = MATE_IN_ONE_CERT.replace("root 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1", "root 7k/6p1/8/8/8/8/8/Q3K3 w - - x 1");
    let e = verify(&text, None, None).unwrap_err();
    assert_eq!(e.message, av2_prepare::solve::INVALID_ROOT);
    // with an expected root, a different board is "a different position" first
    let text = MATE_IN_ONE_CERT.replace("root 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1", "root zz w - - 0 1");
    assert_eq!(verify(&text, Some(MATE_IN_ONE_FEN), None).unwrap_err().message, "certificate proves a different position");
}

#[test]
fn the_fifty_move_horizon_is_measured_on_the_branch() {
    let at = MATE_IN_ONE_CERT.replace("Q3K3 w - - 0 1", "Q3K3 w - - 99 50");
    assert!(verify(&at, Some(MATE_IN_ONE_FEN), None).is_ok());
    let over = MATE_IN_ONE_CERT.replace("Q3K3 w - - 0 1", "Q3K3 w - - 100 50");
    assert_eq!(verify(&over, Some(MATE_IN_ONE_FEN), None).unwrap_err().message, "branch reaches the fifty-move horizon before the goal");
}

#[test]
fn compressed_round_trip_verifies() {
    let blob = compress(MATE_IN_ONE_CERT.as_bytes());
    let text = decompress(Some(&blob), MAX_TEXT_BYTES).unwrap();
    assert!(verify(&text, Some(MATE_IN_ONE_FEN), Some("WHITE_WIN")).is_ok());
}
