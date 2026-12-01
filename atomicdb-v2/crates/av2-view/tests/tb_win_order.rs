//! A proven result with no mate distance (a tablebase line) sorts as the
//! weakest mate of its winner (owner, 1-Dec-2026): after the longest known
//! mate on the winner's side, before it on the loser's, and beyond every
//! engine eval on both.

use av2_model::record::F_EXPANDED;
use av2_model::{Closure, PosId, Proof, Status};
use av2_rules::testkit::Fixture;
use av2_view::lines::LineBudget;
use av2_view::moves::child_moves;
use av2_view::source::{Bare, Pos};

fn order(black_to_move: bool) -> Vec<String> {
    let mut f = Fixture::new();
    let root = f.named(if black_to_move { "root-b" } else { "root-w" }, black_to_move);
    let kids = !black_to_move;
    let short = f.named("short", kids);
    let long = f.named("long", kids);
    let tb = f.named("tb", kids);
    let eval = f.named("eval", kids);
    f.edge(root, "a2a3", short);
    f.edge(root, "b2b3", long);
    f.edge(root, "c2c3", tb);
    f.edge(root, "d2d3", eval);
    f.set(root, |c| c.set_flag(F_EXPANDED, true));
    f.closed(short, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(5), Some(90), "");
    f.closed(long, Status::WhiteWin, Closure::Minimax, Proof::Engine, Some(81), Some(90), "");
    f.closed(tb, Status::WhiteWin, Closure::MatePv, Proof::TbLine, None, Some(90), "");
    f.set(eval, |c| c.eval_cp = 500);
    let src = Bare(&f.g);
    let p = Pos::load(&f.g, root);
    child_moves(&src, &p, &[] as &[PosId], &mut LineBudget::per_table()).into_iter().map(|r| r.uci).collect()
}

#[test]
fn the_winner_sees_the_tablebase_win_after_its_known_mates() {
    assert_eq!(order(false), ["a2a3", "b2b3", "c2c3", "d2d3"]);
}

#[test]
fn the_loser_sees_the_tablebase_loss_before_its_known_mates() {
    assert_eq!(order(true), ["d2d3", "c2c3", "b2b3", "a2a3"]);
}
