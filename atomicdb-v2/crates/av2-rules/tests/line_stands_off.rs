//! BKD-1.5 off, the default since 23-Dec-2026, in its own test binary: the
//! switch is process-wide.

use av2_model::record::F_EXPANDED;
use av2_rules::testkit::{Fixture, mv};

/// The Nxg5 shape of `line_stands.rs`: without the rule the 128M child
/// decides the move, as v1.
#[test]
fn without_the_switch_the_shallower_child_decides() {
    assert!(!av2_rules::config::line_stands());
    let mut f = Fixture::new();
    let p = f.named("LSO-P", false);
    let a = f.named("LSO-a", true);
    f.edge(p, "a1a2", a);
    f.set(p, |c| {
        c.eval_cp = 1270;
        c.set_flag(F_EXPANDED, true);
    });
    f.set_ext(p, |e| e.nodes_invested = 640_000_000);
    f.set_analysis(
        p,
        r#"[{"move": "a1a2", "eval_cp": 1270, "mate": null, "raw": "info depth 37 multipv 1 score cp 1270 pv a1a2"}]"#,
    );
    f.set(a, |c| c.eval_cp = 1079);
    f.set_ext(a, |e| e.nodes_invested = 128_000_000);
    f.set_analysis(a, r#"[{"move": "b1b2", "eval_cp": 1079, "mate": null, "raw": "info depth 33 multipv 1 score cp 1079 pv b1b2"}]"#);
    f.ascent(&[p]);
    assert_eq!((f.stored(p).value, f.stored(p).mv), (Some(1079), mv("a1a2")));
}
