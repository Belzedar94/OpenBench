//! Port of `atomicdb/test_explorer_repetition_rows.py` (VIEW-2.1, VIEW-2.2,
//! VIEW-3.1): the move table follows the line the visitor came by.
//!
//! The Sicilian loop, four plies, with the real FENs:
//! `X --g5h6--> Y --f8e7--> P --h6g5--> C --e7f8--> X`.  P stands on e4f5
//! at +1141; on the line through P, h6g5 is worth +29 (White's way out at
//! X, O-O); C's own way out, O-O for Black, is worth +1160 to White.
//!
//! Skipped (page HTML, v1-specific): the chips' markup and tooltips, the
//! query count of `_returning_lines`, `_line_exit` mocked out; their data
//! is checked here through the explorer table.

use av2_model::record::F_EXPANDED;
use av2_model::{Move, PosId};
use av2_rules::repetition::LoopCosts;
use av2_rules::testkit::{Fixture, play};
use av2_view::explorer::{ExplorerTable, explorer_table};
use av2_view::json::Json;
use av2_view::lines::{LineBudget, OnLine, line_moves};
use av2_view::moves::{MoveRow, arrow_move, arrow_move_with, child_moves};
use av2_view::source::{Bare, Pos};
use std::collections::BTreeMap;

const ENGINE: u64 = 128_000_000;
const X_FEN: &str = "r1b1kb1r/pp5p/2np2p1/5qB1/1P1PP3/5Q2/P1P2PPP/R3K2R w KQkq - 0 1";

struct Loop {
    f: Fixture,
    x: PosId,
    y: PosId,
    p: PosId,
    c: PosId,
}

fn leaf(f: &mut Fixture, parent: PosId, uci: &str, value: i16) {
    let child = f.child(parent, uci);
    f.set(child, |c| c.eval_cp = value);
    f.set_ext(child, |e| e.nodes_invested = ENGINE);
}

fn sicilian() -> Loop {
    let mut f = Fixture::new();
    let y_fen = play(X_FEN, "g5h6");
    let p_fen = play(&y_fen, "f8e7");
    let c_fen = play(&p_fen, "h6g5");
    // The premise, checked and not assumed: Bf8 comes back to X.
    assert_eq!(av2_chess::key_of(&play(&c_fen, "e7f8")), av2_chess::key_of(X_FEN));
    let [x, y, p, c] = [X_FEN, &y_fen, &p_fen, &c_fen].map(|fen| f.pos(&av2_chess::canonical_fen(fen)));
    for id in [x, y, p, c] {
        f.set(id, |core| core.set_flag(F_EXPANDED, true));
    }
    f.edge(x, "g5h6", y);
    f.edge(y, "f8e7", p);
    f.edge(p, "h6g5", c);
    f.edge(c, "e7f8", x);
    leaf(&mut f, p, "e4f5", 1141);
    leaf(&mut f, x, "e1g1", 29);
    leaf(&mut f, c, "e8g8", 1160);
    leaf(&mut f, y, "f8g7", 1500);
    for _ in 0..4 {
        f.ascent_loops(&[x, y, p, c]);
    }
    Loop { f, x, y, p, c }
}

impl Loop {
    fn rows(&self, pos: PosId, route: Option<&[PosId]>) -> (Vec<MoveRow>, BTreeMap<String, MoveRow>) {
        let p = Pos::load(&self.f.g, pos);
        let rows = child_moves(&Bare(&self.f.g), &p, route.unwrap_or(&[]), &mut LineBudget::per_table());
        let by = rows.iter().map(|r| (r.uci.clone(), r.clone())).collect();
        (rows, by)
    }
    fn arrow(&self, pos: PosId, rows: &[MoveRow]) -> Option<String> {
        arrow_move(rows, &Pos::load(&self.f.g, pos))
    }
    fn table(&self, pos: PosId, route: Option<&[PosId]>) -> ExplorerTable {
        explorer_table(&Bare(&self.f.g), pos, route, None, &mut LineBudget::default())
    }
}

fn mv(s: &str) -> Move {
    Move::parse(s).unwrap()
}

// ---- BackupPinTests: what the backup does with the loop.

