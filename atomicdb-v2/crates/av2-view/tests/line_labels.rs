//! v1's line labels ("1. Nf3 f6 … ", "… Nf6"):
//! ports of `atomicdb/test_lineage_render.py` and the label tests of
//! `atomicdb/tests.py` (milestones, transpositions, fragments, the parent
//! cap), plus the declared-route labels of `_walk_route_labels`.

use av2_model::{Closure, PosId, Proof, Status};
use av2_rules::testkit::{Fixture, play};
use av2_view::lineage::{
    LINEAGE_SEARCH_MAX_PLIES, Limits, Step, format_san_line, line_labels, line_to_root, line_to_root_with, route_reading,
};
use av2_view::source::Pos;

/// `_line(plies)`: `M0`, `M1`, ... alternating from White.
fn line(plies: usize) -> Vec<Step> {
    (0..plies).map(|i| Step { uci: String::new(), san: format!("M{i}"), key: i.to_string(), white: i % 2 == 0 }).collect()
}

// ---- DistinctDeepPreviewTests

#[test]
fn middle_ellipsis_keeps_consecutive_previews_apart() {
    let a = format_san_line(true, false, &line(14), 10, false);
    let b = format_san_line(true, false, &line(15), 10, false);
    assert!(a.contains('\u{2026}'));
    assert_ne!(a, b);
}

#[test]
fn small_budgets_keep_a_recognisable_head() {
    let preview = format_san_line(true, false, &line(30), 10, false);
    let head = preview.split(" \u{2026} ").next().unwrap();
    assert!(head.split_whitespace().count() >= 3, "{preview}");
}

// ---- FormatSanLineTests

#[test]
fn a_short_line_is_numbered_from_move_one() {
    let text = format_san_line(true, false, &line(4), 16, false);
    assert!(text.starts_with("1. M0 M1 2. M2 M3"), "{text}");
    assert!(!text.contains('\u{2026}'));
}

#[test]
fn a_long_line_keeps_its_head_and_its_tail() {
    let text = format_san_line(true, false, &line(60), 16, false);
    assert!(text.starts_with("1. M0"));
    assert!(text.contains('\u{2026}'));
    assert!(text.contains("M59"));
}

#[test]
fn a_long_line_never_starts_with_the_ellipsis() {
    let text = format_san_line(true, false, &line(90), 16, false);
    assert!(!text.starts_with('\u{2026}'));
}

#[test]
fn keep_head_still_means_head_only() {
    let text = format_san_line(true, false, &line(60), 10, true);
    assert!(text.starts_with("1. M0"));
    assert!(text.ends_with('\u{2026}'));
}

#[test]
fn a_budget_exhausted_line_keeps_its_last_moves() {
    let text = format_san_line(false, false, &line(LINEAGE_SEARCH_MAX_PLIES), 16, false);
    assert_eq!(text, "\u{2026} M92 M93 M94 M95");
}

#[test]
fn a_short_orphan_fragment_keeps_its_old_honest_shape() {
    let text = format_san_line(false, false, &line(2), 16, false);
    assert!(text.starts_with("\u{2026} "));
}

#[test]
fn an_empty_line_is_unchanged() {
    assert_eq!(format_san_line(true, false, &[], 16, false), "");
    assert_eq!(format_san_line(false, false, &[], 16, false), "\u{2026}");
}

#[test]
fn the_search_ceiling_covers_the_deep_tree() {
    const { assert!(LINEAGE_SEARCH_MAX_PLIES >= 96) };
}

// ---- AliveLineagePreferenceTests

fn start(f: &mut Fixture) -> PosId {
    let root = f.pos(&av2_chess::start_fen());
    f.expand_opening(root);
    root
}

fn first_two_children(f: &Fixture, root: PosId) -> (PosId, PosId) {
    let mut kids: Vec<(String, PosId)> = f.children(root).iter().map(|e| (e.mv.to_uci(), e.child)).collect();
    kids.sort();
    (kids[0].1, kids[1].1)
}

fn fen(f: &Fixture, id: PosId) -> String {
    av2_model::GraphRead::fen(&f.g, id).unwrap()
}

#[test]
fn the_walk_prefers_an_unsolved_parent() {
    let mut f = Fixture::new();
    let root = start(&mut f);
    let (solved, open) = first_two_children(&f, root);
    let via_solved = av2_chess::legal_moves(&fen(&f, solved)).unwrap()[0].clone();
    let grand = f.child(solved, &via_solved);
    let via_open = av2_chess::legal_moves(&fen(&f, open)).unwrap()[0].clone();
    f.edge(open, &via_open, grand);
    f.close(solved, Status::WhiteWin, Closure::Minimax, Proof::None);
    let l = line_to_root(&f.g, grand, 64).unwrap();
    assert_eq!(l.steps[l.steps.len() - 2].1, open, "the breadcrumb goes through the living parent");
}

