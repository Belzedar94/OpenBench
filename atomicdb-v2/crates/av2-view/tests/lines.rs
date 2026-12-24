//! VIEW-3.1 on small graphs: a move whose line comes back to the table's
//! position is shown at its value on the line, with the returning path and
//! the way out; a move that lands on the route is a repetition (0).  The
//! api-golden fixture has neither (its rows stop at the children), so these
//! are the shapes of `test_explorer_repetition_rows.py`.

use av2_model::record::F_EXPANDED;
use av2_rules::testkit::Fixture;
use av2_view::json::Json;
use av2_view::lines::{LineBudget, OnLine, line_moves};
use av2_view::moves::{arrow_move, child_moves};
use av2_view::source::{Bare, Pos};

/// R (White) -a1a2-> A (Black) -a2a1-> R, and A's way out h7h6 -> X at
/// -50; A's stored backed value (300) came round the loop.  R's other move
/// b1b2 -> B at +20.
fn loop_graph() -> (Fixture, av2_model::PosId, av2_model::PosId) {
    let mut f = Fixture::new();
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let x = f.pos("X w - - 0 1");
    let b = f.pos("B b - - 0 1");
    f.edge(r, "a1a2", a);
    f.edge(r, "b1b2", b);
    f.edge(a, "a2a1", r);
    f.edge(a, "h7h6", x);
    f.set(r, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 10;
    });
    f.set_ext(r, |e| e.nodes_invested = 1_000_000);
    f.set(a, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 40;
        c.backed_eval = 300;
        c.backed_move = av2_model::Move::parse("a2a1").unwrap();
        c.backed_plies = 3;
    });
    f.set_ext(a, |e| {
        e.nodes_invested = 1_000_000;
        e.backed_nodes = 1_000_000;
    });
    f.set(x, |c| c.eval_cp = -50);
    f.set_ext(x, |e| e.nodes_invested = 1_000_000);
    f.set(b, |c| c.eval_cp = 20);
    f.set_ext(b, |e| e.nodes_invested = 1_000_000);
    (f, r, a)
}

#[test]
fn a_returning_move_is_worth_its_way_out() {
    let (f, r, a) = loop_graph();
    let mut budget = LineBudget::per_table();
    let (on_line, detail) = line_moves(&f.g, r, &[], &mut budget);
    let m = av2_model::Move::parse("a1a2").unwrap();
    assert_eq!(on_line.get(&m), Some(&OnLine { value: Some(-50), repeats: false }));
    let d = &detail[&m];
    assert_eq!(d.path, vec![(a, av2_model::Move::parse("a2a1").unwrap())]);
    assert_eq!(d.exit, Some((0, av2_model::Move::parse("h7h6").unwrap(), Some(-50))));
    assert!(!on_line.contains_key(&av2_model::Move::parse("b1b2").unwrap()));

    // The table: the row says the line value, the returning line and its exit.
    let src = Bare(&f.g);
    let p = Pos::load(&f.g, r);
    let rows = child_moves(&src, &p, &[], &mut LineBudget::per_table());
    let row = rows.iter().find(|row| row.uci == "a1a2").unwrap();
    assert!(row.returns && !row.repetition);
    assert_eq!((row.score, row.line_value, row.backed_plies), (Some(-50), Some(-50), 0));
    assert_eq!(row.off_line, None, "this loop is there on every line");
    let ret = row.returning.as_ref().unwrap();
    assert_eq!(ret.ucis, vec!["a2a1".to_string()]);
    assert_eq!(ret.exit, Some((0, "h7h6".to_string(), Some(-50))));
    // b1b2 (+20) tops the table; a1a2 sits at its line value, not at 300.
    assert_eq!(rows[0].uci, "b1b2");
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("b1b2"));
    // Nothing was written.
    assert_eq!(f.core(a).backed(), Some(300));
}

#[test]
fn a_move_onto_the_route_is_a_repetition_and_can_be_the_arrow() {
    // Seen from A with the route R -> A: a2a1 lands on R, worth 0 to Black,
    // better than h7h6 (-50 is better for Black, so h7h6 stays best here)...
    let (mut f, r, a) = loop_graph();
    // ...make the way out bad for Black instead: the draw becomes the arrow.
    let x = f.edge_child(a, "h7h6");
    f.set(x, |c| c.eval_cp = 400);
    let src = Bare(&f.g);
    let p = Pos::load(&f.g, a);
    let rows = child_moves(&src, &p, &[r, a], &mut LineBudget::per_table());
    let rep = rows.iter().find(|row| row.uci == "a2a1").unwrap();
    assert!(rep.repetition && !rep.returns);
    assert_eq!((rep.score, rep.line_value, rep.off_line), (Some(0), Some(0), Some(-10)));
    assert_eq!(rows[0].uci, "a2a1", "0 beats -400 for Black");
    assert_eq!(arrow_move(&rows, &p).as_deref(), Some("a2a1"));
}

/// jean, 2-Dec-2026: a good move after which the opponent can step back onto
/// the route is worth 0 there, also when the stored best reply is another
/// one.  The row keeps its eval by another line (math_god, 24-Dec-2026).
#[test]
fn a_reply_that_can_repeat_caps_the_move_and_the_row_says_what_it_is_worth_otherwise() {
    let mut f = Fixture::new();
    let top = f.pos("T b - - 0 1");
    let r = f.pos("R w - - 0 1");
    let a = f.pos("A b - - 0 1");
    let x = f.pos("X w - - 0 1");
    f.edge(top, "a8a7", r);
    f.edge(r, "a1a2", a);
    f.edge(a, "h7h6", x);
    f.edge(a, "g7g6", top);
    for (id, cp) in [(top, 5), (r, 10), (a, 400), (x, 400)] {
        f.set(id, |c| {
            c.set_flag(F_EXPANDED, true);
            c.eval_cp = cp;
        });
        f.set_ext(id, |e| e.nodes_invested = 1_000_000);
    }
    let src = Bare(&f.g);
    let p = Pos::load(&f.g, r);
    let row = |route: &[av2_model::PosId]| child_moves(&src, &p, route, &mut LineBudget::per_table()).remove(0);
    let on = row(&[top, r]);
    assert!(!on.repetition && !on.returns);
    assert_eq!((on.score, on.line_value, on.off_line), (Some(0), Some(0), Some(400)));
    let without = row(&[]);
    assert_eq!((without.score, without.line_value, without.off_line), (Some(400), None, None));
}

#[test]
fn the_query_block_shows_the_returning_row() {
    let (f, r, _a) = loop_graph();
    let src = Bare(&f.g);
    let body = av2_view::query::query(&src, r, false);
    let moves = body.get("moves").and_then(Json::as_array).unwrap();
    let row = moves.iter().find(|m| m.get("uci").and_then(Json::as_str) == Some("a1a2")).unwrap();
    assert_eq!(row.get("returns"), Some(&Json::Bool(true)));
    assert_eq!(row.get("score").and_then(Json::as_int), Some(-50));
    assert_eq!(row.get("returns_line").unwrap().dumps(), r#"["a2a1"]"#);
    assert_eq!(row.get("returns_exit").unwrap().dumps(), r#"{"index": 0, "uci": "h7h6", "score": -50}"#);
}
