//! `AV2_COMPLETE_DISCREPANCIES=0`: a complete branch records no discrepancy,
//! as in v1.  A binary of its own, because the switch is process-wide and the
//! other tests run with it on.

use av2_rules::ascent::AscentOpts;
use av2_rules::config::{RulesConfig, complete_discrepancies, set_complete_discrepancies};
use av2_rules::purchase::MemTasks;
use av2_rules::testkit::Fixture;

#[test]
fn without_the_switch_a_complete_branch_buys_nothing() {
    assert!(complete_discrepancies(), "on by default");
    set_complete_discrepancies(false);
    let mut f = Fixture::new();
    let parent = f.named("CB-parent", false);
    f.set(parent, |c| {
        c.eval_cp = 100;
        c.set_flag(av2_model::record::F_EXPANDED, true);
    });
    f.set_ext(parent, |e| e.nodes_invested = 10_000_000_000);
    let a = f.named("CB-a", true);
    f.set(a, |c| c.eval_cp = 900);
    f.set_ext(a, |e| e.nodes_invested = 128_000_000);
    let b = f.named("CB-b", true);
    f.set(b, |c| c.eval_cp = 50);
    f.set_ext(b, |e| e.nodes_invested = 128_000_000);
    f.edge(parent, "a1a2", a);
    f.edge(parent, "a1a3", b);
    let mut tasks = MemTasks::default();
    f.ascent_with(&RulesConfig::default(), &[parent], AscentOpts::default(), &mut tasks);
    assert_eq!(f.stored(parent).value, Some(900));
    assert!(tasks.tasks.is_empty());
}
