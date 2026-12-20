//! `AV2_WALKED_ONE_PLY=0`: a walked value climbs any number of plies, as in
//! v1.  A binary of its own, because the switch is process-wide and the
//! other tests run with it on.

use av2_rules::config::{set_walked_one_ply, walked_one_ply};
use av2_rules::testkit::Fixture;

#[test]
fn without_the_switch_a_walked_value_climbs_two_plies() {
    assert!(walked_one_ply(), "on by default");
    set_walked_one_ply(false);
    let mut f = Fixture::new();
    let top = f.named("WK-top", true);
    let mid = f.named("WK-mid", false);
    let leaf = f.named("WK-leaf", true);
    f.set(leaf, |c| c.eval_cp = 500);
    f.edge(top, "a7a6", mid);
    f.edge(mid, "a2a3", leaf);
    f.ascent(&[leaf, mid, top]);
    let t = f.stored(top);
    assert_eq!((t.value, t.plies), (Some(500), 2));
}
