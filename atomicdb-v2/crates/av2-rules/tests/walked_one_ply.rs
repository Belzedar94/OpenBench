//! BKD-1.4 (v2 only; Eclipsia's complaint, approved by jean on 20-Dec-2026):
//! a walked value, one with no engine node behind it, counts for one ply.
//! The switch off (`AV2_WALKED_ONE_PLY=0`) is in `walked_one_ply_off.rs`.

use av2_rules::testkit::Fixture;

/// `top` (Black to move) -> a7a6 -> `mid` (White to move) -> a2a3 -> `leaf`,
/// a claim of 500 with no search behind it.  Nothing is searched or expanded.
fn walked_line(f: &mut Fixture) -> (av2_model::PosId, av2_model::PosId, av2_model::PosId) {
    let top = f.named("WK-top", true);
    let mid = f.named("WK-mid", false);
    let leaf = f.named("WK-leaf", true);
    f.set(leaf, |c| c.eval_cp = 500);
    f.edge(top, "a7a6", mid);
    f.edge(mid, "a2a3", leaf);
    (top, mid, leaf)
}

/// The claim backs up one ply ("walked 1"), not two.
#[test]
fn a_walked_value_counts_for_one_ply() {
    let mut f = Fixture::new();
    let (top, mid, leaf) = walked_line(&mut f);
    f.ascent(&[leaf, mid, top]);
    let m = f.stored(mid);
    assert_eq!((m.value, m.plies, m.quality), (Some(500), 1, 0));
    assert_eq!(f.stored(top).value, None, "walked 2 no longer feeds the parent");
}

/// A walked child with a number of its own (a claim) is read as that number:
/// one ply from where it stands.  (`mid` is expanded, so its complete
/// coverage takes the leaf's 500 over its own 300.)
#[test]
fn a_walked_child_is_read_as_its_own_number() {
    let mut f = Fixture::new();
    let (top, mid, leaf) = walked_line(&mut f);
    f.set(mid, |c| {
        c.eval_cp = 300;
        c.set_flag(av2_model::record::F_EXPANDED, true);
    });
    f.ascent(&[leaf, mid, top]);
    assert_eq!((f.stored(mid).value, f.stored(mid).plies), (Some(500), 1));
    let t = f.stored(top);
    assert_eq!((t.value, t.mv.to_uci().as_str(), t.plies), (Some(300), "a7a6", 1));
}

/// Once the position the value sits on is searched, it feeds its parent
/// again, at its search's weight.
#[test]
fn a_searched_position_feeds_its_parent_again() {
    let mut f = Fixture::new();
    let (top, mid, leaf) = walked_line(&mut f);
    f.set(mid, |c| c.eval_cp = 480);
    f.set_ext(mid, |e| e.nodes_invested = 128_000_000);
    f.ascent(&[leaf, mid, top]);
    let t = f.stored(top);
    assert_eq!((t.value, t.mv.to_uci().as_str()), (Some(480), "a7a6"));
    assert_eq!(t.quality, 128_000_000);
}

/// A value with weight below it is not walked, however far it climbs.
#[test]
fn a_value_with_a_search_below_it_climbs_as_before() {
    let mut f = Fixture::new();
    let (top, mid, leaf) = walked_line(&mut f);
    f.set_ext(leaf, |e| e.nodes_invested = 10_000_000);
    f.ascent(&[leaf, mid, top]);
    let t = f.stored(top);
    assert_eq!((t.value, t.plies), (Some(500), 2));
}
