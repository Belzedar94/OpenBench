//! Port of `atomicdb/test_arrow_tie_order.py` (VIEW-2.1, VIEW-2.2): on a
//! tie of value the table's top row is the arrow's move, on the page and in
//! the API alike.

use av2_model::{Closure, Move, PosId, Proof, Status};
use av2_rules::testkit::{Fixture, play};
use av2_view::explorer::explorer_table;
use av2_view::json::Json;
use av2_view::lines::LineBudget;
use av2_view::moves::{arrow_move, child_moves, header_move};
use av2_view::source::{Bare, Pos};

const REPORTED_FEN: &str = "rnb1k1nr/2p2p1p/4p1p1/3p4/p3B3/N1P2P2/1P1P1bPP/R1BQ1K1R b kq - 0 1";
const TIED: [&str; 4] = ["h7h5", "a8a7", "c8a6", "e8e7"];

/// `_tied_position(insert_order, value, **fields)`.
fn tied(order: &[&str], value: i16, edit: impl FnOnce(&mut av2_model::Core)) -> (Fixture, PosId) {
    let mut f = Fixture::new();
    let parent = f.pos(REPORTED_FEN);
    f.set(parent, |c| {
        c.eval_cp = value;
        c.backed_eval = value;
        c.best_move = Move::parse("c8a6").unwrap();
        edit(c);
    });
    f.set_ext(parent, |e| {
        e.nodes_invested = 512_000_000;
        e.visits = 1;
    });
    for uci in order {
        let child = f.child(parent, uci);
        f.set(child, |c| c.eval_cp = value);
        f.set_ext(child, |e| {
            e.nodes_invested = 128_000_000;
            e.visits = 1;
        });
    }
    (f, parent)
}

fn order(f: &Fixture, parent: PosId) -> Vec<String> {
    let p = Pos::load(&f.g, parent);
    child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table()).into_iter().map(|r| r.uci).collect()
}

#[test]
fn the_arrows_move_leads_a_tie() {
    let (f, parent) = tied(&TIED, 0, |_| {});
    let p = Pos::load(&f.g, parent);
    let rows = child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table());
    assert_eq!(rows[0].uci, "c8a6");
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("c8a6"));
    let ucis: Vec<&str> = rows.iter().map(|r| r.uci.as_str()).collect();
    assert_eq!(ucis, ["c8a6", "a8a7", "e8e7", "h7h5"]);
}

#[test]
fn the_order_does_not_depend_on_how_the_edges_were_stored() {
    let (f1, p1) = tied(&TIED, 0, |_| {});
    let rev: Vec<&str> = TIED.iter().rev().copied().collect();
    let (f2, p2) = tied(&rev, 0, |_| {});
    assert_eq!(order(&f1, p1), order(&f2, p2));
}

#[test]
fn a_backed_move_leads_the_tie_it_is_part_of() {
    let (f, parent) = tied(&TIED, -30, |c| {
        c.eval_cp = -10;
        c.backed_move = Move::parse("h7h5").unwrap();
    });
    let p = Pos::load(&f.g, parent);
    let rows = child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table());
    assert_eq!(header_move(&p).map(|m| m.to_uci()).as_deref(), Some("h7h5"));
    assert_eq!(rows[0].uci, "h7h5");
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("h7h5"));
}

#[test]
fn value_still_comes_first() {
    let (mut f, parent) = tied(&TIED, 0, |_| {});
    let better = f.edge_child(parent, "e8e7");
    f.set(better, |c| c.eval_cp = -50);
    assert_eq!(order(&f, parent)[..2], ["e8e7".to_string(), "c8a6".to_string()]);
}

#[test]
fn a_proven_position_puts_its_best_move_first_among_equal_wins() {
    let (mut f, parent) = tied(&TIED, 0, |_| {});
    f.closed(parent, Status::BlackWin, Closure::Minimax, Proof::None, Some(3), None, "e8e7");
    for uci in TIED {
        let child = f.edge_child(parent, uci);
        f.set(child, |c| {
            c.set_status(Status::BlackWin, Closure::Minimax, Proof::None);
            c.mate_in = 2;
        });
    }
    let p = Pos::load(&f.g, parent);
    let rows = child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table());
    assert_eq!(rows[0].uci, "e8e7");
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("e8e7"));
}

#[test]
fn a_refused_floor_does_not_lead_a_tie() {
    let mut f = Fixture::new();
    let start = av2_chess::start_fen();
    let parent = f.pos(&play(&play(&start, "e2e4"), "e7e5"));
    f.set(parent, |c| {
        c.eval_cp = 50;
        c.best_move = Move::parse("g1f3").unwrap();
    });
    f.set_ext(parent, |e| e.nodes_invested = 512_000_000);
    f.set_analysis(
        parent,
        r#"[{"move": "g1f3", "eval_cp": 50, "mate": null, "pv": ["g1f3"]}, {"move": "f1c4", "eval_cp": 30, "mate": null, "pv": ["f1c4"]}]"#,
    );
    let floor = f.child(parent, "a2a3");
    f.set(floor, |c| c.backed_eval = 40);
    let searched = f.child(parent, "b1c3");
    f.set(searched, |c| c.eval_cp = 40);
    f.set_ext(searched, |e| e.nodes_invested = 128_000_000);
    let p = Pos::load(&f.g, parent);
    let rows = child_moves(&Bare(&f.g), &p, &[], &mut LineBudget::per_table());
    let got: Vec<(&str, bool)> = rows.iter().map(|r| (r.uci.as_str(), r.floor)).collect();
    assert_eq!(got, [("b1c3", false), ("a2a3", true)]);
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("b1c3"));
}

fn api_query(f: &Fixture, parent: PosId) -> Json {
    let fen = Pos::load(&f.g, parent).fen;
    let a = av2_view::api::api_query(&Bare(&f.g), &[("fen".into(), fen)]);
    assert_eq!(a.status, 200);
    av2_view::json::parse(&a.body).unwrap()
}

#[test]
fn the_api_top_row_is_its_best_move() {
    let (f, parent) = tied(&TIED, 0, |_| {});
    let payload = api_query(&f, parent);
    assert_eq!(payload.get("best_move").and_then(Json::as_str), Some("c8a6"));
    let first = payload.get("moves").and_then(Json::as_array).unwrap()[0].get("uci").and_then(Json::as_str);
    assert_eq!(first, Some("c8a6"));
}

#[test]
fn the_page_and_the_api_agree() {
    let (f, parent) = tied(&TIED, 0, |_| {});
    let page = explorer_table(&Bare(&f.g), parent, None, None, &mut LineBudget::default());
    let payload = api_query(&f, parent);
    let api_order: Vec<&str> =
        payload.get("moves").and_then(Json::as_array).unwrap().iter().map(|m| m.get("uci").and_then(Json::as_str).unwrap()).collect();
    let page_order: Vec<&str> = page.rows.iter().map(|r| r.row.uci.as_str()).collect();
    assert_eq!(page_order, api_order);
    assert_eq!(page.arrow.as_deref(), payload.get("best_move").and_then(Json::as_str));
    assert_eq!(page.rows[0].row.uci, page.arrow.unwrap());
}
