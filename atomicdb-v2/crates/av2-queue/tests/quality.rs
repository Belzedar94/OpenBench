//! The quality arm's purchases (Q-8.15): `test_arm_rate_budget.py::QualityRateTests`,
//! `test_quality_tolerance.py::QualityConvergenceTests` (the purchase half; whether a
//! discrepancy exists is the backed ascent's, BKD-11), `test_idle_pool_budget.py::QualityArmTests`,
//! `test_sweep.py::InteriorRungPolicyTests` (quality rows).

mod common;

use av2_model::Status;
use av2_queue::consts::*;
use av2_queue::quality::*;
use av2_queue::*;
use common::*;

const ONCE: u64 = 128_001_500;

fn pick(parent: u64, mv: &str, quality: u64) -> QualityPick {
    QualityPick { parent, mv: mv.into(), quality }
}

fn buy(h: &mut H, p: QualityPurchase) -> (usize, Vec<Event>) {
    let a = h.apply(Input::Quality { now: h.now, purchase: p });
    let Output::Made { count } = a.output else { panic!() };
    (count, a.events)
}

fn converge(h: &mut H, picks: Vec<QualityPick>) -> usize {
    buy(h, QualityPurchase::Convergence { discrepancies: picks }).0
}

fn cycle(h: &mut H, picks: Vec<QualityPick>) -> usize {
    buy(h, QualityPurchase::CycleDisambiguation { picks }).0
}

/// A parent and one child through `mv`.
fn pair(h: &mut H, mv: &str) -> (u64, u64) {
    let parent = h.pos();
    let child = h.pos();
    h.env.edge(parent, mv, child);
    h.env.info(child).white_to_move = false;
    (parent, child)
}

fn tasks_of(h: &H, pos: u64) -> Vec<Task> {
    h.q.tasks().filter(|t| t.pos == pos).cloned().collect()
}

/// test_arm_rate_budget.py::QualityRateTests (all four) + ArmRateReceiptTests::test_another_arm_is_another_receipt
#[test]
fn one_hourly_bag_for_both_buyers() {
    let tight = |h: &mut H, rate: u32| {
        h.config(|c| {
            c.arm_rates.insert(ARM_QUALITY.into(), rate);
        })
    };
    // ::test_the_convergence_stops_at_its_hourly_count
    let mut h = H::new();
    tight(&mut h, 2);
    let (parent, child) = pair(&mut h, "a1a2");
    h.q.import_arm_created(ARM_QUALITY, h.now);
    h.q.import_arm_created(ARM_QUALITY, h.now);
    let (n, ev) = buy(&mut h, QualityPurchase::Convergence { discrepancies: vec![pick(parent, "a1a2", 8_000_000)] });
    assert_eq!(n, 0);
    assert!(tasks_of(&h, child).is_empty());
    assert_eq!((ev[0].kind.as_str(), ev[0].payload["arm"].as_str()), ("ARM_RATE_BUDGET", Some(ARM_QUALITY)));
    // ::test_the_cycle_disambiguation_shares_the_same_bag
    assert_eq!(cycle(&mut h, vec![pick(parent, "a1a2", 8_000_000)]), 0);
    // ::test_with_room_left_the_purchase_is_the_one_of_always
    let mut h = H::new();
    tight(&mut h, 2);
    let (parent, child) = pair(&mut h, "a1a2");
    let (n, ev) = buy(&mut h, QualityPurchase::Convergence { discrepancies: vec![pick(parent, "a1a2", 8_000_000)] });
    assert_eq!(n, 1);
    assert_eq!(tasks_of(&h, child)[0].arm, ARM_QUALITY);
    assert_eq!(ev[0].kind, "QUALITY_CONVERGENCE");
    assert_eq!((ev[0].payload["queued"].as_u64(), ev[0].payload["discrepancies"].as_u64()), (Some(1), Some(1)));
    // ::test_a_rate_of_zero_turns_the_arm_off
    let mut h = H::new();
    tight(&mut h, 0);
    let (parent, _) = pair(&mut h, "a1a2");
    assert_eq!(cycle(&mut h, vec![pick(parent, "a1a2", 8_000_000)]), 0);
    assert_eq!(converge(&mut h, vec![pick(parent, "a1a2", 8_000_000)]), 0);
    assert_eq!(h.q.retained_count(), 0);
}

