//! Port of the view tests of `atomicdb/test_backprop_floor.py`
//! (`FloorRowTests`, and the two row tests of `FloorAndTheBulkButtonTests`):
//! a floor the position refuses keeps its place by value, says what it is
//! and is never the arrow.  The backup half of that file is av2-rules'.

use av2_model::record::F_EXPANDED;
use av2_model::{Move, PosId};
use av2_rules::testkit::Fixture;
use av2_view::lines::LineBudget;
use av2_view::moves::{MoveRow, arrow_move, child_moves};
use av2_view::source::{Bare, Pos};
use av2_view::text::FLOOR_NOTE;
use std::collections::BTreeMap;

const SHOWCASE: &str = r#"[{"move": "e7e5", "eval_cp": 743}, {"move": "e7e6", "eval_cp": 800}]"#;

fn node_with_lines(f: &mut Fixture, name: &str) -> PosId {
    let node = f.named(&format!("{name}-N"), true);
    f.set(node, |c| {
        c.eval_cp = 743;
        c.set_flag(F_EXPANDED, true);
    });
    f.set_ext(node, |e| e.nodes_invested = 648_000_000);
    f.set_analysis(node, SHOWCASE);
    node
}

/// `_family(name, floor_move, reply, searched)`.
fn family(name: &str, reply: i16, searched: i16) -> (Fixture, PosId, PosId) {
    let mut f = Fixture::new();
    let node = node_with_lines(&mut f, name);
    let floor = f.named(&format!("{name}-floor"), false);
    f.edge(node, "c8h3", floor);
    let r = f.named(&format!("{name}-reply"), true);
    f.set(r, |c| c.eval_cp = reply);
    f.set_ext(r, |e| e.nodes_invested = 8_003_625);
    f.edge(floor, "c3e4", r);
    let s = f.named(&format!("{name}-searched"), false);
    f.set(s, |c| c.eval_cp = searched);
    f.set_ext(s, |e| e.nodes_invested = 136_000_000);
    f.edge(node, "e7e5", s);
    let u = f.named(&format!("{name}-unopened"), false);
    f.edge(node, "a7a6", u);
    f.ascent(&[floor]);
    (f, node, floor)
}

fn table(f: &Fixture, node: PosId) -> (Vec<MoveRow>, BTreeMap<String, MoveRow>, Option<String>) {
    let p = Pos::load(&f.g, node);
    let rows = child_moves(&Bare(&f.g), &p, &mut LineBudget::per_table());
    let arrow = arrow_move(&rows, &p);
    let by = rows.iter().map(|r| (r.uci.clone(), r.clone())).collect();
    (rows, by, arrow)
}

/// The page's claim note of a row (`claim`), from the explorer table.
fn claim_of(f: &Fixture, node: PosId, uci: &str) -> Option<String> {
    let t = av2_view::explorer::explorer_table(&Bare(&f.g), node, None, Some(vec![]), &mut LineBudget::default());
    t.rows.into_iter().find(|r| r.row.uci == uci).and_then(|r| r.claim)
}

#[test]
fn the_row_keeps_its_place_and_says_what_it_is() {
    let (f, node, _) = family("ROW", 363, 776);
    let (rows, by, _) = table(&f, node);
    // Value and nothing else decides the order: -363 sits above -776.
    assert_eq!(rows[0].uci, "c8h3");
    assert_eq!(rows[0].score, Some(-363));
    assert!(by["c8h3"].floor);
    assert!(claim_of(&f, node, "c8h3").unwrap().contains("not what the move is worth"));
    assert!(!by["e7e5"].floor);
}

#[test]
fn the_arrow_points_at_the_move_the_header_stands_on() {
    let (f, node, _) = family("ARROW", 363, 776);
    assert_eq!(table(&f, node).2.as_deref(), Some("e7e5"));
}

#[test]
fn a_floor_the_position_does_take_is_an_ordinary_row() {
    let (f, node, _) = family("TAKEN", 900, 1200);
    let (_, by, arrow) = table(&f, node);
    assert!(!by["c8h3"].floor);
    assert_eq!(arrow.as_deref(), Some("c8h3"));
}

#[test]
fn a_backed_move_onto_a_refused_floor_is_passed_over() {
    let (mut f, node, _) = family("STALE", 363, 776);
    f.set(node, |c| c.backed_move = Move::parse("c8h3").unwrap());
    assert_eq!(table(&f, node).2.as_deref(), Some("e7e5"));
}

#[test]
fn the_row_says_both_things_about_it() {
    let (f, node, _) = family("ENGINE-ROW", 363, 776);
    let (_, by, _) = table(&f, node);
    let row = &by["c8h3"];
    // Unexplored: the search stands below it, not on it (math_god and
    // jean_heibig, 1-Jan-2027).  A floor all the same.
    assert!(row.unexplored && row.searched);
    assert!(row.floor);
    assert_eq!(claim_of(&f, node, "c8h3").as_deref(), Some(FLOOR_NOTE));
}

#[test]
fn the_row_of_a_walked_floor_is_unexplored_and_muted() {
    // `_walked_family`: no engine node anywhere below the move.
    let mut f = Fixture::new();
    let node = node_with_lines(&mut f, "WALKED-ROW");
    let walked = f.named("WALKED-ROW-walked", false);
    f.edge(node, "c8h3", walked);
    let r = f.named("WALKED-ROW-reply", true);
    f.set(r, |c| c.eval_cp = 363);
    f.edge(walked, "c3e4", r);
    let s = f.named("WALKED-ROW-searched", false);
    f.set(s, |c| c.eval_cp = 776);
    f.set_ext(s, |e| e.nodes_invested = 136_000_000);
    f.edge(node, "e7e5", s);
    f.ascent(&[walked]);
    let (_, by, arrow) = table(&f, node);
    let row = &by["c8h3"];
    assert!(row.unexplored && row.walked && row.floor);
    // One tooltip, and it is the floor's.
    assert_eq!(claim_of(&f, node, "c8h3").as_deref(), Some(FLOOR_NOTE));
    assert_eq!(arrow.as_deref(), Some("e7e5"));
}
