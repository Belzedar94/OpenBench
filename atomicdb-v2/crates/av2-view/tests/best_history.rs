//! The explorer's history (jean_heibig, 10-Dec-2026): among the
//! transpositions into a position, the line from the start position that
//! loses the fewest centipawns wins; when it cannot be found, the
//! breadth-first line stands.

use av2_model::PosId;
use av2_rules::testkit::{Fixture, play};
use av2_view::lineage::{best_line_to_root, line_to_root};

/// `1. Nf3 Nf6 2. Nc3` and `1. Nc3 Nf6 2. Nf3` into the same position,
/// the first moves valued `nf3` and `nc3` from White's side.
fn two_orders(nf3: i16, nc3: i16) -> (Fixture, PosId) {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let a1 = f.child(root, "g1f3");
    let a2 = f.child(a1, "g8f6");
    let target = f.child(a2, "b1c3");
    let b1 = f.child(root, "b1c3");
    let b2 = f.child(b1, "g8f6");
    f.edge(b2, "g1f3", target);
    f.set(a1, |c| c.eval_cp = nf3);
    f.set(b1, |c| c.eval_cp = nc3);
    for p in [a2, b2, target] {
        f.set(p, |c| c.eval_cp = 40);
    }
    (f, target)
}

#[test]
fn the_history_skips_the_blunder_whichever_order_it_is() {
    let (f, target) = two_orders(50, -300);
    let l = best_line_to_root(&f.g, target, 64).unwrap();
    assert!(l.from_root());
    assert_eq!(l.ucis(), ["g1f3", "g8f6", "b1c3"]);

    let (f, target) = two_orders(-300, 50);
    let l = best_line_to_root(&f.g, target, 64).unwrap();
    assert_eq!(l.ucis(), ["b1c3", "g8f6", "g1f3"]);
}

#[test]
fn black_losses_count_from_blacks_side() {
    // Both White moves equal; Black's reply on one side throws a piece.
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let a1 = f.child(root, "g1f3");
    let a2 = f.child(a1, "g8f6");
    let a2bad = f.child(a1, "b8c6");
    let target = f.child(a2, "b1c3");
    let b1 = f.child(root, "b1c3");
    let b2 = f.child(b1, "g8f6");
    let b2good = f.child(b1, "e7e5");
    f.edge(b2, "g1f3", target);
    for (p, v) in [(a1, 30), (b1, 30), (a2, 40), (a2bad, 400), (b2, 400), (b2good, 40), (target, 40)] {
        f.set(p, |c| c.eval_cp = v);
    }
    // ...Nf6 is Black's best after Nf3 but a blunder after Nc3.
    let l = best_line_to_root(&f.g, target, 64).unwrap();
    assert_eq!(l.ucis(), ["g1f3", "g8f6", "b1c3"]);
}

#[test]
fn a_disconnected_fragment_keeps_the_breadth_first_line() {
    let mut f = Fixture::new();
    let top = f.pos(&play(&av2_chess::start_fen(), "g1f3"));
    let target = f.child(top, "g8f6");
    assert_eq!(best_line_to_root(&f.g, target, 64), line_to_root(&f.g, target, 64));
}

#[test]
fn the_start_position_is_its_own_history() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let l = best_line_to_root(&f.g, root, 64).unwrap();
    assert!(l.steps.is_empty() && l.from_root());
}
