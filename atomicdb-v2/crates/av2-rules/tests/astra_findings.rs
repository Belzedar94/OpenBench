//! Finding 1 of the 20-Dec second opinion (GPT 6.3 Astra): the grade, the
//! witness and the distance of a MINIMAX win can come from a child that does
//! not support the win.
//!
//! The cascade decides the status from `supporting_status` (CAS-1.2: a
//! decisive child through a quiet move without clock margin counts as
//! UNKNOWN), but `minimax_proof` (CAS-3.1), `minimax_witness` (CAS-1.3) and
//! the winner filter of `mate_distance_refresh` (DTM-1) read the children's
//! raw statuses.  A parent can then carry the ANDOR grade, the best move and
//! the mate distance of a child that, by the rule that closed it, does not
//! hold the win up.  The slack (DTM-5.10) is already right: an edge that does
//! not support gives a slack of 0, so it never wins the max.
//!
//! The proposed rule is `config::supporting_winners` (`AV2_SUPPORTING_WINNERS`),
//! off until jean decides (semantics freeze).  The switch is process-wide, so
//! both settings are checked in one test.

use av2_model::{Closure, Core, Proof, Status};
use av2_rules::config::set_supporting_winners;
use av2_rules::conv::is_verified;
use av2_rules::testkit::{Fixture, START_FEN};

use Closure::{MatePv, Minimax};
use Status::WhiteWin;

/// White to move with two winning replies: g1f3, verified but a quiet move
/// into a child with no clock margin (it cannot support the win), and e2e4,
/// engine grade through a pawn move (the counter resets: it does).
fn two_winners() -> Core {
    let mut f = Fixture::new();
    let parent = f.pos(START_FEN);
    f.expand_opening(parent);
    let quiet = f.edge_child(parent, "g1f3");
    f.closed(quiet, WhiteWin, MatePv, Proof::AndOr, Some(1), Some(0), "");
    let pawn = f.edge_child(parent, "e2e4");
    f.closed(pawn, WhiteWin, MatePv, Proof::Engine, Some(5), None, "");
    f.cascade(&[quiet, pawn]);
    let c = f.core(parent);
    // The win itself is right either way: e2e4 holds it up.
    assert_eq!((c.status(), c.closure()), (WhiteWin, Minimax));
    assert_eq!(c.slack(), Some(100));
    c
}

#[test]
fn a_child_that_cannot_support_the_win_gives_it_neither_grade_nor_witness() {
    // Today (v1's rule): grade, move and distance are g1f3's, and the parent
    // counts as verified for its own parents.
    set_supporting_winners(false);
    let c = two_winners();
    assert_eq!((c.proof(), c.best_move.to_uci().as_str(), c.mate()), (Proof::AndOr, "g1f3", Some(2)));
    assert!(is_verified(&c));

    // Proposed: only the child that supports the win speaks for it.
    set_supporting_winners(true);
    let c = two_winners();
    assert_eq!((c.proof(), c.best_move.to_uci().as_str(), c.mate()), (Proof::Engine, "e2e4", Some(6)));
    assert!(!is_verified(&c));
    set_supporting_winners(false);
}
