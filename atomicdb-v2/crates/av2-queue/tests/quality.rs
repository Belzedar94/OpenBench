//! The quality arm's purchases (Q-8.15) through the integrated path: the
//! rules' `queue_quality_convergence` / `queue_cycle_disambiguation`
//! (`av2_rules::purchase`, BKD-11 decides what to buy) over the queue's
//! `QualityBuyer` (room, task shape, raise, hourly bookkeeping).
//!
//! `test_arm_rate_budget.py::QualityRateTests`, `test_quality_tolerance.py::
//! QualityConvergenceTests` (the purchase half), `test_idle_pool_budget.py::
//! QualityArmTests`, `test_sweep.py::InteriorRungPolicyTests` (quality rows).

use av2_model::{Closure, PosId, Proof, Status};
use av2_queue::consts::*;
use av2_queue::*;
use av2_rules::backed::Discrepancy;
use av2_rules::config::RulesConfig;
use av2_rules::effects::{Event as RulesEvent, Recorder};
use av2_rules::purchase::{queue_cycle_disambiguation, queue_quality_convergence};
use av2_rules::testkit::{Fixture, mv};

const T0: Ms = 1_800_000_000_000;
const B64: u64 = 64_000_000;
const B128: u64 = 128_000_000;
const B512: u64 = 512_000_000;
const B2: u64 = 2_000_000_000;
const ONCE: u64 = 128_001_500;

struct Q {
    f: Fixture,
    q: QueueState,
    cfg: RulesConfig,
    now: Ms,
    n: usize,
}

struct Run {
    made: u64,
    rules: Vec<RulesEvent>,
    queue: Vec<Event>,
}

impl Q {
    fn new() -> Q {
        Q { f: Fixture::new(), q: QueueState::new(QueueConfig::default()), cfg: RulesConfig::default(), now: T0, n: 0 }
    }

    fn rate(&mut self, rate: u32) {
        let mut c = self.q.config().clone();
        c.arm_rates.insert(ARM_QUALITY.into(), rate);
        self.q.apply(&Input::SetConfig { now: self.now, config: Box::new(c) }, &MemEnv::new(), &mut NoRefill);
    }

    /// A parent (White to move) and one child (Black to move) through `m`.
    fn pair(&mut self, m: &str) -> (PosId, PosId) {
        self.n += 1;
        let parent = self.f.named(&format!("QP{}", self.n), false);
        let child = self.f.named(&format!("QC{}", self.n), true);
        self.f.edge(parent, m, child);
        (parent, child)
    }

    fn run(&mut self, cycle: bool, picks: &[(PosId, &str, u64)]) -> Run {
        let d: Vec<Discrepancy> = picks.iter().map(|&(p, m, quality)| (mv(m), p, quality)).collect();
        let mut rec = Recorder::default();
        let before = self.q.clone();
        let (made, deltas, queue) = {
            let mut buyer = self.q.quality_buyer(self.now);
            let made = if cycle {
                queue_cycle_disambiguation(&self.f.g, &d, &self.cfg, &mut buyer, &mut rec)
            } else {
                queue_quality_convergence(&self.f.g, &d, &self.cfg, &mut buyer, &mut rec)
            };
            let (deltas, events) = buyer.finish();
            (made, deltas, events)
        };
        // The deltas rebuild the queue (recovery), as for every input.
        let mut rebuilt = before;
        rebuilt.apply_deltas(&deltas);
        assert_eq!(rebuilt.digest(), self.q.digest());
        self.q.check_invariants().unwrap();
        Run { made, rules: rec.events, queue }
    }

    fn converge(&mut self, picks: &[(PosId, &str, u64)]) -> u64 {
        self.run(false, picks).made
    }

    fn cycle(&mut self, picks: &[(PosId, &str, u64)]) -> u64 {
        self.run(true, picks).made
    }

    fn tasks_of(&self, pos: PosId) -> Vec<Task> {
        self.q.tasks().filter(|t| t.pos == pos.0).cloned().collect()
    }

    /// A v1 row as the migration loads it (`H::row`).
    fn row(&mut self, pos: u64, f: impl FnOnce(&mut Task)) -> u64 {
        let id = self.q.max_task_id() + 1;
        let mut t = Task::new(id, pos, 0, 1, self.now);
        f(&mut t);
        self.q.import_task(t);
        id
    }
}

