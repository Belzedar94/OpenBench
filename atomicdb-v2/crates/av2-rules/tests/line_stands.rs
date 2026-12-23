//! BKD-1.5 (v2 only; math_god's Nxg5 and Eclipsia's 104d5f97, approved by
//! jean on 20-Dec-2026): the parent's line for a move stands until the
//! child's own search reaches about the line's depth (child depth >= line
//! depth - 1).  The switch off (`AV2_LINE_STANDS=0`) is in
//! `line_stands_off.rs`.

use av2_model::PosId;
use av2_model::record::F_EXPANDED;
use av2_rules::backed::{LineValue, line_values, own_depth, raw_depth, value_depth};
use av2_rules::purchase::{PurchaseKind, line_budget};
use av2_rules::testkit::{Fixture, mv};

const PARENT: u64 = 640_000_000;
const CHILD: u64 = 128_000_000;

/// One analysis line, as a worker sends it (`eval_cp` White's point of view).
fn line(m: &str, eval: i32, depth: u32, k: u32) -> String {
    format!(
        r#"{{"move": "{m}", "eval_cp": {eval}, "mate": null, "pv": ["{m}"], "raw": "info depth {depth} seldepth {} multipv {k} score cp {eval} nodes 640000000 pv {m}"}}"#,
        depth + 12
    )
}

/// The Nxg5 shape: White to move at `P` (640M, depth 37) with two lines,
/// a1a2 at +12.70 and a1a3 at +9.00; the child of a1a2 was searched at 128M
/// to `child_depth` and says +10.79; the child of a1a3 says +9.00 at 640M.
fn nxg5(f: &mut Fixture, child_depth: u32) -> (PosId, PosId, PosId) {
    let p = f.named("LS-P", false);
    let a = f.named("LS-a", true);
    let b = f.named("LS-b", true);
    f.edge(p, "a1a2", a);
    f.edge(p, "a1a3", b);
    f.set(p, |c| {
        c.eval_cp = 1270;
        c.set_flag(F_EXPANDED, true);
    });
    f.set_ext(p, |e| e.nodes_invested = PARENT);
    f.set_analysis(p, &format!("[{}, {}]", line("a1a2", 1270, 37, 1), line("a1a3", 900, 37, 2)));
    f.set(a, |c| c.eval_cp = 1079);
    f.set_ext(a, |e| e.nodes_invested = CHILD);
    f.set_analysis(a, &format!("[{}]", line("b1b2", 1079, child_depth, 1)));
    f.set(b, |c| c.eval_cp = 900);
    f.set_ext(b, |e| e.nodes_invested = PARENT);
    (p, a, b)
}

fn bought(tasks: &av2_rules::purchase::MemTasks, child: PosId) -> bool {
    tasks.log.iter().any(|p| p.child == child && p.kind == PurchaseKind::QualityConvergence)
}

/// The 128M child at depth 33 is shallower than the line by more than one
/// ply: the move keeps the line's +12.70 and the child is bought deeper.
#[test]
fn the_parents_line_stands_over_a_shallower_child() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    let (_, _, tasks) = f.ascent(&[p]);
    let s = f.stored(p);
    assert_eq!((s.value, s.mv, s.plies, s.quality), (Some(1270), mv("a1a2"), 1, PARENT));
    assert!(bought(&tasks, a), "{:?}", tasks.log);
}

/// At depth 36 (the line's depth - 1) the child's own search decides.
#[test]
fn a_child_searched_to_the_lines_depth_takes_over() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 36);
    let (_, _, tasks) = f.ascent(&[p]);
    let s = f.stored(p);
    assert_eq!((s.value, s.mv, s.quality), (Some(1079), mv("a1a2"), CHILD));
    assert!(!bought(&tasks, a), "nothing to buy: {:?}", tasks.log);
}

/// Lines without a depth (no `raw`) stand on nothing: the child decides.
#[test]
fn a_line_with_no_depth_leaves_the_child_alone() {
    let mut f = Fixture::new();
    let (p, _, _) = nxg5(&mut f, 33);
    f.set_analysis(p, r#"[{"move": "a1a2", "eval_cp": 1270, "mate": null}, {"move": "a1a3", "eval_cp": 900, "mate": null}]"#);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1079));
}

/// A mate line is the mate rules', and is not imposed.
#[test]
fn a_mate_line_is_not_imposed() {
    let mut f = Fixture::new();
    let (p, _, _) = nxg5(&mut f, 33);
    let mate = r#"{"move": "a1a2", "eval_cp": 9990, "mate": 5, "pv": ["a1a2"], "raw": "info depth 37 multipv 1 score mate 5 pv a1a2"}"#;
    f.set_analysis(p, &format!("[{mate}, {}]", line("a1a3", 900, 37, 2)));
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1079));
}

