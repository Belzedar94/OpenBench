//! The equal-value loop churn (production, 1-Dec-2026) and its fix, the
//! early echo (`ascent::loop_echo_child`, `RulesConfig::early_loop_echo`).
//!
//! A pointer loop longer than the repetition walk (`BACKED_CYCLE_MAX_PLIES`
//! = 32) is not caught by the loop rules.  Each climb through it lengthened
//! its members' distance by one more lap, rewriting every member again at
//! the same value, until the echo cut (BKD-1.3, 256 plies) dropped the
//! borrowed number.  With the fix the cut fires as soon as the loop is seen:
//! the same values, in one climb, with a fraction of the writes.

use av2_model::{Move, PosId};
use av2_rules::ascent::{AscentOpts, AscentReport, pointer_chain_loops, stale_backed_rows_with};
use av2_rules::config::RulesConfig;
use av2_rules::loops::V1Loops;
use av2_rules::purchase::MemTasks;
use av2_rules::repetition::BACKED_CYCLE_MAX_PLIES;
use av2_rules::testkit::Fixture;

const RING: usize = 40;

/// A ring of `RING` positions, each standing on the next at 1274 with the
/// distance counted round the ring (as production stores them, one member
/// behind the others), plus an optional searched exit from the first.
fn ring(exit: Option<i16>) -> (Fixture, Vec<PosId>) {
    const { assert!(RING > BACKED_CYCLE_MAX_PLIES) };
    let mut f = Fixture::new();
    let ids: Vec<PosId> = (0..RING).map(|i| f.named(&format!("R{i}"), i % 2 == 1)).collect();
    for i in 0..RING {
        f.edge(ids[i], "a1a2", ids[(i + 1) % RING]);
        f.set(ids[i], |c| {
            c.backed_eval = 1274;
            c.backed_move = Move::parse("a1a2").unwrap();
            c.backed_plies = (200 - i) as u16;
        });
    }
    if let Some(v) = exit {
        let e = f.named("EXIT", true);
        f.set(e, |c| c.eval_cp = v);
        f.set_ext(e, |x| x.nodes_invested = 128_000_000);
        f.edge(ids[0], "b1b2", e);
    }
    (f, ids)
}

fn climb(f: &mut Fixture, seeds: &[PosId], fix: bool) -> AscentReport {
    let cfg = RulesConfig { early_loop_echo: fix, ..RulesConfig::default() };
    f.ascent_loops_with(&cfg, seeds, AscentOpts::default(), &mut MemTasks::default(), &mut V1Loops::default()).0
}

fn state(f: &Fixture, ids: &[PosId]) -> Vec<(Option<i16>, String)> {
    ids.iter().map(|&id| (f.core(id).backed(), f.core(id).backed_move.to_uci())).collect()
}

#[test]
fn the_ring_is_a_pointer_loop_longer_than_the_repetition_walk() {
    let (f, ids) = ring(None);
    assert!(pointer_chain_loops(&f.g, ids[0], Move::parse("a1a2").unwrap(), 256));
    assert!(!pointer_chain_loops(&f.g, ids[0], Move::parse("a1a2").unwrap(), RING as u16 - 1), "the loop closes after RING steps");
}

/// The same end state with and without the fix (the echo dies either way),
/// reached with a fraction of the writes, and nothing left stale.
#[test]
fn the_early_echo_ends_where_the_creep_ends_with_fewer_writes() {
    let (mut off, ids) = ring(None);
    let (mut on, _) = ring(None);
    let mut r_off = climb(&mut off, &ids, false);
    let mut off_changed = r_off.changed;
    for _ in 0..30 {
        if r_off.changed == 0 {
            break;
        }
        r_off = climb(&mut off, &ids, false);
        off_changed += r_off.changed;
    }
    assert_eq!(r_off.changed, 0, "the creep comes to rest");
    let r_on = climb(&mut on, &ids, true);
    assert_eq!(state(&on, &ids), state(&off, &ids));
    assert!(r_on.loop_echoes >= 1, "{r_on:?}");
    assert!(off_changed >= 2 * RING as u64, "the creep rewrites the ring lap after lap: {off_changed}");
    assert!(r_on.changed <= RING as u64 + 1, "each member once: {r_on:?}");
    assert!(stale_backed_rows_with(&on.g, &ids, &mut V1Loops::default(), true).is_empty());
}