/// test_arm_rate_budget.py::QualityRateTests (all four) + ArmRateReceiptTests::test_another_arm_is_another_receipt
#[test]
fn one_hourly_bag_for_both_buyers() {
    // ::test_the_convergence_stops_at_its_hourly_count
    let mut q = Q::new();
    q.rate(2);
    let (parent, child) = q.pair("a1a2");
    q.q.import_arm_created(ARM_QUALITY, q.now);
    q.q.import_arm_created(ARM_QUALITY, q.now);
    let r = q.run(false, &[(parent, "a1a2", 8_000_000)]);
    assert_eq!(r.made, 0);
    assert!(q.tasks_of(child).is_empty());
    assert_eq!((r.queue[0].kind.as_str(), r.queue[0].payload["arm"].as_str()), ("ARM_RATE_BUDGET", Some(ARM_QUALITY)));
    // ::test_the_cycle_disambiguation_shares_the_same_bag
    assert_eq!(q.cycle(&[(parent, "a1a2", 8_000_000)]), 0);
    // ::test_with_room_left_the_purchase_is_the_one_of_always
    let mut q = Q::new();
    q.rate(2);
    let (parent, child) = q.pair("a1a2");
    let r = q.run(false, &[(parent, "a1a2", 8_000_000)]);
    assert_eq!(r.made, 1);
    assert_eq!(q.tasks_of(child)[0].arm, ARM_QUALITY);
    assert!(r.rules.contains(&RulesEvent::QualityConvergence { queued: 1, discrepancies: 1 }));
    // ::test_a_rate_of_zero_turns_the_arm_off
    let mut q = Q::new();
    q.rate(0);
    let (parent, _) = q.pair("a1a2");
    assert_eq!(q.cycle(&[(parent, "a1a2", 8_000_000)]), 0);
    assert_eq!(q.converge(&[(parent, "a1a2", 8_000_000)]), 0);
    assert_eq!(q.q.retained_count(), 0);
}

/// test_idle_pool_budget.py::QualityArmTests (all three)
#[test]
fn the_purchases_are_floored() {
    let mut q = Q::new();
    let (parent, child) = q.pair("a1a2");
    let r = q.run(true, &[(parent, "a1a2", BUDGET_LADDER[0])]);
    assert_eq!(r.made, 1);
    let t = q.tasks_of(child).pop().unwrap();
    assert_eq!((t.source, t.arm.as_str(), t.budget), (Source::Fill, ARM_QUALITY, B64));
    assert!(r.rules.contains(&RulesEvent::CycleDisambiguation { queued: 1, chosen_cycles: 1 }));

    let mut q = Q::new();
    let (parent, child) = q.pair("a1a2");
    assert_eq!(q.converge(&[(parent, "a1a2", BUDGET_LADDER[0])]), 1);
    assert_eq!(q.tasks_of(child)[0].budget, B64);

    // ::test_the_floor_never_adds_a_purchase_the_arm_skipped
    let mut q = Q::new();
    let (parent, child) = q.pair("a1a2");
    q.f.set_ext(child, |e| e.nodes_invested = BUDGET_LADDER[0]);
    assert_eq!(q.converge(&[(parent, "a1a2", BUDGET_LADDER[0])]), 0);
    assert!(q.tasks_of(child).is_empty());
}

/// test_quality_tolerance.py::QualityConvergenceTests::test_a_weak_displacement_buys_the_child_the_missing_depth
/// ::test_a_child_that_already_has_the_depth_is_not_re_bought ::test_a_parent_searched_at_512m_buys_its_child_512m_not_2b
/// ::test_a_child_searched_at_the_parents_rung_is_not_re_bought ::test_the_cycle_disambiguation_still_buys_one_rung_deeper
#[test]
fn convergence_matches_the_parents_rung() {
    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    q.f.set_ext(child, |e| e.nodes_invested = 8_000_000);
    assert_eq!(q.converge(&[(parent, "d2d4", B2)]), 1);
    let t = q.tasks_of(child).pop().unwrap();
    assert_eq!(t.source, Source::Fill);
    assert!(t.budget >= B2);

    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    q.f.set_ext(child, |e| e.nodes_invested = B2);
    assert_eq!(q.converge(&[(parent, "d2d4", B2)]), 0);

    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    q.f.set_ext(child, |e| e.nodes_invested = 8_000_000);
    q.converge(&[(parent, "d2d4", 512_000_099)]);
    let t = q.tasks_of(child).pop().unwrap();
    assert_eq!((t.arm.as_str(), t.budget), (ARM_QUALITY, B512));

    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    q.f.set_ext(child, |e| e.nodes_invested = 512_000_099);
    assert_eq!(q.converge(&[(parent, "d2d4", 512_000_099)]), 0);
    assert!(q.tasks_of(child).is_empty());

    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    q.f.set_ext(child, |e| e.nodes_invested = 128_000_099);
    assert_eq!(q.cycle(&[(parent, "d2d4", 8_000_000)]), 1);
    assert_eq!(q.tasks_of(child)[0].budget, B512);
}

