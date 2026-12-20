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
        // The anchor the echo outlived: production keeps its weight.
        f.set_ext(ids[i], |x| x.backed_nodes = 128_000_000);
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
    let cfg = RulesConfig { early_loop_echo: fix, hold_oscillations: false, ..RulesConfig::default() };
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

/// The sweep's check (`stale_backed_rows_for`) decides a level as the ascent
/// does with the same `RulesConfig`: with `early_loop_echo` off (the default
/// since 1-Dec-2026) the rows it reports are exactly the rows one level of
/// that ascent rewrites.  The early-echo check would report ring members the
/// ascent rewrites with what they store, run after run, without end.
#[test]
fn the_check_and_the_ascent_agree_without_the_early_echo() {
    let (f, ids) = ring(None);
    let cfg = RulesConfig::default();
    assert!(!cfg.early_loop_echo);
    let found: Vec<PosId> =
        av2_rules::ascent::stale_backed_rows_for(&f.g, &ids, &mut V1Loops::default(), &cfg).into_iter().map(|t| t.0).collect();
    let mut one = f.clone();
    let opts = AscentOpts { max_plies: Some(1), ..AscentOpts::default() };
    let report = one.ascent_loops_with(&cfg, &ids, opts, &mut MemTasks::default(), &mut V1Loops::default()).0;
    let mut written = report.written_keys.clone();
    written.sort();
    assert_eq!(found, written, "the check finds what the ascent changes");
    assert!(!found.is_empty() && !report.rested_keys.is_empty(), "{report:?}");
    // And it decides what the ascent writes; the early-echo check decides a
    // number that ascent never writes, so the row stays "stale" after its
    // repair.
    let decided = |rows: Vec<(PosId, av2_rules::backed::Backed, av2_rules::backed::Backed)>| -> Vec<(PosId, Option<i16>, String, i64)> {
        rows.into_iter().map(|(id, _, d)| (id, d.value.map(|v| v as i16), d.mv.to_uci(), d.plies)).collect()
    };
    let now: Vec<(PosId, Option<i16>, String, i64)> = written
        .iter()
        .map(|&id| (id, one.core(id).backed(), one.core(id).backed_move.to_uci(), one.core(id).backed_plies as i64))
        .collect();
    assert_eq!(decided(av2_rules::ascent::stale_backed_rows_for(&f.g, &ids, &mut V1Loops::default(), &cfg)), now);
    assert_ne!(decided(stale_backed_rows_with(&f.g, &ids, &mut V1Loops::default(), true)), now);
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
        f.set_ext(c, |x| x.backed_nodes = 128_000_000);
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
    let d_on = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, false, true).decided[&p];
    let d_off = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, false, false).decided[&p];
    assert_eq!((d_off.value, d_off.mv.to_uci().as_str(), d_off.plies), (Some(1274), "b1b2", 246), "BKD-6.1: the shorter wins");
    assert_eq!((d_on.value, d_on.mv.to_uci().as_str(), d_on.plies), (Some(1274), "c1c2", 248), "the stored move stays");
    // A better challenger still wins.
    f.set(a, |x| x.backed_eval = 1290);
    let d = av2_rules::ascent::decide_level(&f.g, &rows(&f), &mut V1Loops::default(), cfg_on.echo_plies, false, true).decided[&p];
    assert_eq!((d.value, d.mv.to_uci().as_str()), (Some(1290), "b1b2"));
}

// ------------------------------------------------------------ oscillations

mod oscillation {
    use av2_model::record::{F_BLACK_TO_MOVE, F_EXPANDED, NO_CP};
    use av2_model::{Core, Edge, Ext, GraphRead, GraphWrite, Key, Move, PosId};
    use av2_rules::ascent::AscentOpts;
    use av2_rules::config::RulesConfig;
    use av2_rules::loops::V1Loops;
    use av2_rules::purchase::MemTasks;
    use av2_rules::testkit::Fixture;
    use proptest::prelude::*;
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    type Spec = Vec<(bool, bool, Option<i16>, u8, Option<i16>, u16, Vec<usize>)>;

    fn spec() -> impl Strategy<Value = Spec> {
        (3usize..16).prop_flat_map(|n| {
            proptest::collection::vec(
                (
                    any::<bool>(),
                    any::<bool>(),
                    proptest::option::of(-40i16..40),
                    0u8..3,
                    proptest::option::of(-40i16..40),
                    0u16..6,
                    proptest::collection::vec(0..n, 1..4),
                ),
                n,
            )
        })
    }