/// A loop with a searched exit: the exit decides, with or without the fix.
#[test]
fn a_ring_with_an_exit_takes_the_exit_as_before() {
    let (mut on, ids) = ring(Some(1300));
    let (mut off, _) = ring(Some(1300));
    climb(&mut on, &ids, true);
    climb(&mut off, &ids, false);
    assert_eq!(on.core(ids[0]).backed(), Some(1300));
    assert_eq!(on.core(ids[0]).backed_move.to_uci(), "b1b2");
    assert_eq!(state(&on, &ids), state(&off, &ids));
}

/// A long chain that does not loop is never cut early.
#[test]
fn a_long_line_is_not_an_echo() {
    let mut f = Fixture::new();
    let ids: Vec<PosId> = (0..RING).map(|i| f.named(&format!("L{i}"), i % 2 == 1)).collect();
    for i in 0..RING - 1 {
        f.edge(ids[i], "a1a2", ids[i + 1]);
    }
    let last = ids[RING - 1];
    f.set(last, |c| c.eval_cp = 1274);
    f.set_ext(last, |x| x.nodes_invested = 128_000_000);
    let (mut off, mut on) = (f.clone(), f);
    let r = climb(&mut on, &ids, true);
    climb(&mut off, &ids, false);
    assert_eq!(r.loop_echoes, 0);
    assert_eq!(on.core(ids[0]).backed(), Some(1274));
    assert_eq!(on.core(ids[0]).backed_plies as usize, RING - 1);
    assert_eq!(state(&on, &ids), state(&off, &ids));
}

/// Stickiness on a distance-only tie: two borrowed children at the same
/// value and support, both longer than the repetition walk; the row keeps
/// the one it stands on when the other becomes shorter, and moves when the
/// other becomes better.  Short chains keep BKD-6.1's order (shorter wins).
#[test]
fn a_distance_only_tie_keeps_the_stored_move() {
    let mut f = Fixture::new();
    let p = f.named("P", false);
    let a = f.named("A", true);
    let b = f.named("B", true);
    for (c, plies) in [(a, 245u16), (b, 247u16)] {
        let leaf = f.named(&format!("leaf{plies}"), false);
        f.edge(c, "a1a2", leaf);
        f.set(c, |x| {
            x.backed_eval = 1274;
            x.backed_move = Move::parse("a1a2").unwrap();
            x.backed_plies = plies;
        });
    }
    f.edge(p, "b1b2", a);
    f.edge(p, "c1c2", b);
    f.set(p, |x| {
        x.backed_eval = 1274;
        x.backed_move = Move::parse("c1c2").unwrap();
        x.backed_plies = 248;
    });
    let cfg_on = RulesConfig::default();
    let rows = |f: &Fixture| vec![av2_rules::backed::Row { id: p, core: f.core(p), nodes_invested: 0 }];
    let d_on = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, true).decided[&p];
    let d_off = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, false).decided[&p];
    assert_eq!((d_off.value, d_off.mv.to_uci().as_str(), d_off.plies), (Some(1274), "b1b2", 246), "BKD-6.1: the shorter wins");
    assert_eq!((d_on.value, d_on.mv.to_uci().as_str(), d_on.plies), (Some(1274), "c1c2", 248), "the stored move stays");
    // A better challenger still wins.
    f.set(a, |x| x.backed_eval = 1290);
    let d = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, true).decided[&p];
    assert_eq!((d.value, d.mv.to_uci().as_str()), (Some(1290), "b1b2"));
}