/// A child whose value stands on a heavier search than the parent's own
/// (here a 1B search below it) keeps that value.
#[test]
fn a_heavier_search_below_the_child_keeps_its_value() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set(a, |c| {
        c.backed_eval = 1100;
        c.backed_move = mv("b1b2");
        c.backed_plies = 1;
    });
    f.set_ext(a, |e| e.backed_nodes = 1_000_000_000);
    f.ascent(&[p]);
    assert_eq!((f.stored(p).value, f.stored(p).mv), (Some(1100), mv("a1a2")));
}

/// A child nobody searched is not read through the line: its claim is a
/// floor or walked, and those rules decide (BKD-3, BKD-1.4).
#[test]
fn an_unsearched_child_is_not_affected() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set_ext(a, |e| e.nodes_invested = 0);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1079));
}

/// A child as heavy as the parent is taken at its own number, depth unread.
#[test]
fn a_child_as_heavy_as_the_parent_is_not_read_through_the_line() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set_ext(a, |e| e.nodes_invested = PARENT);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1079));
}

/// Production (impact run of 20-Dec-2026): a parent and a child both at the
/// 128M rung differ by a few hundred nodes of overshoot.  The child's search
/// is not a cheap one: it keeps its number even when it is shallower.
#[test]
fn a_child_searched_on_the_parents_budget_is_not_overruled() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set_ext(p, |e| e.nodes_invested = 128_000_903);
    f.set_ext(a, |e| e.nodes_invested = 128_000_725);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1079));
}

/// The same for a value backed from further down: a child searched at 8M
/// whose value stands on a 128M search below it, under a 128M parent, is
/// not overruled by the parent's line.
#[test]
fn a_value_backed_on_the_parents_budget_keeps_its_number() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set_ext(p, |e| e.nodes_invested = 128_000_903);
    f.set_ext(a, |e| {
        e.nodes_invested = 8_004_500;
        e.backed_nodes = 128_000_725;
    });
    f.set(a, |c| {
        c.backed_eval = 1100;
        c.backed_move = mv("b1b2");
        c.backed_plies = 1;
    });
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1100));
}

/// Half the parent's nodes is the edge: a 320M child under the 640M parent
/// is a cheaper search, and the line stands over it.
#[test]
fn half_the_parents_nodes_is_still_a_cheaper_search() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 33);
    f.set_ext(a, |e| e.nodes_invested = PARENT / 2);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1270));
}

/// math_god, 23-Dec-2026 (after 7.Na3 a6): two searches of the parent at 128M
/// add up to 256M, but the lines come from one of them.  A child searched at
/// 128M is not cheap against it and keeps its number; one at 64M is cheap.
#[test]
fn two_searches_of_the_parent_do_not_make_a_big_one() {
    for (child, value) in [(128_000_399, 1079), (64_000_000, 1270)] {
        let mut f = Fixture::new();
        let (p, a, _) = nxg5(&mut f, 33);
        f.set_ext(p, |e| e.nodes_invested = 256_646_738);
        let one = |l: String| l.replace("nodes 640000000", "nodes 128640339");
        f.set_analysis(p, &format!("[{}, {}]", one(line("a1a2", 1270, 37, 1)), one(line("a1a3", 900, 37, 2))));
        f.set_ext(a, |e| e.nodes_invested = child);
        f.ascent(&[p]);
        assert_eq!(f.stored(p).value, Some(value), "a child of {child} nodes");
    }
}

/// The Nxg5 shape with a line of searched positions below the child, one per
/// depth given: the child's +10.79 now comes from the last of them.
fn below(f: &mut Fixture, a: PosId, depths: &[u32]) -> Vec<PosId> {
    let mut at = a;
    let mut out = Vec::new();
    for (i, &d) in depths.iter().enumerate() {
        let n = f.named(&format!("LS-below-{i}"), i % 2 == 1);
        f.edge(at, "c1c2", n);
        let plies = (depths.len() - i) as u16;
        f.set(at, |c| {
            c.backed_eval = 1100;
            c.backed_move = mv("c1c2");
            c.backed_plies = plies;
        });
        f.set_ext(at, |e| e.backed_nodes = CHILD);
        f.set(n, |c| c.eval_cp = 1100);
        f.set_ext(n, |e| e.nodes_invested = CHILD);
        f.set_analysis(n, &format!("[{}]", line("d1d2", 1100, d, 1)));
        out.push(n);
        at = n;
    }
    out
}

