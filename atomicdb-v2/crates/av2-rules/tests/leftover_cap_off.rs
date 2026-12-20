//! `AV2_LEFTOVER_CAP=0`: with math_god's leftover-replies rule (BKD-4.4)
//! switched off, a Black position with unopened replies takes its best
//! opened reply again, as v1 did.  Its own test binary: the switch is
//! process-wide, and the other files run with it on.

use av2_model::record::F_EXPANDED;
use av2_rules::testkit::Fixture;

#[test]
fn the_switch_off_restores_v1() {
    av2_rules::config::set_leftover_cap(false);
    let mut f = Fixture::new();
    let p = f.named("OFF-P", true);
    f.set(p, |c| {
        c.set_flag(F_EXPANDED, true);
        c.eval_cp = 1287;
    });
    f.set_ext(p, |e| e.nodes_invested = 2_000_000_000);
    f.set_analysis(p, r#"[{"move": "m0", "eval_cp": 1287}, {"move": "m1", "eval_cp": 1326}]"#);
    let c = f.named("OFF-C", false);
    f.set(c, |c| c.eval_cp = 1600);
    f.set_ext(c, |e| e.nodes_invested = 128_000_000);
    f.edge(p, "e8c8", c);
    let u = f.named("OFF-U", false);
    f.edge(p, "a7a6", u);
    f.ascent(&[p]);
    let b = f.stored(p);
    assert_eq!(b.value, Some(1600));
    assert_eq!(b.mv.to_uci(), "e8c8");
    av2_rules::config::set_leftover_cap(true);
    f.ascent(&[p]);
    assert_eq!(f.stored(p).value, Some(1326), "on again: held at the worst line");
}
