//! BKD-3.5 (v2 only; jean, 22-Dec-2026): a Black position nobody searched
//! whose every reply is searched counts as searched.  The switch off is in
//! `replies_searched_off.rs`.

use av2_model::record::F_EXPANDED;
use av2_model::{Closure, PosId, Proof, Status};
use av2_rules::backed::replies_searched;
use av2_rules::purchase::MemTasks;
use av2_rules::testkit::Fixture;

const M128: u64 = 128_000_000;

/// `top` (White, searched with 512M, lines at +743 and +700) and, through a
/// move outside its lines, `mid` (Black, no search) with all its replies.
struct Tree {
    f: Fixture,
    top: PosId,
    mid: PosId,
    replies: Vec<PosId>,
}

/// `replies`: `(move, eval, nodes)`; no eval is a reply nobody searched.
fn tree(name: &str, lines: &str, replies: &[(&str, Option<i16>, u64)]) -> Tree {
    let mut f = Fixture::new();
    let top = f.named(&format!("{name}-top"), false);
    f.set(top, |c| {
        c.eval_cp = 743;
        c.set_flag(F_EXPANDED, true);
    });
    f.set_ext(top, |e| e.nodes_invested = 512_000_000);
    f.set_analysis(top, lines);
    let line = f.named(&format!("{name}-line"), true);
    f.set(line, |c| c.eval_cp = 743);
    f.set_ext(line, |e| e.nodes_invested = 512_000_000);
    f.edge(top, "e2e4", line);
    let mid = f.named(&format!("{name}-mid"), true);
    f.edge(top, "g1f3", mid);
    let mut ids = Vec::new();
    for (mv, eval, nodes) in replies {
        let r = f.named(&format!("{name}-{mv}"), false);
        if let Some(v) = eval {
            f.set(r, |c| c.eval_cp = *v);
        }
        f.set_ext(r, |e| e.nodes_invested = *nodes);
        f.edge(mid, mv, r);
        ids.push(r);
    }
    f.set(mid, |c| c.set_flag(F_EXPANDED, true));
    Tree { f, top, mid, replies: ids }
}

const LINES: &str = r#"[{"move": "e2e4", "eval_cp": 743}, {"move": "d2d4", "eval_cp": 700}]"#;

fn bought(t: &MemTasks, child: PosId) -> usize {
    t.tasks.keys().filter(|(c, _)| *c == child).count()
}

fn value(t: &Tree, id: PosId) -> (Option<i32>, String) {
    let b = t.f.stored(id);
    (b.value, b.mv.to_uci())
}

/// Every reply searched: Black's best one is the value of the move, at once,
/// and no search of the position between is bought.
#[test]
fn every_reply_searched_backs_up_and_buys_nothing() {
    let mut t = tree("ALL", LINES, &[("a7a6", Some(1500), M128), ("b7b6", Some(1600), M128)]);
    assert!(replies_searched(&t.f.g, t.mid));
    let (_, _, tasks) = t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.mid), (Some(1500), "a7a6".into()));
    assert_eq!(value(&t, t.top), (Some(1500), "g1f3".into()));
    assert_eq!(bought(&tasks, t.mid), 0);
}

/// One reply in the tree without a search: held and bought, as before.
#[test]
fn one_reply_missing_changes_nothing() {
    let mut t = tree("ONE", LINES, &[("a7a6", Some(1500), M128), ("b7b6", None, 0)]);
    assert!(!replies_searched(&t.f.g, t.mid));
    let (_, _, tasks) = t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(743), "e2e4".into()));
    assert_eq!(bought(&tasks, t.mid), 1);
}

/// A reply whose number is a claim (an eval with no nodes) is not searched.
#[test]
fn a_claimed_reply_is_not_searched() {
    let mut t = tree("CLAIM", LINES, &[("a7a6", Some(1500), M128), ("b7b6", Some(1600), 0)]);
    t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(743), "e2e4".into()));
}

/// Not every legal reply is in the tree yet.
#[test]
fn a_position_without_all_its_replies_is_still_a_floor() {
    let mut t = tree("PART", LINES, &[("a7a6", Some(1500), M128)]);
    t.f.set(t.mid, |c| c.set_flag(F_EXPANDED, false));
    t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(743), "e2e4".into()));
}

/// A proven reply needs no search.
#[test]
fn a_proven_reply_counts() {
    let mut t = tree("PROVEN", LINES, &[("a7a6", Some(1500), M128), ("b7b6", None, 0)]);
    t.f.close(t.replies[1], Status::WhiteWin, Closure::None, Proof::None);
    let (_, _, tasks) = t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(1500), "g1f3".into()));
    assert_eq!(bought(&tasks, t.mid), 0);
}

/// The last reply lands and is not Black's best: the value of the position
/// between does not move, and the one above must still take it now.
#[test]
fn the_last_reply_wakes_the_position_above() {
    let mut t = tree("LAST", LINES, &[("a7a6", Some(1500), M128), ("b7b6", None, 0)]);
    t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(743), "e2e4".into()));
    let before = value(&t, t.mid);
    let last = t.replies[1];
    t.f.set(last, |c| c.eval_cp = 1600);
    t.f.set_ext(last, |e| e.nodes_invested = M128);
    // The seeds of a landing: the position searched and its parents.
    t.f.ascent(&[last, t.mid]);
    assert_eq!(value(&t, t.mid), before);
    assert_eq!(value(&t, t.top), (Some(1500), "g1f3".into()));
}

/// The replies carry less search than the position above: the value stands,
/// and the search BKD-5.6 would ask for is not bought here either.
#[test]
fn cheaper_replies_do_not_buy_the_position_between() {
    let one = r#"[{"move": "e2e4", "eval_cp": 743}]"#;
    let mut t = tree("CHEAP", one, &[("a7a6", Some(1500), M128), ("b7b6", Some(1600), M128)]);
    let (_, _, tasks) = t.f.ascent(&[t.mid]);
    assert_eq!(value(&t, t.top), (Some(1500), "g1f3".into()));
    assert_eq!(bought(&tasks, t.mid), 0);
}

/// Only Black's positions: a White one still waits for its own search.
#[test]
fn a_white_position_is_still_a_floor() {
    let mut f = Fixture::new();
    let mid = f.named("WHITE-mid", false);
    let r = f.named("WHITE-r", true);
    f.set(r, |c| c.eval_cp = 1500);
    f.set_ext(r, |e| e.nodes_invested = M128);
    f.edge(mid, "a2a3", r);
    f.set(mid, |c| c.set_flag(F_EXPANDED, true));
    assert!(!replies_searched(&f.g, mid));
}