/// seaside_cliff's line of 23-Dec-2026: a value from a search further down.
/// Depth 33 three moves below the child is depth 36 from it, the line's depth
/// less one, so the value from below decides.
#[test]
fn the_depth_of_a_value_comes_up_with_it() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 30);
    below(&mut f, a, &[31, 30, 33]);
    assert_eq!(value_depth(&f.g, a), Some(36));
    let (_, _, tasks) = f.ascent(&[p]);
    assert_eq!((f.stored(p).value, f.stored(p).mv), (Some(1100), mv("a1a2")));
    assert!(!bought(&tasks, a), "{:?}", tasks.log);
}

/// One ply less and the line stands.
#[test]
fn a_value_from_below_that_is_not_deep_enough_waits() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 30);
    below(&mut f, a, &[31, 30, 32]);
    assert_eq!(value_depth(&f.g, a), Some(35));
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1270));
}

/// Where the stored distance does not fall by one, the value is that
/// position's own: a line stands there, and the depth further down is not
/// its depth.
#[test]
fn the_depth_stops_where_the_value_does() {
    let mut f = Fixture::new();
    let (_, a, _) = nxg5(&mut f, 30);
    let ids = below(&mut f, a, &[31, 30, 33]);
    f.set(ids[0], |c| c.backed_plies = 1);
    f.set(a, |c| c.backed_plies = 2);
    assert_eq!(value_depth(&f.g, a), Some(1 + 31), "the first position's own line, not the search two moves on");
    // A move nobody searched adds nothing to the search above it.
    let mut f = Fixture::new();
    let (_, a, _) = nxg5(&mut f, 30);
    let ids = below(&mut f, a, &[31]);
    f.set_ext(ids[0], |e| e.nodes_invested = 0);
    assert_eq!(value_depth(&f.g, a), Some(30));
}

/// The search that the rule waits for is bought on a child with a value from
/// below too, past the 128M interior cap: 512M brings it over half of the
/// parent's 640M.
#[test]
fn the_search_that_ends_the_line_is_bought_past_the_interior_cap() {
    let mut f = Fixture::new();
    let (p, a, _) = nxg5(&mut f, 30);
    below(&mut f, a, &[31]);
    let (_, _, tasks) = f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1270));
    let budgets: Vec<u64> = tasks.log.iter().filter(|t| t.child == a).map(|t| t.budget).collect();
    assert_eq!(budgets, vec![512_000_000]);
    // Searched there, the child decides the move.
    f.set_ext(a, |e| e.nodes_invested = CHILD + 512_000_000);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1100));
}

#[test]
fn the_smallest_search_that_ends_the_line() {
    assert_eq!(line_budget(640_000_000, 128_000_000), 512_000_000);
    assert_eq!(line_budget(512_000_000, 8_000_000), 512_000_000);
    assert_eq!(line_budget(512_000_000, 129_000_000), 128_000_000);
    assert_eq!(line_budget(2_000_000_000, 128_000_000), 2_000_000_000);
    assert_eq!(line_budget(10_000_000_000, 128_000_000), 2_000_000_000, "the top rung, though it is not over half");
}

#[test]
fn the_lines_and_depths_it_reads() {
    assert_eq!(raw_depth("info depth 37 seldepth 50 multipv 1 score cp 12 pv e2e4"), Some(37));
    assert_eq!(raw_depth("info seldepth 9"), None);
    assert_eq!(raw_depth("info depth 3 depth 9"), Some(9));
    assert_eq!(raw_depth("info depth x"), None);
    let v: serde_json::Value = serde_json::from_str(&format!(
        "[{}, {}, {}, {}, {}]",
        line("a1a2", 30, 20, 1),
        r#"{"move": "a1a3", "eval_cp": 20, "mate": null, "raw": "info depth 20 multipv 2 score cp 20 lowerbound pv a1a3"}"#,
        r#"{"move": "a1a4", "eval_cp": 9100, "mate": null, "raw": "info depth 20 multipv 3 pv a1a4"}"#,
        r#"{"move": "a1a5", "eval_cp": 10, "mate": null, "prior_pass": true, "raw": "info depth 30 pv a1a5"}"#,
        line("a1a2", 5, 19, 4),
    ))
    .unwrap();
    assert_eq!(
        line_values(&v),
        vec![LineValue { mv: mv("a1a2"), eval: 30, depth: 20 }],
        "bounds, bands, prior passes and repeats are skipped"
    );
    assert_eq!(own_depth(&v), Some(20));
    assert_eq!(own_depth(&serde_json::json!([])), None);
}