#[test]
fn p_stands_on_e4f5() {
    let l = sicilian();
    let c = l.f.core(l.p);
    assert_eq!((c.backed(), c.backed_move), (Some(1141), mv("e4f5")));
}

#[test]
fn h6g5_on_the_line_is_worth_its_way_out() {
    let l = sicilian();
    let (on_line, _) = line_moves(&l.f.g, l.p, &[], &mut LineBudget::per_table());
    assert_eq!(on_line.into_iter().collect::<Vec<_>>(), vec![(mv("h6g5"), OnLine { value: Some(29), repeats: false })]);
}

#[test]
fn the_stored_values_are_round_the_loop() {
    let l = sicilian();
    let b: Vec<Option<i32>> = [l.c, l.x, l.y].iter().map(|&k| l.f.core(k).backed().map(i32::from)).collect();
    assert_eq!(b, [Some(1141), Some(1141), Some(1141)]);
    assert_eq!(l.f.core(l.c).backed_move, mv("e7f8"));
}

// ---- ReturningRowTests.

#[test]
fn the_gate_on_a_published_0_is_gone() {
    let l = sicilian();
    assert_ne!(l.f.core(l.p).backed(), Some(0));
    let (rows, by) = l.rows(l.p, None);
    assert_eq!(rows.iter().filter(|r| r.line_value.is_some()).count(), 1);
    assert_eq!((by["h6g5"].line_value, by["h6g5"].repetition), (Some(29), false));
}

#[test]
fn without_a_route_the_rows_follow_the_backup() {
    let l = sicilian();
    let (rows, by) = l.rows(l.p, None);
    let h = &by["h6g5"];
    assert_eq!(h.score, Some(29));
    assert!(h.returns && !h.repetition);
    assert_eq!(h.line_value, Some(29));
    assert_eq!(h.backed_plies, 0, "no backed chip");
    assert_eq!(by["e4f5"].score, Some(1141));
    assert_eq!(rows.iter().map(|r| r.uci.as_str()).collect::<Vec<_>>(), ["e4f5", "h6g5"]);
    assert_eq!(l.arrow(l.p, &rows).as_deref(), Some("e4f5"));
}

#[test]
fn on_a_route_through_p_the_row_shows_its_way_out() {
    let mut l = sicilian();
    let other = l.f.pos("8/8/8/8/8/8/8/K6k b - - 0 1");
    l.f.edge(other, "a1a2", l.p);
    let (rows, by) = l.rows(l.p, Some(&[other, l.p]));
    assert_eq!(by["h6g5"].score, Some(29));
    assert!(by["h6g5"].returns);
    assert_eq!(l.arrow(l.p, &rows).as_deref(), Some("e4f5"));
}

#[test]
fn on_the_route_through_x_the_returning_move_is_a_draw() {
    let l = sicilian();
    let (rows, by) = l.rows(l.p, Some(&[l.x, l.y, l.p]));
    assert_eq!(by["h6g5"].score, Some(0));
    assert!(by["h6g5"].repetition);
    assert_eq!(l.arrow(l.p, &rows).as_deref(), Some("e4f5"));
}

#[test]
fn stored_values_are_never_touched() {
    let l = sicilian();
    let snap = |l: &Loop| (0..av2_model::GraphRead::len(&l.f.g)).map(|i| (l.f.core(PosId(i)), l.f.ext(PosId(i)))).collect::<Vec<_>>();
    let before = snap(&l);
    l.rows(l.p, None);
    l.rows(l.c, Some(&[l.x, l.y, l.p, l.c]));
    l.table(l.p, None);
    av2_view::query::query(&Bare(&l.f.g), l.p, false);
    let after = snap(&l);
    assert_eq!(format!("{before:?}"), format!("{after:?}"));
}

// ---- DefenderTests: C on the route X, Y, P.

#[test]
fn the_repeating_row_is_worth_a_draw_and_is_the_arrow() {
    let l = sicilian();
    let (rows, by) = l.rows(l.c, Some(&[l.x, l.y, l.p, l.c]));
    assert_eq!(by["e7f8"].score, Some(0));
    assert!(by["e7f8"].repetition);
    assert_eq!(by["e8g8"].score, Some(-1160));
    assert_eq!(rows[0].uci, "e7f8");
    assert_eq!(l.arrow(l.c, &rows).as_deref(), Some("e7f8"));
}

