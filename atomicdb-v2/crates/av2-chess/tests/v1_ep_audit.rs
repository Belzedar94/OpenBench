//! `test_clock_slack.py::EnPassantAuditTests` (POS-1): the movegen's raw
//! en-passant square and `logic.audit_en_passant`, ported by rules-core.
//! The audit reads raw stored FENs, so the fixtures are the movegen's own
//! FEN after the double step (`pf.get_fen(VARIANT, before, [move])`).

use av2_chess as chess;

const EP_ORDINARY: &str = "7k/8/8/8/3p4/8/4P3/4K3 w - - 0 1";
/// Same, but capturing would explode Black's own king.
const EP_OWN_KING: &str = "8/8/8/8/3p4/3k4/4P3/6K1 w - - 0 1";
/// Same, but the capturing pawn is pinned on the d-file.
const EP_PINNED: &str = "3k4/8/8/8/3p4/8/4P3/3RK3 w - - 0 1";

/// `_raw(before, move='e2e4')`.
fn raw(before: &str) -> String {
    chess::fen_after(before, "e2e4").unwrap()
}

/// test_clock_slack.py::EnPassantAuditTests::test_a_legal_capture_is_not_a_phantom
#[test]
fn a_legal_capture_is_not_a_phantom() {
    let v = chess::audit_en_passant(&raw(EP_ORDINARY)).unwrap().unwrap();
    assert_eq!(v.square, "e3");
    assert_eq!(v.legal_moves, vec!["d4e3".to_string()]);
    assert!(!v.phantom);
}

/// test_clock_slack.py::EnPassantAuditTests::test_a_pinned_capturing_pawn_still_makes_it_emit_one
#[test]
fn a_pinned_capturing_pawn_still_makes_it_emit_one() {
    assert!(chess::audit_en_passant(&raw(EP_PINNED)).unwrap().unwrap().phantom);
}

/// test_clock_slack.py::EnPassantAuditTests::test_an_atomic_self_explosion_still_makes_it_emit_one
#[test]
fn an_atomic_self_explosion_still_makes_it_emit_one() {
    let v = chess::audit_en_passant(&raw(EP_OWN_KING)).unwrap().unwrap();
    assert_eq!(v.square, "e3");
    assert!(v.legal_moves.is_empty());
    assert!(v.phantom);
}

/// test_clock_slack.py::EnPassantAuditTests::test_no_adjacent_enemy_pawn_drops_the_square_correctly
#[test]
fn no_adjacent_enemy_pawn_drops_the_square_correctly() {
    let after = chess::apply_move(&chess::start_fen(), "e2e4").unwrap();
    assert_eq!(chess::audit_en_passant(&after).unwrap(), None);
}

/// test_clock_slack.py::EnPassantAuditTests::test_the_canonicalizer_now_folds_the_two_keys_into_one
#[test]
fn the_canonicalizer_now_folds_the_two_keys_into_one() {
    let phantom = raw(EP_OWN_KING);
    let fields: Vec<&str> = phantom.split_whitespace().collect();
    let without = format!("{} - 0 1", fields[..3].join(" "));
    assert_eq!(chess::key_of(&phantom), chess::key_of(&without));
    assert_eq!(phantom.split_whitespace().next(), without.split_whitespace().next());
}