#[test]
fn all_solved_paths_still_yield_a_lineage() {
    let mut f = Fixture::new();
    let root = start(&mut f);
    let (only, _) = first_two_children(&f, root);
    let via = av2_chess::legal_moves(&fen(&f, only)).unwrap()[0].clone();
    let grand = f.child(only, &via);
    f.close(only, Status::WhiteWin, Closure::Minimax, Proof::None);
    let l = line_to_root(&f.g, grand, 64).unwrap();
    assert!(!l.steps.is_empty());
    assert!(l.from_root());
}

// ---- CappedWalkLabelTests

#[test]
fn a_node_capped_walk_shows_its_last_moves() {
    let mut f = Fixture::new();
    let mut pos = f.pos(&av2_chess::start_fen());
    for uci in ["a2a3", "a7a6", "b2b3", "b7b6"] {
        pos = f.child(pos, uci);
    }
    let lim = Limits { max_nodes: 2, ..Limits::default() };
    let l = line_to_root_with(&f.g, pos, 96, &lim).unwrap();
    let text = format_san_line(l.from_root(), l.capped, &l.named_steps(&f.g), 16, false);
    assert!(text.starts_with("\u{2026} ") && text.ends_with("b6"), "{text}");
}

/// More parents than the walk may visit, and the one on the line among those
/// left out: the line that first led to the position, not a fragment.
#[test]
fn a_position_with_too_many_parents_shows_the_line_that_led_to_it() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let before = chain(&mut f, root, &["g1f3", "f7f6", "b1c3"]);
    let pos = f.child(before, "c7c6");
    let mut fakes = 0;
    for m in av2_chess::legal_moves(&av2_chess::start_fen()).unwrap().iter().filter(|m| *m != "g1f3") {
        let fake = f.pos(&play(&av2_chess::start_fen(), m));
        f.edge(fake, "a1a2", pos);
        fakes += 1;
    }
    assert!(fakes > Limits::default().max_parents_per_child);
    // Solved parents go last, so the real one is past the ceiling.
    f.close(before, Status::WhiteWin, Closure::Minimax, Proof::None);
    assert!(!line_to_root_with(&f.g, pos, 96, &Limits::default()).unwrap().from_root(), "the walk alone does not get there");
    assert_eq!(line_labels(&f.g, pos, 10).1, "1. Nf3 f6 2. Nc3 c6");
}

/// A position that was in the tree before its parents, and an older parent
/// that leads nowhere: the climb goes back and finds the line.
#[test]
fn the_climb_goes_back_from_a_parent_that_leads_nowhere() {
    let mut f = Fixture::new();
    let line = ["g1f3", "f7f6", "b1c3", "c7c6"];
    let fens: Vec<String> = (0..=4).map(|n| line[..n].iter().fold(av2_chess::start_fen(), |p, m| play(&p, m))).collect();
    let pos = f.pos(&fens[4]);
    // Parents out of nowhere, one of them older than the start position.
    for m in av2_chess::legal_moves(&av2_chess::start_fen()).unwrap().iter().filter(|m| *m != "g1f3") {
        let fake = f.pos(&play(&av2_chess::start_fen(), m));
        f.edge(fake, "a1a2", pos);
    }
    let mut cur = f.pos(&fens[0]);
    for (m, fen) in line.iter().zip(&fens[1..]) {
        let next = f.pos(fen);
        f.edge(cur, m, next);
        cur = next;
    }
    let before = f.pos(&fens[3]);
    f.close(before, Status::WhiteWin, Closure::Minimax, Proof::None);
    assert_eq!(line_labels(&f.g, pos, 10).1, "1. Nf3 f6 2. Nc3 c6");
}

// ---- tests.py: labels on real lines

fn chain(f: &mut Fixture, from: PosId, moves: &[&str]) -> PosId {
    let mut cur = from;
    for m in moves {
        cur = f.child(cur, m);
    }
    cur
}

