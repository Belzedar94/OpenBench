//! Port of `atomicdb/test_headline_value.py::HeadlineValueTests` (VIEW-1.1):
//! one node, one number.  The explorer header (`eval_stm_str`), the node's
//! row in its parent's table and the API `score` all quote
//! `best_known_eval`; the API `point` keeps the own eval.  The backed rungs
//! go through the real ascent.  `MapInspectorPrecedenceTests` belong to the
//! map snapshot (not ported here yet).

use av2_model::{Closure, PosId, Proof, Status};
use av2_rules::testkit::Fixture;
use av2_view::explorer::explorer_table;
use av2_view::json::Json;
use av2_view::lines::LineBudget;
use av2_view::moves::child_moves;
use av2_view::source::{Bare, Pos};

fn api(f: &Fixture, id: PosId) -> Json {
    let fen = Pos::load(&f.g, id).fen;
    let a = av2_view::api::api_query(&Bare(&f.g), &[("fen".into(), fen)]);
    assert_eq!(a.status, 200);
    av2_view::json::parse(&a.body).unwrap()
}

fn header_str(f: &Fixture, id: PosId) -> Option<String> {
    explorer_table(&Bare(&f.g), id, None, None, &mut LineBudget::default()).header.eval_stm_str
}

#[test]
fn a_proven_node_headlines_its_status_not_its_stale_eval() {
    let mut f = Fixture::new();
    let pos = f.pos(&av2_chess::start_fen());
    f.closed(pos, Status::WhiteWin, Closure::Minimax, Proof::None, Some(11), None, "");
    f.set(pos, |c| {
        c.eval_cp = 370;
        c.backed_eval = 420;
        c.backed_plies = 3;
    });
    f.set_ext(pos, |e| e.nodes_invested = 640_000_000);
    assert_eq!(header_str(&f, pos), None, "no cp headline on a proof");
    let payload = api(&f, pos);
    assert_eq!(payload.get("score").and_then(Json::as_int), Some(10_000));
    assert_eq!(payload.get("point").and_then(Json::as_int), Some(370));
}

#[test]
fn the_reported_drift_headlines_the_backed_value_end_to_end() {
    let mut f = Fixture::new();
    let parent = f.pos(&av2_chess::start_fen());
    f.expand_opening(parent);
    f.set(parent, |c| c.eval_cp = 370);
    f.set_ext(parent, |e| {
        e.nodes_invested = 640_000_000;
        e.visits = 2;
    });
    let child = f.edge_child(parent, "b2b4");
    f.set(child, |c| {
        c.backed_eval = 436;
        c.backed_plies = 4;
    });
    f.set_ext(child, |e| e.backed_nodes = 2_130_000_000);
    f.ascent(&[parent]);
    assert_eq!(f.core(parent).backed(), Some(436));
    assert_eq!(f.core(parent).backed_move.to_uci(), "b2b4");
    assert_eq!(header_str(&f, parent).as_deref(), Some("+436cp"));
    let payload = api(&f, parent);
    assert_eq!(payload.get("score").and_then(Json::as_int), Some(436));
    assert_eq!(payload.get("point").and_then(Json::as_int), Some(370));
}

#[test]
fn a_search_only_node_headlines_its_own_point_eval() {
    let mut f = Fixture::new();
    let pos = f.pos(&av2_chess::start_fen());
    f.set(pos, |c| c.eval_cp = 30);
    f.set_ext(pos, |e| e.nodes_invested = 128_000_000);
    let t = explorer_table(&Bare(&f.g), pos, None, None, &mut LineBudget::default());
    assert_eq!(t.header.eval_stm_str.as_deref(), Some("+30cp"));
    assert!(!t.header.eval_backed);
    let payload = api(&f, pos);
    assert_eq!(payload.get("score").and_then(Json::as_int), Some(30));
    assert_eq!(payload.get("point").and_then(Json::as_int), Some(30));
}

#[test]
fn a_weakly_supported_displacement_headlines_coherently() {
    let mut f = Fixture::new();
    let parent = f.pos(&av2_chess::start_fen());
    f.expand_opening(parent);
    f.set(parent, |c| c.eval_cp = 369);
    f.set_ext(parent, |e| e.nodes_invested = 10_000_000_000);
    let child = f.edge_child(parent, "d2d4");
    f.set(child, |c| {
        c.backed_eval = 416;
        c.backed_plies = 2;
    });
    f.set_ext(child, |e| e.backed_nodes = 8_000_000);
    f.ascent(&[parent]);
    assert_eq!(f.core(parent).backed(), Some(416), "displaced, not vetoed");
    assert_eq!(f.core(parent).backed_move.to_uci(), "d2d4");
    assert_eq!(header_str(&f, parent).as_deref(), Some("+416cp"));
    assert_eq!(api(&f, parent).get("score").and_then(Json::as_int), Some(416));
}

#[test]
fn one_node_quotes_one_number_on_every_surface() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    f.expand_opening(root);
    let node = f.edge_child(root, "e2e4");
    f.set(node, |c| {
        c.eval_cp = -120;
        c.backed_eval = -180;
        c.backed_plies = 3;
    });
    f.set_ext(node, |e| {
        e.nodes_invested = 640_000_000;
        e.backed_nodes = 2_000_000_000;
    });
    // Header: Black to move, -180 White's side -> +180 for the mover.
    assert_eq!(header_str(&f, node).as_deref(), Some("+180cp"));
    // The node's row in its parent's table: -180 for White.
    let rp = Pos::load(&f.g, root);
    let rows = child_moves(&Bare(&f.g), &rp, &[], &mut LineBudget::per_table());
    assert_eq!(rows.iter().find(|r| r.uci == "e2e4").unwrap().score, Some(-180));
    // API: the mover's side, like the header.
    let payload = api(&f, node);
    assert_eq!(payload.get("score").and_then(Json::as_int), Some(180));
    assert_eq!(payload.get("point").and_then(Json::as_int), Some(120));
}