    fn build(s: &Spec, acyclic: bool) -> Fixture {
        let mut f = Fixture::new();
        for (i, (black, expanded, eval, nodes, backed, plies, _)) in s.iter().enumerate() {
            let mut c = Core::default();
            if *black {
                c.flags |= F_BLACK_TO_MOVE;
            }
            c.set_flag(F_EXPANDED, *expanded);
            c.eval_cp = eval.unwrap_or(NO_CP);
            c.backed_eval = backed.unwrap_or(NO_CP);
            c.backed_plies = *plies;
            let id = f.g.create(Key::of_canonical_fen(&format!("o{i}")).fingerprint(), None, c).unwrap();
            let n = [0u64, 8_000_000, 128_000_000][*nodes as usize];
            if n > 0 {
                f.g.put_ext(id, Ext { nodes_invested: n, visits: 1, ..Ext::default() }).unwrap();
            }
        }
        for (i, (.., edges)) in s.iter().enumerate() {
            let mut es: Vec<Edge> = Vec::new();
            for (j, &t) in edges.iter().enumerate() {
                if t == i || (acyclic && t < i) || es.iter().any(|e| e.child.0 == t as u64) {
                    continue;
                }
                es.push(Edge { child: PosId(t as u64), mv: Move::new((j % 8) as u8, (16 + j) as u8, 0) });
            }
            if !es.is_empty() {
                f.g.set_children(PosId(i as u64), &es).unwrap();
            }
        }
        // Stored backed moves pointing at real children (else they are noise).
        for i in 0..f.g.len() {
            let id = PosId(i);
            let mut es = Vec::new();
            f.g.children(id, &mut es);
            let first = es.first().map(|e| e.mv).unwrap_or(Move::NONE);
            f.set(id, |c| {
                if c.backed().is_some() {
                    c.backed_move = first;
                }
            });
        }
        f
    }

    fn run(f: &mut Fixture, hold: bool, echo: u16) -> av2_rules::ascent::AscentReport {
        let cfg = RulesConfig { hold_oscillations: hold, echo_plies: echo, ..RulesConfig::default() };
        let all: Vec<PosId> = (0..f.g.len()).map(PosId).collect();
        f.ascent_loops_with(&cfg, &all, AscentOpts::default(), &mut MemTasks::default(), &mut V1Loops::default()).0
    }

    fn cols(f: &Fixture) -> Vec<(i16, Move, u16)> {
        (0..f.g.len()).map(|i| f.core(PosId(i))).map(|c| (c.backed_eval, c.backed_move, c.backed_plies)).collect()
    }

    /// On DAGs nothing oscillates: the hold never fires and the state is
    /// the same as without it.
    #[test]
    fn on_dags_the_hold_changes_nothing() {
        let mut runner = TestRunner::deterministic();
        for _ in 0..400 {
            let s = spec().new_tree(&mut runner).unwrap().current();
            let (mut a, mut b) = (build(&s, true), build(&s, true));
            let ra = run(&mut a, true, 256);
            run(&mut b, false, 256);
            assert_eq!(ra.oscillations, 0);
            assert_eq!(cols(&a), cols(&b));
        }
    }

    /// On graphs with cycles and a short echo cut (values that come back
    /// round a loop and die at the cut, as the 1-Dec production cluster
    /// did), climbs do go round cycles of values; the hold stops each at
    /// its first return, so it writes less, and it never writes a value the
    /// row already left in that ascent.
    #[test]
    fn on_cycles_the_hold_stops_value_cycles() {
        let mut runner = TestRunner::deterministic();
        let (mut fired, mut with, mut without) = (0u64, 0u64, 0u64);
        for _ in 0..1500 {
            let s = spec().new_tree(&mut runner).unwrap().current();
            let (mut a, mut b) = (build(&s, false), build(&s, false));
            let ra = run(&mut a, true, 3);
            let rb = run(&mut b, false, 3);
            fired += ra.oscillations;
            with += ra.changed;
            without += rb.changed;
            assert!(ra.changed <= rb.changed + ra.oscillations * 64, "{ra:?} vs {rb:?}");
        }
        eprintln!("value cycles held: {fired}; writes with the hold {with}, without {without}");
        assert!(fired > 0, "the generator must produce value cycles");
        assert!(with < without);
    }
}