/// test_idle_pool_budget.py::QualityArmTests (all three)
#[test]
fn the_purchases_are_floored() {
    let mut h = H::new();
    let (parent, child) = pair(&mut h, "q1q2");
    let (n, ev) = buy(&mut h, QualityPurchase::CycleDisambiguation { picks: vec![pick(parent, "q1q2", BUDGET_LADDER[0])] });
    assert_eq!(n, 1);
    let t = tasks_of(&h, child).pop().unwrap();
    assert_eq!((t.source, t.arm.as_str(), t.budget), (Source::Fill, ARM_QUALITY, B128));
    assert_eq!(ev[0].kind, "CYCLE_DISAMBIGUATION");
    assert_eq!(ev[0].payload["chosen_cycles"], 1);

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "q1q2");
    assert_eq!(converge(&mut h, vec![pick(parent, "q1q2", BUDGET_LADDER[0])]), 1);
    assert_eq!(tasks_of(&h, child)[0].budget, B128);

    // ::test_the_floor_never_adds_a_purchase_the_arm_skipped
    let mut h = H::new();
    let (parent, child) = pair(&mut h, "q1q2");
    h.env.info(child).nodes_invested = BUDGET_LADDER[0];
    assert_eq!(converge(&mut h, vec![pick(parent, "q1q2", BUDGET_LADDER[0])]), 0);
    assert!(tasks_of(&h, child).is_empty());
}

/// test_quality_tolerance.py::QualityConvergenceTests::test_a_weak_displacement_buys_the_child_the_missing_depth
/// ::test_a_child_that_already_has_the_depth_is_not_re_bought ::test_a_parent_searched_at_512m_buys_its_child_512m_not_2b
/// ::test_a_child_searched_at_the_parents_rung_is_not_re_bought ::test_the_cycle_disambiguation_still_buys_one_rung_deeper
#[test]
fn convergence_matches_the_parents_rung() {
    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    h.env.info(child).nodes_invested = 8_000_000;
    let (n, ev) = buy(&mut h, QualityPurchase::Convergence { discrepancies: vec![pick(parent, "d2d4", 2_000_000_000)] });
    assert_eq!(n, 1);
    let t = tasks_of(&h, child).pop().unwrap();
    assert_eq!(t.source, Source::Fill);
    assert!(t.budget >= 2_000_000_000);
    assert_eq!(ev[0].kind, "QUALITY_CONVERGENCE");

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    h.env.info(child).nodes_invested = 2_000_000_000;
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", 2_000_000_000)]), 0);

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    h.env.info(child).nodes_invested = 8_000_000;
    converge(&mut h, vec![pick(parent, "d2d4", 512_000_099)]);
    let t = tasks_of(&h, child).pop().unwrap();
    assert_eq!((t.arm.as_str(), t.budget), (ARM_QUALITY, 512_000_000));

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    h.env.info(child).nodes_invested = 512_000_099;
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", 512_000_099)]), 0);
    assert!(tasks_of(&h, child).is_empty());

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    h.env.info(child).nodes_invested = 128_000_099;
    assert_eq!(cycle(&mut h, vec![pick(parent, "d2d4", 8_000_000)]), 1);
    assert_eq!(tasks_of(&h, child)[0].budget, 512_000_000);
}

