//! rhaxier, 9-Dec: an open position whose only linked replies are proven
//! losses has no `best_move`; a lost position keeps pointing at a defence.

use av2_model::{Closure, Move, PosId, Proof, Status};
use av2_rules::testkit::Fixture;
use av2_view::lines::LineBudget;
use av2_view::moves::{arrow_move, child_moves};
use av2_view::source::{Bare, Pos};

/// 1.c3 Nf6 2.f3 e6 3.Qa4, Black to move (the reported position).
const FEN: &str = "rnbqkb1r/pppp1ppp/4pn2/8/Q7/2P2P2/PP1PP1PP/RNB1KBNR b KQkq - 1 3";
const LOSSES: [&str; 4] = ["e8e7", "f6d5", "f8d6", "f8e7"];

fn position(edit: impl FnOnce(&mut av2_model::Core)) -> (Fixture, PosId) {
    let mut f = Fixture::new();
    let parent = f.pos(FEN);
    f.set(parent, edit);
    for uci in LOSSES {
        let child = f.child(parent, uci);
        f.set(child, |c| c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None));
    }
    (f, parent)
}

fn arrow(f: &Fixture, parent: PosId) -> Option<String> {
    let p = Pos::load(&f.g, parent);
    let rows = child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table());
    assert!(rows.iter().all(|r| r.tier == 0), "every linked reply is a proven loss");
    arrow_move(&rows, &p)
}

#[test]
fn an_open_position_never_points_at_a_proven_loss() {
    let (f, parent) = position(|_| {});
    assert_eq!(arrow(&f, parent), None);
}

#[test]
fn a_stored_best_move_that_is_a_proven_loss_stays_quiet() {
    let (f, parent) = position(|c| c.best_move = Move::parse("f8e7").unwrap());
    assert_eq!(arrow(&f, parent), None);
}

#[test]
fn a_lost_position_still_points_at_a_defence() {
    let (f, parent) = position(|c| c.set_status(Status::WhiteWin, Closure::Minimax, Proof::None));
    assert!(arrow(&f, parent).is_some_and(|m| LOSSES.contains(&m.as_str())));
}
