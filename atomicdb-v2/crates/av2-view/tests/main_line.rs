//! Port of `atomicdb/test_root_extremes.py::MainLineTests` (the walk; the
//! hourly capture into `MainLineSnapshot` is the projection's).

use av2_model::{Closure, Move, PosId, Proof, Status};
use av2_rules::testkit::Fixture;
use av2_view::roots::{End, MAIN_LINE_MAX_PLIES, walk_main_line};
use av2_view::source::Pos;

struct Tree {
    f: Fixture,
    root: PosId,
    nf3: PosId,
    f6: PosId,
}

fn tree() -> Tree {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    f.expand_opening(root);
    let nf3 = f.edge_child(root, "g1f3");
    let moves = av2_chess::legal_moves(&f.g_fen(nf3)).unwrap();
    f.expand_with(nf3, &moves);
    let f6 = f.edge_child(nf3, "f7f6");
    Tree { f, root, nf3, f6 }
}

trait FenOf {
    fn g_fen(&self, id: PosId) -> String;
}
impl FenOf for Fixture {
    fn g_fen(&self, id: PosId) -> String {
        av2_model::GraphRead::fen(&self.g, id).unwrap()
    }
}

fn best(f: &mut Fixture, id: PosId, uci: &str) {
    f.set(id, |c| c.best_move = Move::parse(uci).unwrap());
}

#[test]
fn the_line_follows_the_backed_move_then_the_best_move() {
    let mut t = tree();
    t.f.set(t.root, |c| {
        c.eval_cp = 545;
        c.backed_eval = 1243;
        c.backed_move = Move::parse("g1f3").unwrap();
        c.best_move = Move::parse("e2e4").unwrap();
    });
    t.f.set(t.nf3, |c| {
        c.eval_cp = 541;
        c.best_move = Move::parse("f7f6").unwrap();
    });
    t.f.set(t.f6, |c| c.eval_cp = 486);
    let line = walk_main_line(&t.f.g, t.root, MAIN_LINE_MAX_PLIES);
    assert_eq!(line.moves.join(" "), "g1f3 f7f6");
    assert_eq!(line.san, "Nf3 f6");
    assert_eq!((line.plies, line.value, line.status), (2, Some(1243), Status::Unknown));
    assert_eq!((line.end_key, line.end_value, line.end_reason), (Pos::load(&t.f.g, t.f6).key, Some(486), End::NoMove));
}

#[test]
fn a_proven_position_ends_the_line_and_belongs_to_it() {
    let mut t = tree();
    best(&mut t.f, t.root, "g1f3");
    t.f.closed(t.nf3, Status::WhiteWin, Closure::Minimax, Proof::None, None, None, "f7f6");
    let line = walk_main_line(&t.f.g, t.root, MAIN_LINE_MAX_PLIES);
    assert_eq!(line.moves.join(" "), "g1f3");
    assert_eq!(line.end, t.nf3);
    assert_eq!((line.end_status, line.end_value, line.end_reason), (Status::WhiteWin, Some(10_000), End::Proven));
}

#[test]
fn a_move_the_tree_has_no_edge_for_ends_the_line() {
    let mut t = tree();
    best(&mut t.f, t.root, "g1f3");
    best(&mut t.f, t.nf3, "f7f6");
    best(&mut t.f, t.f6, "b1c3");
    let line = walk_main_line(&t.f.g, t.root, MAIN_LINE_MAX_PLIES);
    assert_eq!((line.plies, line.end_reason), (2, End::NoEdge));
}

#[test]
fn the_ply_limit_ends_the_line() {
    let mut t = tree();
    best(&mut t.f, t.root, "g1f3");
    best(&mut t.f, t.nf3, "f7f6");
    let line = walk_main_line(&t.f.g, t.root, 1);
    assert_eq!((line.moves.join(" "), line.end_reason), ("g1f3".to_string(), End::Limit));
}

#[test]
fn the_line_stops_before_it_repeats_a_position() {
    let mut t = tree();
    let nf6 = t.f.edge_child(t.nf3, "g8f6");
    let back = t.f.child(nf6, "f3g1");
    t.f.edge(back, "f6g8", t.root);
    best(&mut t.f, t.root, "g1f3");
    best(&mut t.f, t.nf3, "g8f6");
    best(&mut t.f, nf6, "f3g1");
    best(&mut t.f, back, "f6g8");
    let line = walk_main_line(&t.f.g, t.root, MAIN_LINE_MAX_PLIES);
    assert_eq!(line.moves.join(" "), "g1f3 g8f6 f3g1");
    assert_eq!((line.end, line.end_reason), (back, End::Repeat));
}