/// test_quality_tolerance.py::QualityConvergenceTests::test_the_fill_cap_still_bounds_it
/// ::test_another_arms_backlog_does_not_spend_this_arms_quota
#[test]
fn its_own_stock_cap() {
    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    for i in 0..QUALITY_QUEUE_CAP {
        q.row(1_000_000 + i as u64, |t| {
            t.source = Source::Fill;
            t.arm = ARM_QUALITY.into();
        });
    }
    assert_eq!(q.converge(&[(parent, "d2d4", B2)]), 0);
    assert!(q.tasks_of(child).is_empty());

    let mut q = Q::new();
    let (parent, child) = q.pair("d2d4");
    for i in 0..COVERAGE_QUEUE_CAP + QUALITY_QUEUE_CAP {
        q.row(1_000_000 + i as u64, |t| {
            t.source = Source::Fill;
            t.arm = ARM_COVERAGE.into();
        });
    }
    assert_eq!(q.converge(&[(parent, "d2d4", B2)]), 1);
    assert_eq!(q.tasks_of(child)[0].arm, ARM_QUALITY);
}

/// test_sweep.py::InteriorRungPolicyTests::test_the_quality_arm_does_not_buy_an_interior_child_again
/// ::test_the_quality_arm_buys_an_unsearched_interior_child_at_128m ::test_the_quality_arm_still_matches_on_a_leaf
#[test]
fn interior_children_are_held_at_the_first_rung() {
    let mut q = Q::new();
    let (root, child) = q.pair("e2e3");
    q.f.set(child, |c| {
        c.backed_move = mv("e7e6");
        c.backed_eval = 300;
    });
    q.f.set_ext(child, |e| {
        e.nodes_invested = ONCE;
        e.visits = 1;
    });
    assert_eq!(q.converge(&[(root, "e2e3", B2)]), 0);
    assert!(q.tasks_of(child).is_empty());

    let mut q = Q::new();
    let (root, child) = q.pair("e2e3");
    q.f.set(child, |c| c.backed_move = mv("e7e6"));
    q.converge(&[(root, "e2e3", B2)]);
    assert_eq!(q.tasks_of(child)[0].budget, B64);

    let mut q = Q::new();
    let (root, child) = q.pair("e2e3");
    q.f.set_ext(child, |e| {
        e.nodes_invested = ONCE;
        e.visits = 1;
    });
    q.converge(&[(root, "e2e3", B2)]);
    let t = q.tasks_of(child).pop().unwrap();
    assert_eq!((t.budget, t.generation), (B2, 1));
}

/// The raise of a PENDING row of the slot (Q-8.15): conditional on a smaller budget, adopted
/// into the arm (even a request, which drops to the FILL band: OQ-30, ported as is) and counted
/// against the arm's hour as v1 counts rows (`arm`, `created` in the window).
#[test]
fn a_pending_row_of_the_slot_is_raised_and_adopted() {
    let mut q = Q::new();
    q.rate(1);
    let (parent, child) = q.pair("d2d4");
    let req = q.row(child.0, |t| {
        t.budget = B128;
        t.source = Source::User;
        t.requested_by = "alice".into();
    });
    assert_eq!(q.converge(&[(parent, "d2d4", B512)]), 1);
    let t = q.q.task(req).unwrap().clone();
    assert_eq!((t.budget, t.source, t.arm.as_str(), t.requested_by.as_str()), (B512, Source::Fill, ARM_QUALITY, "alice"));
    // The adopted row was created inside the hour: it fills the bag of one.
    let (other, oc) = q.pair("e2e4");
    assert_eq!(q.converge(&[(other, "e2e4", B512)]), 0);
    assert!(q.tasks_of(oc).is_empty());
    // A row already at the budget, a closed child and an unknown move buy nothing.
    q.rate(120);
    assert_eq!(q.converge(&[(parent, "d2d4", B512)]), 0);
    q.f.close(oc, Status::Draw, Closure::Minimax, Proof::Engine);
    assert_eq!(q.converge(&[(other, "e2e4", B512), (other, "h2h4", B512)]), 0);
    // A leased row is not raised.
    let (p3, c3) = q.pair("c2c4");
    let now = q.now;
    let leased = q.row(c3.0, |t| {
        t.budget = B128;
        t.state = TState::Leased;
        t.machine = "box".into();
        t.leased_at = Some(now);
        t.heartbeat_at = Some(now);
        t.token = "tok".into();
        t.attempts = 1;
    });
    assert_eq!(q.converge(&[(p3, "c2c4", B512)]), 0);
    assert_eq!(q.q.task(leased).unwrap().budget, B128);
    // An hour later the raised request is out of the window again.
    q.rate(1);
    q.now += HOUR + 1;
    let (p4, c4) = q.pair("b2b4");
    assert_eq!(q.converge(&[(p4, "b2b4", B512)]), 1);
    assert_eq!(q.tasks_of(c4).len(), 1);
}