#[test]
fn castling_is_never_the_arrow_while_the_draw_is_better() {
    let l = sicilian();
    let (rows, _) = l.rows(l.c, Some(&[l.x, l.y, l.p, l.c]));
    let blocked: Vec<&str> = rows.iter().filter(|r| r.id == l.x).map(|r| r.uci.as_str()).collect();
    assert_ne!(arrow_move_with(&rows, &Pos::load(&l.f.g, l.c), &blocked).as_deref(), Some("e8g8"));
    // The page itself: the blocked row is the arrow, and the note says why.
    let t = l.table(l.c, Some(&[l.x, l.y, l.p, l.c]));
    let row = t.rows.iter().find(|r| r.row.uci == "e7f8").unwrap();
    assert!(row.blocked);
    assert_eq!(t.arrow.as_deref(), Some("e7f8"));
    assert!(t.line_note, "the header quotes -1141, the best row 0");
}

#[test]
fn without_a_route_c_reads_its_stored_line() {
    let l = sicilian();
    let (rows, by) = l.rows(l.c, None);
    assert_eq!(by["e7f8"].score, Some(-1141));
    assert!(!by["e7f8"].repetition);
    assert_eq!(l.arrow(l.c, &rows).as_deref(), Some("e7f8"));
}

// ---- AttackerTests: X on the route Y, P, C.

#[test]
fn the_re_entering_move_is_0_and_the_arrow_leaves_the_loop() {
    let l = sicilian();
    let (rows, by) = l.rows(l.x, Some(&[l.y, l.p, l.c, l.x]));
    assert_eq!(by["g5h6"].score, Some(0));
    assert!(by["g5h6"].repetition);
    assert_eq!(by["e1g1"].score, Some(29));
    assert_eq!(l.f.core(l.x).backed_move, mv("g5h6"));
    assert_eq!(l.arrow(l.x, &rows).as_deref(), Some("e1g1"));
}

// ---- BudgetTests.  v1 mocks `BACKED_CYCLE_MAX_NODES = 0`; that cap is a
// constant of av2-rules, so the out-of-budget walk is reached the D1 way: a
// request budget with nothing left (`_line_walk_budget` spent).

fn no_budget() -> LineBudget {
    LineBudget { remaining: 0, costs: LoopCosts::default() }
}

#[test]
fn out_of_budget_the_row_shows_its_stored_value() {
    let l = sicilian();
    let (on_line, detail) = line_moves(&l.f.g, l.p, &[], &mut no_budget());
    assert!(on_line.is_empty() && detail.is_empty());
    let p = Pos::load(&l.f.g, l.p);
    let rows = child_moves(&Bare(&l.f.g), &p, &[], &mut no_budget());
    let h = rows.iter().find(|r| r.uci == "h6g5").unwrap();
    assert_eq!(h.score, Some(1141));
    assert!(!h.returns);
    // The page still renders, without a returning line.
    let t = explorer_table(&Bare(&l.f.g), l.p, None, None, &mut no_budget());
    assert!(t.rows.iter().all(|r| r.returning.is_none()));
}

#[test]
fn a_spent_request_budget_shows_stored_values() {
    // `_line_walk_budget` spent before the table (`remaining = 0`).
    let l = sicilian();
    let p = Pos::load(&l.f.g, l.p);
    let mut spent = LineBudget { remaining: 0, costs: LoopCosts::default() };
    let rows = child_moves(&Bare(&l.f.g), &p, &[], &mut spent);
    assert!(rows.iter().all(|r| r.line_value.is_none()));
}

// ---- PageTests / ReturningLineChipTests (the data under the markup).

#[test]
fn the_api_adds_the_two_flags() {
    let l = sicilian();
    let block = av2_view::query::query(&Bare(&l.f.g), l.p, false);
    let moves = block.get("moves").and_then(Json::as_array).unwrap();
    let row = moves.iter().find(|m| m.get("uci").and_then(Json::as_str) == Some("h6g5")).unwrap();
    assert_eq!(row.get("score").and_then(Json::as_int), Some(29));
    assert_eq!(row.get("returns"), Some(&Json::Bool(true)));
    assert_eq!(row.get("repetition"), Some(&Json::Bool(false)));
    assert_eq!(block.get("best_move").and_then(Json::as_str), Some("e4f5"));
}

