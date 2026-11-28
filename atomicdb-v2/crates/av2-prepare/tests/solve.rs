//! test_solve.py::CertificateVerifierTests ported (SOL-1.1 to SOL-1.4).  The
//! fixtures are the engine's own `solve` output, byte for byte.

use av2_prepare::solve::{MAX_TEXT_BYTES, compress, decompress, verify_certificate, verify_certificate_limits};

const MATE_IN_ONE_FEN: &str = "7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1";
const MATE_IN_ONE_CERT: &str = "# atomicdb-proof/1\nruleset atomic-fide-claim-v1\ngoal WHITE_WIN\nroot 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1\nnodes 2\n---\nO a1g7\nT explosion\n";
const DEEP_FEN: &str = "r6k/6pp/8/8/8/8/6PP/3QK2R w K - 0 1";
const DEEP_CERT: &str = include_str!("fixtures/deep_cert.txt");

fn rejects(text: &str, root: Option<&str>, goal: Option<&str>, needle: &str) {
    let e = verify_certificate(text, root, goal).expect_err("must be rejected");
    assert!(e.0.contains(needle), "{e} does not say {needle:?}");
}

#[test]
fn a_real_certificate_verifies() {
    let r = verify_certificate(MATE_IN_ONE_CERT, Some(MATE_IN_ONE_FEN), Some("WHITE_WIN")).unwrap();
    assert_eq!(r.nodes, 2);
    assert_eq!(r.goal, "WHITE_WIN");
    assert_eq!(r.worst_reversible_run, 0);
    assert_eq!(r.clock_slack, 100);
}

#[test]
fn a_deep_certificate_with_real_and_branching_verifies() {
    let r = verify_certificate(DEEP_CERT, Some(DEEP_FEN), Some("WHITE_WIN")).unwrap();
    assert_eq!(r.nodes, 40);
    assert!(r.depth > 4);
}

#[test]
fn another_position_or_goal_or_ruleset_is_rejected() {
    rejects(MATE_IN_ONE_CERT, Some(DEEP_FEN), None, "different position");
    rejects(MATE_IN_ONE_CERT, None, Some("BLACK_WIN"), "different goal");
    rejects(&MATE_IN_ONE_CERT.replace("atomic-fide-claim-v1", "some-other-rules"), None, None, "ruleset");
}

#[test]
fn lies_in_the_tree_are_rejected() {
    rejects(&MATE_IN_ONE_CERT.replace("O a1g7", "O a1b3"), None, None, "illegal");
    rejects(&DEEP_CERT.replace("A 5 g7g6 h7h6 g7g5 h7h5 h8g8", "A 4 g7g6 h7h6 g7g5 h7h5"), Some(DEEP_FEN), None, "does not cover exactly");
    rejects(&DEEP_CERT.replace("A 1 a8d8", "A 2 a8d8 a8a1"), Some(DEEP_FEN), None, "exactly");
    rejects(&DEEP_CERT.replace("A 1 a8d8", "A 2 a8d8 a8d8"), Some(DEEP_FEN), None, "repeats");
    rejects(&MATE_IN_ONE_CERT.replace("O a1g7\nT explosion", "O a1a2\nT explosion"), None, None, "not terminal");
    rejects(&MATE_IN_ONE_CERT.replace("O a1g7", "A 1 a1g7"), None, None, "AND node");
    rejects(&MATE_IN_ONE_CERT.replace("T explosion\n", ""), None, None, "ended before");
    rejects(&format!("{MATE_IN_ONE_CERT}O a1a2\n"), None, None, "trailing");
    rejects(&MATE_IN_ONE_CERT.replace("nodes 2", "nodes 3"), None, None, "node count does not match");
    rejects("# atomicdb-proof/99\n---\n", None, None, "unknown certificate format");
}

#[test]
fn a_repetition_inside_the_proof_is_rejected() {
    let text = "# atomicdb-proof/1\nruleset atomic-fide-claim-v1\ngoal WHITE_WIN\nroot 7k/6p1/8/8/8/8/8/Q3K3 w - - 0 1\nnodes 4\n---\nO a1a2\nA 2 g7g6 g7g5\nO a2a1\nT mate\nO a2a1\nT mate\n";
    assert!(verify_certificate(text, None, None).is_err());
}

#[test]
fn the_limits_are_enforced() {
    let e = verify_certificate_limits(DEEP_CERT, Some(DEEP_FEN), None, 5, 512, 256).unwrap_err();
    assert!(e.0.contains("node limit"));
    let e = verify_certificate_limits(DEEP_CERT, Some(DEEP_FEN), None, 2_000_000, 2, 256).unwrap_err();
    assert!(e.0.contains("depth limit"));
    let e = verify_certificate_limits(DEEP_CERT, Some(DEEP_FEN), None, 2_000_000, 512, 2).unwrap_err();
    assert!(e.0.contains("fan-out"));
}

#[test]
fn the_container() {
    let bomb = compress(&"A".repeat(16 * 1024 * 1024));
    assert!(decompress(Some(&bomb), 1024).unwrap_err().0.contains("uncompressed limit"));
    assert!(decompress(Some(b"not actually gzip at all"), MAX_TEXT_BYTES).unwrap_err().0.contains("valid gzip"));
    assert!(decompress(None, MAX_TEXT_BYTES).unwrap_err().0.contains("empty"));
    assert_eq!(decompress(Some(&compress(MATE_IN_ONE_CERT)), MAX_TEXT_BYTES).unwrap(), MATE_IN_ONE_CERT);
}