#[test]
fn milestone_preview_starts_at_the_opening_and_the_full_line_is_whole() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let cur = chain(&mut f, root, &["g1f3", "g8f6", "b1c3", "b8c6", "e2e3", "e7e6", "d2d3", "d7d6", "f1e2", "f8e7", "e1g1", "e8g8"]);
    let (preview, full) = line_labels(&f.g, cur, 10);
    assert!(preview.starts_with("1. Nf3 Nf6"), "{preview}");
    assert!(preview.contains(" \u{2026} "), "{preview}");
    assert!(preview.ends_with("O-O"), "{preview}");
    assert!(full.contains("6. O-O O-O"), "{full}");
}

#[test]
fn a_reversible_transposition_uses_the_shortest_line_from_the_start() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let moves = [
        "g1f3", "f7f6", "e2e3", "d7d5", "f3g5", "c8g4", "f2f3", "f6g5", "b1c3", "c7c6", "c3b5", "c6b5", "d2d4", "e7e6", "e3e4", "a7a6",
        "g2g3", "g8f6", "c2c3", "b7b5", "h2h3", "g7g6", "c1g5", "f8h6", "d1b3", "h6f8", "b3d1", "f8h6", "f1e2", "a6a5", "d1b3", "e8g8",
        "b3a3", "a5a4",
    ];
    let cur = chain(&mut f, root, &moves);
    let (_, full) = line_labels(&f.g, cur, 10);
    assert!(full.starts_with("1. Nf3 f6"), "{full}");
    assert!(full.contains("13. Be2 a5"), "{full}");
    assert!(!full.contains("Bf8"), "{full}");
}

#[test]
fn a_disconnected_fragment_does_not_invent_a_move_number() {
    let mut f = Fixture::new();
    // The start position -> Nf3 edge is deliberately missing.
    let top = f.pos(&play(&av2_chess::start_fen(), "g1f3"));
    let target = f.child(top, "g8f6");
    assert_eq!(line_labels(&f.g, target, 10), ("\u{2026} Nf6".to_string(), "\u{2026} Nf6".to_string()));
    assert_eq!(line_labels(&f.g, top, 10), ("\u{2026}".to_string(), "\u{2026}".to_string()));
    let l = line_to_root(&f.g, target, 64).unwrap();
    assert_eq!(l.top, top);
}

#[test]
fn the_parent_cap_keeps_the_direct_start_position_edge() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let target = f.child(root, "e2e4");
    // Pathological extra parents, sorting before and after the root by key.
    for m in av2_chess::legal_moves(&av2_chess::start_fen()).unwrap() {
        if m != "e2e4" {
            let fake = f.pos(&play(&av2_chess::start_fen(), &m));
            f.edge(fake, "a1a2", target);
        }
    }
    let lim = Limits { max_parents_per_child: 1, max_edge_rows: 1, ..Limits::default() };
    let l = line_to_root_with(&f.g, target, 96, &lim).unwrap();
    let steps = l.named_steps(&f.g);
    assert_eq!(format_san_line(l.from_root(), l.capped, &steps, 10, false), "1. e4");
    assert_eq!(line_labels(&f.g, target, 10), ("1. e4".to_string(), "1. e4".to_string()));
}

// ---- `_walk_route_labels`: a request's declared route

#[test]
fn a_declared_route_is_labelled_by_its_own_move_order() {
    let mut f = Fixture::new();
    let root = f.pos(&av2_chess::start_fen());
    let a = chain(&mut f, root, &["g1f3", "g8f6", "b1c3"]);
    // The same position by another order: b1c3 first.
    let b1 = f.child(root, "b1c3");
    let b2 = f.child(b1, "g8f6");
    f.edge(b2, "g1f3", a);
    let key = Pos::load(&f.g, a).key;
    let r = route_reading(&f.g, "b1c3,g8f6,g1f3", &key, 10, None).unwrap();
    assert_eq!((r.preview.as_str(), r.full.as_str()), ("1. Nc3 Nf6 2. Nf3", "1. Nc3 Nf6 2. Nf3"));
    assert_eq!(r.opening, "");
    // Every refusal of `_validated_play_route` is no label.
    assert!(route_reading(&f.g, "b1c3,g8f6", &key, 10, None).is_none(), "does not reach the target");
    assert!(route_reading(&f.g, "e2e4,e7e5,g1f3", &key, 10, None).is_none(), "not materialised / wrong target");
    assert!(route_reading(&f.g, "b1c3,g8f6,g1f4", &key, 10, None).is_none(), "illegal");
    assert!(route_reading(&f.g, "b1c3,b8a6,c3b1,a6b8,g1f3", &key, 10, None).is_none(), "repeats a position");
    assert!(route_reading(&f.g, "B1C3", &key, 10, None).is_none(), "not a UCI token");
    assert!(route_reading(&f.g, "", &key, 10, None).is_none());
}