#[test]
fn line_moves_reports_the_path_and_the_exit() {
    let l = sicilian();
    let (_, detail) = line_moves(&l.f.g, l.p, &[], &mut LineBudget::per_table());
    let d = &detail[&mv("h6g5")];
    assert_eq!(d.path, vec![(l.c, mv("e7f8")), (l.x, mv("g5h6")), (l.y, mv("f8e7"))]);
    assert_eq!(d.exit, Some((1, mv("e1g1"), Some(29))));
}

#[test]
fn the_row_carries_the_san_line_and_the_exit() {
    let l = sicilian();
    let t = l.table(l.p, None);
    let h = t.rows.iter().find(|r| r.row.uci == "h6g5").unwrap();
    let w = h.returning.as_ref().unwrap();
    assert_eq!(w.ucis, ["e7f8", "g5h6", "f8e7"]);
    assert_eq!(w.full_san, "\u{2026}Bf8 Bh6 Be7");
    let exit = w.exit.as_ref().unwrap();
    assert_eq!((exit.san.as_str(), exit.side, exit.pawns.as_str()), ("O-O", "White", "+0.29"));
    assert!(t.rows.iter().find(|r| r.row.uci == "e4f5").unwrap().returning.is_none());
    // No route, no note: the rows are the backup's own reading.
    assert!(!t.line_note);
    assert_eq!(t.arrow.as_deref(), Some("e4f5"));
}

#[test]
fn a_long_line_is_cut_in_the_middle() {
    let l = sicilian();
    let t = l.table(l.p, None);
    let mut ret = t.rows.iter().find(|r| r.row.uci == "h6g5").unwrap().row.returning.clone().unwrap();
    // Eight plies round the same positions: head, ellipsis, tail.
    ret.ids = ret.ids.iter().cycle().take(8).copied().collect();
    ret.ucis = ret.ucis.iter().cycle().take(8).cloned().collect();
    ret.exit = None;
    let w = av2_view::explorer::returning_words(&l.f.g, &ret).unwrap();
    assert_eq!(w.plies, 8);
    assert_eq!(w.short_san, "Bf8 Bh6 Be7 \u{2026} Bf8 Bh6");
    assert_eq!(w.full_san, "\u{2026}Bf8 Bh6 Be7 Bf8 Bh6 Be7 Bf8 Bh6");
    assert!(w.exit.is_none());
}

#[test]
fn the_api_gives_the_line_and_the_exit() {
    let l = sicilian();
    let block = av2_view::query::query(&Bare(&l.f.g), l.p, false);
    let moves = block.get("moves").and_then(Json::as_array).unwrap();
    let row = moves.iter().find(|m| m.get("uci").and_then(Json::as_str) == Some("h6g5")).unwrap();
    assert_eq!(row.get("returns_line").unwrap().dumps(), r#"["e7f8", "g5h6", "f8e7"]"#);
    assert_eq!(row.get("returns_exit").unwrap().dumps(), r#"{"index": 1, "uci": "e1g1", "score": 29}"#);
    let best = moves.iter().find(|m| m.get("uci").and_then(Json::as_str) == Some("e4f5")).unwrap();
    assert_eq!(best.get("returns_line"), Some(&Json::Null));
    assert_eq!(best.get("returns_exit"), Some(&Json::Null));
}

#[test]
fn out_of_budget_the_api_has_no_line() {
    let l = sicilian();
    let p = Pos::load(&l.f.g, l.p);
    let block = av2_view::query::query_block(&Bare(&l.f.g), &p, &mut no_budget());
    let moves = block.get("moves").and_then(Json::as_array).unwrap();
    let row = moves.iter().find(|m| m.get("uci").and_then(Json::as_str) == Some("h6g5")).unwrap();
    assert_eq!(row.get("returns_line"), Some(&Json::Null));
    assert_eq!(row.get("returns_exit"), Some(&Json::Null));
}
