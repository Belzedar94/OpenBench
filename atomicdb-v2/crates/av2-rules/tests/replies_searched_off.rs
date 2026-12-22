//! BKD-3.5 switched off (`AV2_REPLIES_SEARCHED=0`), in its own test binary:
//! the switch is process-wide.

use av2_model::record::F_EXPANDED;
use av2_rules::testkit::{Fixture, mv};

#[test]
fn without_the_switch_the_position_waits_for_its_own_search() {
    av2_rules::config::set_replies_searched(false);
    let mut f = Fixture::new();
    let top = f.named("RSO-top", false);
    f.set(top, |c| {
        c.eval_cp = 743;
        c.set_flag(F_EXPANDED, true);
    });
    f.set_ext(top, |e| e.nodes_invested = 512_000_000);
    f.set_analysis(top, r#"[{"move": "e2e4", "eval_cp": 743}, {"move": "d2d4", "eval_cp": 700}]"#);
    let line = f.named("RSO-line", true);
    f.set(line, |c| c.eval_cp = 743);
    f.set_ext(line, |e| e.nodes_invested = 512_000_000);
    f.edge(top, "e2e4", line);
    let mid = f.named("RSO-mid", true);
    f.edge(top, "g1f3", mid);
    let r = f.named("RSO-r", false);
    f.set(r, |c| c.eval_cp = 1500);
    f.set_ext(r, |e| e.nodes_invested = 128_000_000);
    f.edge(mid, "a7a6", r);
    f.set(mid, |c| c.set_flag(F_EXPANDED, true));
    let (_, _, tasks) = f.ascent(&[mid]);
    assert_eq!((f.stored(top).value, f.stored(top).mv), (Some(743), mv("e2e4")));
    assert_eq!(tasks.tasks.keys().filter(|(c, _)| *c == mid).count(), 1);
}