/// test_quality_tolerance.py::QualityConvergenceTests::test_the_fill_cap_still_bounds_it
/// ::test_another_arms_backlog_does_not_spend_this_arms_quota
#[test]
fn its_own_stock_cap() {
    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    for _ in 0..QUALITY_QUEUE_CAP {
        h.row(1, |t| {
            t.source = Source::Fill;
            t.arm = ARM_QUALITY.into();
        });
    }
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", 2_000_000_000)]), 0);
    assert!(tasks_of(&h, child).is_empty());

    let mut h = H::new();
    let (parent, child) = pair(&mut h, "d2d4");
    for _ in 0..COVERAGE_QUEUE_CAP + QUALITY_QUEUE_CAP {
        h.row(1, |t| {
            t.source = Source::Fill;
            t.arm = ARM_COVERAGE.into();
        });
    }
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", 2_000_000_000)]), 1);
    assert_eq!(tasks_of(&h, child)[0].arm, ARM_QUALITY);
}

/// test_sweep.py::InteriorRungPolicyTests::test_the_quality_arm_does_not_buy_an_interior_child_again
/// ::test_the_quality_arm_buys_an_unsearched_interior_child_at_128m ::test_the_quality_arm_still_matches_on_a_leaf
#[test]
fn interior_children_are_held_at_the_first_rung() {
    let mut h = H::new();
    let (root, child) = pair(&mut h, "e2e3");
    h.env.info(child).backed_move = true;
    h.env.info(child).backed_eval = Some(300);
    h.env.info(child).nodes_invested = ONCE;
    h.env.info(child).visits = 1;
    assert_eq!(converge(&mut h, vec![pick(root, "e2e3", B2)]), 0);
    assert!(tasks_of(&h, child).is_empty());

    let mut h = H::new();
    let (root, child) = pair(&mut h, "e2e3");
    h.env.info(child).backed_move = true;
    converge(&mut h, vec![pick(root, "e2e3", B2)]);
    assert_eq!(tasks_of(&h, child)[0].budget, B128);

    let mut h = H::new();
    let (root, child) = pair(&mut h, "e2e3");
    h.env.info(child).nodes_invested = ONCE;
    h.env.info(child).visits = 1;
    converge(&mut h, vec![pick(root, "e2e3", B2)]);
    let t = tasks_of(&h, child).pop().unwrap();
    assert_eq!((t.budget, t.generation), (B2, 1));
}

/// The raise of a PENDING row of the slot (Q-8.15): conditional on a smaller budget, adopted
/// into the arm (even a request, which drops to the FILL band: OQ-30, ported as is) and counted
/// against the arm's hour as v1 counts rows (`arm`, `created` in the window).
#[test]
fn a_pending_row_of_the_slot_is_raised_and_adopted() {
    let mut h = H::new();
    h.config(|c| {
        c.arm_rates.insert(ARM_QUALITY.into(), 1);
    });
    let (parent, child) = pair(&mut h, "d2d4");
    let req = h.row(B128, |t| {
        t.pos = child;
        t.source = Source::User;
        t.requested_by = "alice".into();
    });
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", B512)]), 1);
    let t = h.t(req).clone();
    assert_eq!((t.budget, t.source, t.arm.as_str(), t.requested_by.as_str()), (B512, Source::Fill, ARM_QUALITY, "alice"));
    // The adopted row was created inside the hour: it fills the bag of one.
    let (other, oc) = pair(&mut h, "e2e4");
    assert_eq!(converge(&mut h, vec![pick(other, "e2e4", B512)]), 0);
    assert!(tasks_of(&h, oc).is_empty());
    // A row already at the budget, a closed child and an unknown move buy nothing.
    h.config(|c| {
        c.arm_rates.insert(ARM_QUALITY.into(), 120);
    });
    assert_eq!(converge(&mut h, vec![pick(parent, "d2d4", B512)]), 0);
    h.env.close(oc, Status::Draw);
    assert_eq!(converge(&mut h, vec![pick(other, "e2e4", B512), pick(other, "h2h4", B512)]), 0);
    // A leased row is not raised.
    let (p3, c3) = pair(&mut h, "c2c4");
    let now = h.now;
    let leased = h.row(B128, |t| {
        t.pos = c3;
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(now);
        t.heartbeat_at = Some(now);
        t.token = "tok".into();
        t.attempts = 1;
    });
    assert_eq!(converge(&mut h, vec![pick(p3, "c2c4", B512)]), 0);
    assert_eq!(h.t(leased).budget, B128);
}
