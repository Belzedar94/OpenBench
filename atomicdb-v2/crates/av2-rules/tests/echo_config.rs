//! BKD-1.3: the echo cut is configuration (`RulesConfig::echo_plies` for the
//! ascent, `LoopCosts::echo_plies` for the loop rules), as v1's
//! `test_backup_echo.py::EchoFamilyTests` patches `BACKED_ECHO_PLIES`.

use av2_model::record::F_EXPANDED;
use av2_rules::ascent::{AscentEnv, AscentOpts, backup_backed_evals};
use av2_rules::backed::{children_of, children_of_with};
use av2_rules::config::{BACKED_ECHO_PLIES, RulesConfig};
use av2_rules::effects::Recorder;
use av2_rules::loops::NoLoops;
use av2_rules::purchase::MemTasks;
use av2_rules::testkit::Fixture;

/// P (White) with one child C whose backed 500 was carried one ply past the
/// echo bound; C's own search says 100.
fn graph() -> (Fixture, av2_model::PosId) {
    let mut f = Fixture::new();
    let p = f.named("ECHO-P", false);
    let c = f.named("ECHO-C", true);
    f.edge(p, "a1a2", c);
    f.set(p, |core| {
        core.set_flag(F_EXPANDED, true);
        core.eval_cp = 0;
    });
    f.set_ext(p, |e| e.nodes_invested = 1_000_000);
    f.set(c, |core| {
        core.eval_cp = 100;
        core.backed_eval = 500;
        core.backed_move = av2_model::Move::parse("h7h6").unwrap();
        core.backed_plies = BACKED_ECHO_PLIES + 1;
    });
    f.set_ext(c, |e| {
        e.nodes_invested = 1_000_000;
        e.backed_nodes = 1_000_000;
    });
    (f, p)
}

#[test]
fn the_echo_bound_decides_what_a_child_gives() {
    let (f, p) = graph();
    assert_eq!(children_of(&f.g, p, &mut Vec::new())[0].value, Some(100), "past the bound: the child's own measure");
    assert_eq!(children_of_with(&f.g, p, &mut Vec::new(), u16::MAX)[0].value, Some(500), "no bound: the backed value");
}

#[test]
fn the_ascent_reads_the_bound_from_the_config() {
    for (echo, expected) in [(BACKED_ECHO_PLIES, 100), (u16::MAX, 500)] {
        let (mut f, p) = graph();
        let cfg = RulesConfig { echo_plies: echo, ..RulesConfig::default() };
        let mut rec = Recorder::default();
        let mut tasks = MemTasks::default();
        let mut loops = NoLoops;
        let mut env = AscentEnv { cfg: &cfg, effects: &mut rec, tasks: &mut tasks, loops: &mut loops };
        backup_backed_evals(&mut f.g, &[p], AscentOpts::default(), &mut env).unwrap();
        assert_eq!(f.core(p).backed(), Some(expected), "echo_plies {echo}");
    }
}
